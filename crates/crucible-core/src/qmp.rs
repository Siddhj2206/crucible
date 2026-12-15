//! QEMU Machine Protocol (QMP) client over Unix domain sockets.

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

const DEFAULT_QMP_TIMEOUT: Duration = Duration::from_secs(5);
static NEXT_BLOCKDEV_ID: AtomicU64 = AtomicU64::new(1);

/// Status returned by QMP `query-status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QmpRunStatus {
    /// Whether the guest vCPUs are currently executing.
    pub running: bool,
    /// QEMU RunState string (e.g. `"running"`, `"paused"`, `"shutdown"`).
    pub status: String,
}

/// Metadata for a captured PNG screenshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotInfo {
    /// Output PNG file path.
    pub path: PathBuf,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
}

/// Synchronous QMP client bound to a running VM's `qmp.sock`.
pub struct QmpClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl QmpClient {
    /// Connect to `socket_path` and complete the `qmp_capabilities` handshake.
    pub fn connect(socket_path: &Path) -> Result<Self> {
        Self::connect_with_timeout(socket_path, DEFAULT_QMP_TIMEOUT)
    }

    /// Connect to `socket_path` with an explicit I/O timeout.
    pub fn connect_with_timeout(socket_path: &Path, timeout: Duration) -> Result<Self> {
        let stream = UnixStream::connect(socket_path).map_err(|e| Error::io(socket_path, e))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| Error::io(socket_path, e))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| Error::io(socket_path, e))?;
        let writer = stream.try_clone().map_err(|e| Error::io(socket_path, e))?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
        };

        // 1. Read greeting (`{"QMP": { ... }}`).
        let greeting = client.read_json_line()?;
        if greeting.get("QMP").is_none() {
            return Err(Error::Protocol {
                protocol: "qmp",
                message: format!("expected QMP greeting, got: {greeting}"),
            });
        }

        // 2. Negotiate capabilities.
        let _ = client.execute("qmp_capabilities", None)?;
        Ok(client)
    }

    /// Send a QMP command and return the `"return"` JSON value, skipping any
    /// interleaved asynchronous `"event"` messages.
    pub fn execute(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let req = match arguments {
            Some(args) => json!({ "execute": command, "arguments": args }),
            None => json!({ "execute": command }),
        };
        let mut payload = serde_json::to_string(&req).map_err(|e| Error::Protocol {
            protocol: "qmp",
            message: e.to_string(),
        })?;
        payload.push('\n');

        self.writer
            .write_all(payload.as_bytes())
            .map_err(|e| Error::Protocol {
                protocol: "qmp",
                message: format!("write failed for '{command}': {e}"),
            })?;
        self.writer.flush().map_err(|e| Error::Protocol {
            protocol: "qmp",
            message: format!("flush failed for '{command}': {e}"),
        })?;

        loop {
            let msg = self.read_json_line()?;
            if msg.get("event").is_some() {
                tracing::debug!(event = %msg, "ignoring async QMP event");
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(Error::Protocol {
                    protocol: "qmp",
                    message: format!("command '{command}' returned error: {err}"),
                });
            }
            if let Some(ret) = msg.get("return") {
                return Ok(ret.clone());
            }
            return Err(Error::Protocol {
                protocol: "qmp",
                message: format!("unexpected QMP response to '{command}': {msg}"),
            });
        }
    }

    /// Query the VM's current run state (`query-status`).
    pub fn query_status(&mut self) -> Result<QmpRunStatus> {
        let val = self.execute("query-status", None)?;
        serde_json::from_value(val).map_err(|e| Error::Protocol {
            protocol: "qmp",
            message: format!("invalid query-status payload: {e}"),
        })
    }

    /// Pause vCPU execution (`stop`).
    pub fn pause(&mut self) -> Result<()> {
        let _ = self.execute("stop", None)?;
        Ok(())
    }

    /// Resume vCPU execution (`cont`).
    pub fn resume(&mut self) -> Result<()> {
        let _ = self.execute("cont", None)?;
        Ok(())
    }

    /// Request a graceful ACPI shutdown (`system_powerdown`).
    pub fn system_powerdown(&mut self) -> Result<()> {
        let _ = self.execute("system_powerdown", None)?;
        Ok(())
    }

    /// Force a hard reset (`system_reset`).
    pub fn system_reset(&mut self) -> Result<()> {
        let _ = self.execute("system_reset", None)?;
        Ok(())
    }

    /// Terminate QEMU immediately (`quit`).
    pub fn quit(&mut self) -> Result<()> {
        let _ = self.execute("quit", None)?;
        Ok(())
    }

    /// Wait until QEMU closes the QMP connection (EOF) or `timeout` elapses.
    ///
    /// Returns `true` if the peer closed the connection before the deadline.
    pub fn wait_for_close(&mut self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut line = String::new();
        loop {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let _ = self.reader.get_ref().set_read_timeout(Some(remaining));
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return false;
                }
                Err(_) => return true,
            }
        }
    }

    /// Attach a peer-to-peer D-Bus display client (`-display dbus,p2p=on`) by
    /// creating a Unix socketpair, passing one end to QEMU via `getfd`
    /// (`SCM_RIGHTS`), and registering it with `add_client(protocol="@dbus-display")`.
    ///
    /// Returns the local `UnixStream` ready for `zbus` p2p D-Bus communication.
    pub fn add_dbus_display_client(&mut self) -> Result<UnixStream> {
        let (local, remote) = UnixStream::pair().map_err(|e| Error::Protocol {
            protocol: "qmp",
            message: format!("socketpair failed: {e}"),
        })?;
        let fd_id = NEXT_BLOCKDEV_ID.fetch_add(1, Ordering::Relaxed);
        let fdname = format!("dbus-display-{fd_id}");
        let req = json!({
            "execute": "getfd",
            "arguments": { "fdname": fdname },
        });
        let mut payload = serde_json::to_string(&req).map_err(|e| Error::Protocol {
            protocol: "qmp",
            message: e.to_string(),
        })?;
        payload.push('\n');

        send_bytes_with_fd(&self.writer, payload.as_bytes(), remote.as_raw_fd())?;
        drop(remote);

        // Read the `getfd` response (skipping any interleaved async events).
        loop {
            let msg = self.read_json_line()?;
            if msg.get("event").is_some() {
                continue;
            }
            if let Some(err) = msg.get("error") {
                return Err(Error::Protocol {
                    protocol: "qmp",
                    message: format!("command 'getfd' returned error: {err}"),
                });
            }
            if msg.get("return").is_some() {
                break;
            }
            return Err(Error::Protocol {
                protocol: "qmp",
                message: format!("unexpected QMP response to 'getfd': {msg}"),
            });
        }

        let _ = self.execute(
            "add_client",
            Some(json!({
                "protocol": "@dbus-display",
                "fdname": fdname,
            })),
        )?;
        Ok(local)
    }

    /// Query the current display framebuffer dimensions `(width, height)` via
    /// a temporary `screendump` into a private RAII temp directory.
    pub fn query_display_size(&mut self) -> Result<(u32, u32)> {
        let tmp_dir = tempfile::tempdir().map_err(|e| Error::io(PathBuf::from("/tmp"), e))?;
        let ppm_path = tmp_dir.path().join("probe.ppm");
        let _ = self.execute(
            "screendump",
            Some(json!({ "filename": ppm_path.display().to_string() })),
        )?;
        let ppm_bytes = fs::read(&ppm_path).map_err(|e| Error::io(&ppm_path, e))?;
        let (width, height, _) = parse_ppm_p6(&ppm_bytes)?;
        Ok((width, height))
    }

    /// Capture the VM framebuffer via QMP `screendump` and write it as a PNG
    /// file with exact pixel dimensions.
    pub fn screendump_png(&mut self, output_png: &Path) -> Result<ScreenshotInfo> {
        let abs_output = if output_png.is_absolute() {
            output_png.to_path_buf()
        } else {
            env::current_dir()
                .map_err(|e| Error::io(output_png, e))?
                .join(output_png)
        };

        if let Some(parent) = abs_output.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }

        // Write intermediate PPM into a unique private temp directory so QEMU
        // resolves the exact same absolute path regardless of its cwd and RAII
        // always cleans up the file.
        let tmp_dir = tempfile::tempdir().map_err(|e| Error::io(&abs_output, e))?;
        let ppm_path = tmp_dir.path().join("screendump.ppm");

        let _ = self.execute(
            "screendump",
            Some(json!({ "filename": ppm_path.display().to_string() })),
        )?;

        let ppm_bytes = fs::read(&ppm_path).map_err(|e| Error::io(&ppm_path, e))?;
        let (width, height, rgb) = parse_ppm_p6(&ppm_bytes)?;
        write_rgb_png(&abs_output, width, height, &rgb)?;

        Ok(ScreenshotInfo {
            path: abs_output,
            width,
            height,
        })
    }

    /// Eject media from a CD-ROM device (`cd0` by default) and delete any
    /// detached blockdev node so repeated insertions never collide.
    pub fn eject_media(&mut self, device_id: &str) -> Result<()> {
        let prior_node = self.query_inserted_node_name(device_id);
        let _ = self.execute(
            "blockdev-open-tray",
            Some(json!({ "id": device_id, "force": true })),
        )?;
        let _ = self.execute("blockdev-remove-medium", Some(json!({ "id": device_id })))?;
        if let Some(node) = prior_node {
            let _ = self.execute("blockdev-del", Some(json!({ "node-name": node })));
        }
        Ok(())
    }

    /// Insert an ISO file into a CD-ROM device (`cd0` by default), replacing
    /// any currently inserted medium cleanly.
    pub fn insert_media(&mut self, device_id: &str, iso_path: &Path) -> Result<()> {
        // Eject any existing medium first (ignore error if tray is already empty).
        let _ = self.eject_media(device_id);

        let seq = NEXT_BLOCKDEV_ID.fetch_add(1, Ordering::Relaxed);
        let node_name = format!("{device_id}-iso-{seq}");

        let _ = self.execute(
            "blockdev-add",
            Some(json!({
                "driver": "raw",
                "node-name": node_name,
                "read-only": true,
                "file": {
                    "driver": "file",
                    "filename": iso_path.display().to_string(),
                }
            })),
        )?;

        let insert_res = (|| -> Result<()> {
            let _ = self.execute(
                "blockdev-open-tray",
                Some(json!({ "id": device_id, "force": true })),
            )?;
            let _ = self.execute(
                "blockdev-insert-medium",
                Some(json!({ "id": device_id, "node-name": node_name })),
            )?;
            let _ = self.execute("blockdev-close-tray", Some(json!({ "id": device_id })))?;
            Ok(())
        })();

        if insert_res.is_err() {
            let _ = self.execute("blockdev-del", Some(json!({ "node-name": node_name })));
        }
        insert_res
    }

    fn query_inserted_node_name(&mut self, device_id: &str) -> Option<String> {
        let blocks = self.execute("query-block", None).ok()?;
        let arr = blocks.as_array()?;
        for entry in arr {
            let qdev = entry.get("qdev").and_then(Value::as_str);
            let matches_dev =
                qdev.is_some_and(|q| q == device_id || q.ends_with(&format!("/{device_id}")));
            if matches_dev
                && let Some(node) = entry
                    .get("inserted")
                    .and_then(|ins| ins.get("node-name"))
                    .and_then(Value::as_str)
            {
                return Some(node.to_owned());
            }
        }
        None
    }

    fn read_json_line(&mut self) -> Result<Value> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| Error::Protocol {
                protocol: "qmp",
                message: format!("read failed: {e}"),
            })?;
        if n == 0 {
            return Err(Error::Protocol {
                protocol: "qmp",
                message: "unexpected EOF on QMP socket".into(),
            });
        }
        serde_json::from_str(&line).map_err(|e| Error::Protocol {
            protocol: "qmp",
            message: format!("invalid JSON from QMP: {e}"),
        })
    }
}

/// Send `bytes` over `stream` with a single `SCM_RIGHTS` file descriptor attached.
#[allow(
    unsafe_code,
    reason = "POSIX sendmsg with SCM_RIGHTS ancillary fd for QMP getfd"
)]
fn send_bytes_with_fd(stream: &UnixStream, bytes: &[u8], fd: i32) -> Result<()> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let cmsg_space =
        // SAFETY: `CMSG_SPACE` is a pure size calculation on Linux/glibc.
        unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as usize };
    // Allocate storage with `align_of::<libc::cmsghdr>()` alignment so
    // `CMSG_FIRSTHDR` returns a properly aligned `*mut libc::cmsghdr`.
    let hdr_size = std::mem::size_of::<libc::cmsghdr>();
    let num_units = cmsg_space.div_ceil(hdr_size).max(1);
    let mut cmsg_buf: Vec<libc::cmsghdr> =
        // SAFETY: `libc::cmsghdr` is a plain C struct; zero-initialization is valid.
        vec![unsafe { std::mem::zeroed() }; num_units];

    let mut hdr: libc::msghdr =
        // SAFETY: zero-initializing POSIX `msghdr` before populating fields is standard.
        unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cmsg_buf.as_mut_ptr().cast();
    hdr.msg_controllen = cmsg_space;

    // SAFETY: `cmsg_buf` is `align_of::<libc::cmsghdr>()`-aligned with at least
    // `CMSG_SPACE(sizeof(c_int))` bytes and `hdr.msg_control` points to it.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&hdr);
        if cmsg.is_null() {
            return Err(Error::Protocol {
                protocol: "qmp",
                message: "CMSG_FIRSTHDR returned null".into(),
            });
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize;
        std::ptr::copy_nonoverlapping(
            &fd as *const libc::c_int as *const u8,
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<libc::c_int>(),
        );
    }

    // SAFETY: `stream`, `hdr`, `iov`, and `cmsg_buf` are valid for the duration of `sendmsg`.
    let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &hdr, 0) };
    if sent < 0 {
        return Err(Error::Protocol {
            protocol: "qmp",
            message: format!(
                "sendmsg(SCM_RIGHTS) failed: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    let sent = sent as usize;
    if sent < bytes.len() {
        let mut writer = stream;
        writer
            .write_all(&bytes[sent..])
            .map_err(|e| Error::Protocol {
                protocol: "qmp",
                message: format!("write remainder after sendmsg failed: {e}"),
            })?;
    }
    Ok(())
}

/// Parse a binary P6 PPM image (as produced by QEMU `screendump`) into
/// `(width, height, rgb_bytes)`.
pub fn parse_ppm_p6(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut pos = 0usize;
    let magic = next_ppm_token(data, &mut pos)?;
    if magic != "P6" {
        return Err(Error::Protocol {
            protocol: "ppm",
            message: format!("expected P6 header, got '{magic}'"),
        });
    }
    let width: u32 = next_ppm_token(data, &mut pos)?
        .parse()
        .map_err(|_| Error::Protocol {
            protocol: "ppm",
            message: "invalid PPM width".into(),
        })?;
    let height: u32 = next_ppm_token(data, &mut pos)?
        .parse()
        .map_err(|_| Error::Protocol {
            protocol: "ppm",
            message: "invalid PPM height".into(),
        })?;
    let maxval: u32 = next_ppm_token(data, &mut pos)?
        .parse()
        .map_err(|_| Error::Protocol {
            protocol: "ppm",
            message: "invalid PPM maxval".into(),
        })?;
    if maxval != 255 {
        return Err(Error::Protocol {
            protocol: "ppm",
            message: format!("unsupported PPM maxval {maxval} (expected 255)"),
        });
    }

    if pos >= data.len() || !data[pos].is_ascii_whitespace() {
        return Err(Error::Protocol {
            protocol: "ppm",
            message: "missing whitespace separator before pixel data".into(),
        });
    }
    pos += 1;

    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| Error::Protocol {
            protocol: "ppm",
            message: "PPM dimensions overflow".into(),
        })?;

    if data.len() - pos < expected_len {
        return Err(Error::Protocol {
            protocol: "ppm",
            message: format!(
                "truncated PPM pixel buffer: expected {expected_len} bytes, got {}",
                data.len() - pos
            ),
        });
    }

    Ok((width, height, data[pos..pos + expected_len].to_vec()))
}

fn next_ppm_token(data: &[u8], pos: &mut usize) -> Result<String> {
    loop {
        while *pos < data.len() && data[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if *pos < data.len() && data[*pos] == b'#' {
            while *pos < data.len() && data[*pos] != b'\n' {
                *pos += 1;
            }
            continue;
        }
        break;
    }

    let start = *pos;
    while *pos < data.len() && !data[*pos].is_ascii_whitespace() && data[*pos] != b'#' {
        *pos += 1;
    }
    if start == *pos {
        return Err(Error::Protocol {
            protocol: "ppm",
            message: "unexpected EOF in PPM header".into(),
        });
    }
    String::from_utf8(data[start..*pos].to_vec()).map_err(|_| Error::Protocol {
        protocol: "ppm",
        message: "non-UTF8 token in PPM header".into(),
    })
}

fn write_rgb_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<()> {
    let file = File::create(path).map_err(|e| Error::io(path, e))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header().map_err(|e| Error::Protocol {
        protocol: "png",
        message: e.to_string(),
    })?;
    png_writer
        .write_image_data(rgb)
        .map_err(|e| Error::Protocol {
            protocol: "png",
            message: e.to_string(),
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn qmp_client_handshake_status_events_and_screendump() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("qmp.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(
                stream,
                r#"{{"QMP":{{"version":{{"qemu":{{"micro":2,"minor":1,"major":11}}}},"capabilities":[]}}}}"#
            )
            .unwrap();

            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();

            // 1. qmp_capabilities
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("qmp_capabilities"));
            writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
            line.clear();

            // 2. query-status (send an async event first to verify skipping)
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("query-status"));
            writeln!(
                stream,
                r#"{{"event":"RESUME","timestamp":{{"seconds":1,"microseconds":0}}}}"#
            )
            .unwrap();
            writeln!(
                stream,
                r#"{{"return":{{"running":true,"status":"running"}}}}"#
            )
            .unwrap();
            line.clear();

            // 3. screendump (verify QEMU receives an absolute path in a temp dir)
            reader.read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "screendump");
            let ppm_file = req["arguments"]["filename"].as_str().unwrap();
            assert!(Path::new(ppm_file).is_absolute());
            let mut ppm = b"P6\n2 2\n255\n".to_vec();
            ppm.extend_from_slice(&[
                255, 0, 0, 0, 255, 0, // row 0
                0, 0, 255, 255, 255, 255, // row 1
            ]);
            fs::write(ppm_file, ppm).unwrap();
            writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
            line.clear();

            // 4. system_powerdown
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("system_powerdown"));
            writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
        });

        let mut client = QmpClient::connect(&sock_path).unwrap();
        let status = client.query_status().unwrap();
        assert!(status.running);
        assert_eq!(status.status, "running");

        let png_path = tmp.path().join("shot.png");
        let shot = client.screendump_png(&png_path).unwrap();
        assert_eq!(shot.width, 2);
        assert_eq!(shot.height, 2);
        assert!(png_path.is_file());

        let png_bytes = fs::read(&png_path).unwrap();
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");

        client.system_powerdown().unwrap();
        server.join().unwrap();
    }
}
