//! Guest command execution (`crucible-guestd` over `AF_VSOCK`, with SSH-over-`passt`
//! fallback) and live VM status probing via `cua.sock` / `vmm.sock` / `serial.sock`.

use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{PortProtocol, VmConfig};
use crate::console::is_serial_ready;
use crate::error::{Error, Result};
use crate::paths::RuntimePaths;
use crate::probe::GraphicsBackend;
use crate::supervisor::RuntimeState;

/// Result of running a command inside a guest via `crucible-guestd` or SSH.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestExecOutput {
    /// Transport used (`"guestd"` or `"ssh"`).
    pub transport: String,
    /// Guest process exit code (`0` on success).
    pub exit_code: i32,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
}

/// Execution status of a guest command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestExecStatus {
    /// Whether the process has finished.
    pub exited: bool,
    /// Exit status code when `exited` is `true`.
    pub exit_code: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
}

/// Metadata for a captured VM screenshot PNG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotInfo {
    /// Output PNG path.
    pub path: std::path::PathBuf,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
}

/// Honest live status summary for a VM (`crucible status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStatus {
    /// VM name.
    pub name: String,
    /// Live state (`"stopped"`, `"starting"`, `"running"`, `"paused"`).
    pub state: String,
    /// Native `crucible-vmm` process PID if running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Live display pixel dimensions `(width, height)` if graphical and active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_size: Option<(u32, u32)>,
    /// Whether `crucible-guestd` responded over `AF_VSOCK`.
    pub guest_agent: bool,
    /// Whether `serial.sock` is ready for connections.
    pub serial_ready: bool,
    /// Whether this run is ephemeral.
    pub ephemeral: bool,
    /// Whether this run is headless.
    pub headless: bool,
    /// Whether this run serves Crucible's embedded zero-copy `display.sock` viewport.
    #[serde(default)]
    pub embedded_display: bool,
    /// Whether UEFI Secure Boot + SMM is active for this run.
    #[serde(default)]
    pub secure_boot: bool,
    /// Whether TPM 2.0 (`swtpm` + `tpm-crb`) is active for this run.
    #[serde(default)]
    pub tpm: bool,
    /// Active graphics backend if running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphics_backend: Option<GraphicsBackend>,
}

/// Execute a command in the guest, preferring `crucible-guestd` over `AF_VSOCK`
/// and falling back to SSH over `passt` when networking is online and a TCP
/// port forward to guest port 22 exists.
pub fn exec_in_guest(
    config: &VmConfig,
    runtime: &RuntimePaths,
    cmd: &[String],
    ssh_user: Option<&str>,
) -> Result<GuestExecOutput> {
    if cmd.is_empty() {
        return Err(Error::Validation(
            "exec requires at least a command program".into(),
        ));
    }

    // 1. Try native `crucible-guestd` over `AF_VSOCK` first (sub-ms, zero network dependency).
    let vsock_cid = crate::guestd::derive_vsock_cid(&config.name);
    if let Ok(mut gd) = crate::guestd::GuestdClient::connect_vsock(
        vsock_cid as u32,
        crate::guestd::CRUCIBLE_GUESTD_PORT,
    ) && let Ok(out) = gd.exec(&cmd[0], &cmd[1..])
    {
        return Ok(out);
    }

    // 2. Fallback to SSH over passt only when networking is online.
    if !config.network.online {
        return Err(Error::Protocol {
            protocol: "guestd",
            message: "crucible-guestd is not responding and VM networking is offline (SSH fallback unavailable)".into(),
        });
    }

    let ssh_port = config
        .network
        .port_forwards
        .iter()
        .find(|pf| pf.protocol == PortProtocol::Tcp && pf.guest_port == 22)
        .map(|pf| pf.host_port);

    let Some(host_port) = ssh_port else {
        return Err(Error::Protocol {
            protocol: "guestd",
            message: "crucible-guestd is not responding and no TCP port forward to guest port 22 is configured for SSH fallback".into(),
        });
    };

    exec_via_ssh(runtime, host_port, ssh_user.unwrap_or("root"), cmd)
}

/// Run a command in the guest over SSH via a `passt` localhost port forward,
/// using a per-VM `known_hosts` file with `accept-new` (TOFU) so MITM changes
/// are rejected without polluting the user's `~/.ssh/known_hosts`.
pub fn exec_via_ssh(
    runtime: &RuntimePaths,
    host_port: u16,
    user: &str,
    cmd: &[String],
) -> Result<GuestExecOutput> {
    validate_ssh_user(user)?;
    if cmd.is_empty() {
        return Err(Error::Validation(
            "ssh exec requires a non-empty command".into(),
        ));
    }

    let known_hosts = runtime.known_hosts_file();
    if let Some(parent) = known_hosts.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }

    let remote_cmd = build_ssh_remote_command(cmd);
    let output = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            &format!("UserKnownHostsFile={}", known_hosts.display()),
            "-p",
            &host_port.to_string(),
            &format!("{user}@127.0.0.1"),
            "--",
            &remote_cmd,
        ])
        .output()
        .map_err(|e| Error::CommandFailed {
            program: "ssh".into(),
            message: e.to_string(),
        })?;

    Ok(GuestExecOutput {
        transport: "ssh".into(),
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Validate an SSH username so option-like values (`-o...`) or control
/// characters can never be smuggled into `ssh` arguments.
pub fn validate_ssh_user(user: &str) -> Result<()> {
    if user.is_empty()
        || user.starts_with('-')
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::Validation(format!("invalid SSH username: {user:?}")));
    }
    Ok(())
}

/// Join `cmd` into a POSIX-shell-escaped command string for `ssh`.
pub fn build_ssh_remote_command(cmd: &[String]) -> String {
    cmd.iter()
        .map(|arg| posix_shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn posix_shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'=')
        })
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Probe the honest live status of a VM from its runtime directory, `cua.sock`,
/// `vmm.sock`, `display.sock`, and `serial.sock`.
pub fn query_vm_status(name: &str, runtime: &RuntimePaths) -> Result<VmStatus> {
    query_vm_session(name, runtime).map(|report| report.status)
}

/// Native session data from a single scan of a machine.
pub struct VmSession {
    pub status: VmStatus,
    pub cua: Option<crucible_vmm::CuaResponse>,
    pub capabilities: Option<crate::VmmHandshake>,
}

/// Query lifecycle, frame, input and checkpoint state in one native status request.
pub fn query_vm_session(name: &str, runtime: &RuntimePaths) -> Result<VmSession> {
    let state_manifest = RuntimeState::load(runtime)?;
    let alive_state = state_manifest.filter(|s| crate::supervisor::is_vm_state_alive(s, runtime));

    let Some(rt_state) = alive_state else {
        return Ok(VmSession {
            status: VmStatus {
                name: name.to_owned(),
                state: "stopped".into(),
                pid: None,
                display_size: None,
                guest_agent: false,
                serial_ready: false,
                ephemeral: false,
                headless: false,
                embedded_display: false,
                secure_boot: false,
                tpm: false,
                graphics_backend: None,
            },
            cua: None,
            capabilities: None,
        });
    };

    let session = runtime
        .cua_socket()
        .exists()
        .then(|| {
            crucible_vmm::cua_server::send_cua_request(
                &runtime.cua_socket(),
                &crucible_vmm::CuaRequest::Status,
            )
            .ok()
        })
        .flatten()
        .filter(|resp| resp.ok);
    let (state, display_size) = if let Some(resp) = &session {
        let st = if resp.paused == Some(true) {
            "paused".into()
        } else {
            "running".into()
        };
        let size = resp
            .frame
            .as_ref()
            .filter(|f| f.width > 0 && f.height > 0)
            .map(|f| (f.width, f.height));
        (st, size)
    } else if runtime.vmm_socket().exists() || runtime.display_socket().exists() {
        ("running".into(), None)
    } else {
        ("starting".into(), None)
    };

    let guest_agent = crate::guestd::GuestdClient::connect_vsock(
        crate::guestd::derive_vsock_cid(name) as u32,
        crate::guestd::CRUCIBLE_GUESTD_PORT,
    )
    .and_then(|mut c| c.ping())
    .is_ok();

    Ok(VmSession {
        status: VmStatus {
            name: name.to_owned(),
            state,
            pid: Some(rt_state.vmm.pid),
            display_size,
            guest_agent,
            serial_ready: is_serial_ready(runtime),
            ephemeral: rt_state.ephemeral,
            headless: rt_state.headless,
            embedded_display: rt_state.embedded_display,
            secure_boot: rt_state.secure_boot,
            tpm: rt_state.tpm,
            graphics_backend: Some(rt_state.graphics_backend),
        },
        cua: session,
        capabilities: rt_state.capabilities,
    })
}

/// Wait for `duration` using a Linux `timerfd` + `poll` (event-driven kernel
/// timer, never `std::thread::sleep`).
pub(crate) fn wait_timerfd(duration: Duration) {
    #[allow(
        unsafe_code,
        reason = "timerfd_create creates a kernel timer fd for non-busy waiting"
    )]
    // SAFETY: `CLOCK_MONOTONIC` and `TFD_CLOEXEC` are valid Linux constants.
    let raw_fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC) };
    if raw_fd < 0 {
        return;
    }
    #[allow(
        unsafe_code,
        reason = "OwnedFd takes ownership of freshly created timerfd"
    )]
    // SAFETY: `raw_fd` is a valid newly created timerfd.
    let fd = unsafe { std::os::fd::FromRawFd::from_raw_fd(raw_fd) };
    let fd: std::os::fd::OwnedFd = fd;
    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: duration.as_secs() as libc::time_t,
            tv_nsec: duration.subsec_nanos() as libc::c_long,
        },
    };
    #[allow(unsafe_code, reason = "arm one-shot timerfd and poll on it")]
    // SAFETY: `fd` and `spec` are valid.
    unsafe {
        if libc::timerfd_settime(fd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) == 0 {
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = libc::poll(&mut pfd, 1, -1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_user_validation_and_remote_command_quoting_prevent_injection() {
        assert!(validate_ssh_user("fedora").is_ok());
        assert!(validate_ssh_user("root").is_ok());
        assert!(validate_ssh_user("-oProxyCommand=id").is_err());
        assert!(validate_ssh_user("bad user").is_err());

        let cmd = vec![
            "sh".into(),
            "-c".into(),
            "echo 'hello world' && uname -a".into(),
        ];
        assert_eq!(
            build_ssh_remote_command(&cmd),
            "sh -c 'echo '\\''hello world'\\'' && uname -a'"
        );
    }
}
