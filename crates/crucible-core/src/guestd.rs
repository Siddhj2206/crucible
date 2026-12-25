//! Host-side `virtio-vsock` RPC client for `crucible-guestd`.
//!
//! Connects directly to a running VM's `crucible-guestd` over Linux `AF_VSOCK`
//! (`cid`, port `4444`) with zero network configuration required, providing:
//! - Guest command execution (`exec`)
//! - Desktop AT-SPI2 accessibility tree queries (`atspi_tree`)
//! - Unicode text injection & Wayland/X11 clipboard sync (`clipboard_get` / `clipboard_set` / `type_unicode`)

#![allow(
    unsafe_code,
    reason = "Audited Linux AF_VSOCK socket/connect/setsockopt syscalls"
)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::guest::GuestExecOutput;

/// Default `virtio-vsock` port listened on by `crucible-guestd`.
pub const CRUCIBLE_GUESTD_PORT: u32 = 4444;

const GUESTD_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const GUESTD_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Derives a deterministic, valid Linux `virtio-vsock` guest CID (`>= 3`, `<= u32::MAX - 1`)
/// from a VM name so the host CLI/GUI can reach `crucible-guestd` without extra state.
pub fn derive_vsock_cid(vm_name: &str) -> u64 {
    let digest = Sha256::digest(vm_name.as_bytes());
    let raw = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);
    // CIDs 0 (hypervisor), 1 (local), 2 (host), and u32::MAX (ANY) are reserved.
    u64::from((raw % (u32::MAX - 4)) + 3)
}

/// JSON-line request sent to `crucible-guestd`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GuestdRequest {
    Ping,
    Exec {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    ClipboardGet,
    ClipboardSet {
        text: String,
    },
    TypeUnicode {
        text: String,
    },
    AtspiTree {
        max_depth: usize,
        max_nodes: usize,
    },
}

/// JSON-line response returned by `crucible-guestd`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GuestdResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub tree: Option<Value>,
}

/// Host client for talking to `crucible-guestd` over `AF_VSOCK` or a local Unix socket.
pub struct GuestdClient {
    reader: BufReader<Box<dyn Read + Send>>,
    writer: Box<dyn Write + Send>,
}

impl GuestdClient {
    /// Connects to `crucible-guestd` inside the guest with `cid` on `port` via `AF_VSOCK`.
    pub fn connect_vsock(cid: u32, port: u32) -> Result<Self> {
        // SAFETY: Standard Linux `socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0)`.
        let raw =
            unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(Error::Protocol {
                protocol: "vsock",
                message: format!(
                    "socket(AF_VSOCK) failed: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        // SAFETY: `raw` is a newly created valid vsock descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        set_socket_timeouts(fd.as_raw_fd(), GUESTD_CONNECT_TIMEOUT);

        // SAFETY: `libc::sockaddr_vm` is a plain C struct where all-zeroes is valid.
        let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = port;
        addr.svm_cid = cid;

        // SAFETY: `fd` and `addr` are valid for `connect`.
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_vm).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(Error::Protocol {
                protocol: "vsock",
                message: format!(
                    "vsock connect(cid={cid}, port={port}) failed: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        set_socket_timeouts(fd.as_raw_fd(), GUESTD_IO_TIMEOUT);

        let writer_fd = fd.try_clone().map_err(|e| Error::Protocol {
            protocol: "vsock",
            message: format!("dup vsock fd failed: {e}"),
        })?;
        Ok(Self {
            reader: BufReader::new(Box::new(File::from(fd))),
            writer: Box::new(File::from(writer_fd)),
        })
    }

    /// Connects to a `crucible-guestd --unix <path>` instance (for local tests).
    pub fn connect_unix(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path).map_err(|e| Error::io(path, e))?;
        let _ = stream.set_read_timeout(Some(GUESTD_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(GUESTD_IO_TIMEOUT));
        let writer = stream.try_clone().map_err(|e| Error::io(path, e))?;
        Ok(Self {
            reader: BufReader::new(Box::new(stream)),
            writer: Box::new(writer),
        })
    }

    /// Sends one RPC request and returns the parsed response.
    pub fn call(&mut self, req: &GuestdRequest) -> Result<GuestdResponse> {
        let mut line = serde_json::to_string(req).map_err(|e| Error::Protocol {
            protocol: "guestd",
            message: e.to_string(),
        })?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.flush())
            .map_err(|e| Error::Protocol {
                protocol: "guestd",
                message: format!("write failed: {e}"),
            })?;

        let mut resp_buf = Vec::new();
        const MAX_RESP_BYTES: usize = 8 * 1024 * 1024;
        loop {
            let avail = self.reader.fill_buf().map_err(|e| Error::Protocol {
                protocol: "guestd",
                message: format!("read failed: {e}"),
            })?;
            if avail.is_empty() {
                break;
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                if resp_buf.len() + pos + 1 > MAX_RESP_BYTES {
                    return Err(Error::Protocol {
                        protocol: "guestd",
                        message: "response exceeds 8 MiB limit".into(),
                    });
                }
                resp_buf.extend_from_slice(&avail[..=pos]);
                self.reader.consume(pos + 1);
                break;
            }
            let len = avail.len();
            if resp_buf.len() + len > MAX_RESP_BYTES {
                return Err(Error::Protocol {
                    protocol: "guestd",
                    message: "response exceeds 8 MiB limit".into(),
                });
            }
            resp_buf.extend_from_slice(avail);
            self.reader.consume(len);
        }
        if resp_buf.is_empty() {
            return Err(Error::Protocol {
                protocol: "guestd",
                message: "unexpected EOF from crucible-guestd".into(),
            });
        }
        let resp: GuestdResponse =
            serde_json::from_slice(&resp_buf).map_err(|e| Error::Protocol {
                protocol: "guestd",
                message: format!("invalid response JSON: {e}"),
            })?;
        if !resp.ok {
            return Err(Error::Protocol {
                protocol: "guestd",
                message: resp
                    .error
                    .unwrap_or_else(|| "crucible-guestd returned error".into()),
            });
        }
        Ok(resp)
    }

    pub fn ping(&mut self) -> Result<GuestdResponse> {
        self.call(&GuestdRequest::Ping)
    }

    pub fn exec(&mut self, program: &str, args: &[String]) -> Result<GuestExecOutput> {
        let resp = self.call(&GuestdRequest::Exec {
            program: program.to_owned(),
            args: args.to_vec(),
            cwd: None,
            env: HashMap::new(),
        })?;
        Ok(GuestExecOutput {
            transport: "vsock-guestd".into(),
            exit_code: resp.exit_code.unwrap_or(-1),
            stdout: resp.stdout.unwrap_or_default(),
            stderr: resp.stderr.unwrap_or_default(),
        })
    }

    pub fn clipboard_get(&mut self) -> Result<String> {
        let resp = self.call(&GuestdRequest::ClipboardGet)?;
        Ok(resp.text.unwrap_or_default())
    }

    pub fn clipboard_set(&mut self, text: impl Into<String>) -> Result<()> {
        let _ = self.call(&GuestdRequest::ClipboardSet { text: text.into() })?;
        Ok(())
    }

    pub fn type_unicode(&mut self, text: impl Into<String>) -> Result<String> {
        let resp = self.call(&GuestdRequest::TypeUnicode { text: text.into() })?;
        Ok(resp.method.unwrap_or_else(|| "unknown".into()))
    }

    pub fn atspi_tree(&mut self, max_depth: usize, max_nodes: usize) -> Result<Value> {
        let resp = self.call(&GuestdRequest::AtspiTree {
            max_depth,
            max_nodes,
        })?;
        Ok(resp.tree.unwrap_or(Value::Null))
    }
}

fn set_socket_timeouts(fd: i32, timeout: Duration) {
    let tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: `fd` is a valid socket descriptor and `tv` is a valid `timeval`.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast::<libc::c_void>(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&tv as *const libc::timeval).cast::<libc::c_void>(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_vsock_cid_is_deterministic_and_valid() {
        let a = derive_vsock_cid("fedora-42");
        let b = derive_vsock_cid("fedora-42");
        let c = derive_vsock_cid("mercury-dev");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a >= 3 && a < u64::from(u32::MAX));
    }
}
