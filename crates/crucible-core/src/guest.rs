//! QEMU Guest Agent (`qga.sock`) exec client, SSH-over-`passt` fallback,
//! and honest live VM status reporting.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{PortProtocol, VmConfig};
use crate::console::is_serial_ready;
use crate::error::{Error, Result};
use crate::paths::RuntimePaths;
use crate::probe::GraphicsBackend;
use crate::qmp::QmpClient;
use crate::supervisor::RuntimeState;

const QGA_IO_TIMEOUT: Duration = Duration::from_secs(3);
const QGA_EXEC_DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const QGA_SYNC_SENTINEL: u8 = 0xFF;

static NEXT_SYNC_ID: AtomicI64 = AtomicI64::new(1000);

/// Result of executing a command inside a guest VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestExecOutput {
    /// Transport used (`"qga"` or `"ssh"`).
    pub transport: String,
    /// Process exit code (`-1` if terminated by signal).
    pub exit_code: i32,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
}

/// Non-blocking status of an in-flight QGA `guest-exec` process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestExecStatus {
    /// Still executing in the guest.
    Running,
    /// Completed with captured output.
    Exited(GuestExecOutput),
}

/// Honest runtime status report for a VM (used by `crucible status` and GUI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStatus {
    /// VM name.
    pub name: String,
    /// High-level run state (`"running"`, `"paused"`, `"starting"`, `"stopped"`, etc.).
    pub state: String,
    /// QEMU process PID when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Current display pixel dimensions `(width, height)`, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_size: Option<(u32, u32)>,
    /// Whether `qemu-guest-agent` responded to `guest-ping`.
    pub guest_agent: bool,
    /// Whether `serial.sock` is present and ready.
    pub serial_ready: bool,
    /// Whether the running instance is ephemeral.
    pub ephemeral: bool,
    /// Whether the running instance is headless.
    pub headless: bool,
    /// Whether the running instance uses QEMU's embedded D-Bus display (`-display dbus,p2p=on`).
    #[serde(default)]
    pub embedded_display: bool,
    /// Whether UEFI Secure Boot + SMM is active on this running instance.
    #[serde(default)]
    pub secure_boot: bool,
    /// Whether TPM 2.0 (`swtpm` + `tpm-crb`) is active on this running instance.
    #[serde(default)]
    pub tpm: bool,
    /// Active graphics backend when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphics_backend: Option<GraphicsBackend>,
}

/// Synchronous QEMU Guest Agent client bound to `qga.sock`.
pub struct QgaClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl QgaClient {
    /// Connect to `qga.sock` and synchronize the stream with
    /// `guest-sync-delimited` so stale bytes from prior interrupted requests
    /// are discarded.
    pub fn connect(socket_path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket_path).map_err(|e| Error::io(socket_path, e))?;
        stream
            .set_read_timeout(Some(QGA_IO_TIMEOUT))
            .map_err(|e| Error::io(socket_path, e))?;
        stream
            .set_write_timeout(Some(QGA_IO_TIMEOUT))
            .map_err(|e| Error::io(socket_path, e))?;
        let writer = stream.try_clone().map_err(|e| Error::io(socket_path, e))?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
        };
        client.sync_delimited()?;
        Ok(client)
    }

    /// Synchronize the QGA byte stream using `guest-sync-delimited`.
    fn sync_delimited(&mut self) -> Result<()> {
        let token = NEXT_SYNC_ID.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "execute": "guest-sync-delimited",
            "arguments": { "id": token }
        });
        let mut payload = vec![QGA_SYNC_SENTINEL];
        payload.extend_from_slice(
            serde_json::to_string(&req)
                .map_err(|e| Error::Protocol {
                    protocol: "qga",
                    message: e.to_string(),
                })?
                .as_bytes(),
        );
        payload.push(b'\n');

        self.writer
            .write_all(&payload)
            .map_err(|e| Error::Protocol {
                protocol: "qga",
                message: format!("write failed for guest-sync-delimited: {e}"),
            })?;
        self.writer.flush().map_err(|e| Error::Protocol {
            protocol: "qga",
            message: format!("flush failed for guest-sync-delimited: {e}"),
        })?;

        // Read lines until we find our delimiter + matching return token.
        for _ in 0..16 {
            let mut raw = Vec::new();
            let n = self
                .reader
                .read_until(b'\n', &mut raw)
                .map_err(|e| Error::Protocol {
                    protocol: "qga",
                    message: format!("read failed during guest-sync-delimited: {e}"),
                })?;
            if n == 0 {
                return Err(Error::Protocol {
                    protocol: "qga",
                    message: "unexpected EOF during guest-sync-delimited".into(),
                });
            }
            let slice = match raw.iter().rposition(|&b| b == QGA_SYNC_SENTINEL) {
                Some(idx) => &raw[idx + 1..],
                None => &raw[..],
            };
            if let Ok(msg) = serde_json::from_slice::<Value>(slice)
                && msg.get("return").and_then(Value::as_i64) == Some(token)
            {
                return Ok(());
            }
        }

        Err(Error::Protocol {
            protocol: "qga",
            message: "failed to synchronize QGA stream".into(),
        })
    }

    /// Check whether the guest agent is responsive (`guest-ping`).
    pub fn ping(&mut self) -> Result<()> {
        let _ = self.execute("guest-ping", None)?;
        Ok(())
    }

    /// Start an asynchronous command inside the guest (`guest-exec`) and return
    /// its guest PID.
    pub fn exec_start(&mut self, program: &str, args: &[String]) -> Result<i64> {
        let ret = self.execute(
            "guest-exec",
            Some(json!({
                "path": program,
                "arg": args,
                "capture-output": true,
            })),
        )?;

        ret.get("pid")
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::Protocol {
                protocol: "qga",
                message: format!("guest-exec response missing pid: {ret}"),
            })
    }

    /// Query the status of a previously started `guest-exec` PID.
    pub fn exec_status(&mut self, pid: i64) -> Result<GuestExecStatus> {
        let status = self.execute("guest-exec-status", Some(json!({ "pid": pid })))?;
        if status
            .get("exited")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let exit_code = status
                .get("exitcode")
                .and_then(Value::as_i64)
                .map(|c| c as i32)
                .unwrap_or(-1);
            let stdout = decode_b64_field(&status, "out-data");
            let stderr = decode_b64_field(&status, "err-data");
            Ok(GuestExecStatus::Exited(GuestExecOutput {
                transport: "qga".into(),
                exit_code,
                stdout,
                stderr,
            }))
        } else {
            Ok(GuestExecStatus::Running)
        }
    }

    /// Execute a command synchronously via QGA `guest-exec` + `guest-exec-status`.
    pub fn exec(
        &mut self,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<GuestExecOutput> {
        let pid = self.exec_start(program, args)?;
        let deadline = Instant::now() + timeout;
        let mut backoff_ms = 25u64;

        loop {
            match self.exec_status(pid)? {
                GuestExecStatus::Exited(out) => return Ok(out),
                GuestExecStatus::Running => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(Error::Timeout(format!(
                            "guest-exec pid {pid} ({program}) to exit"
                        )));
                    }
                    let wait_for = Duration::from_millis(backoff_ms).min(remaining);
                    wait_timerfd(wait_for);
                    backoff_ms = (backoff_ms * 2).min(250);
                }
            }
        }
    }

    fn execute(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let req = match arguments {
            Some(args) => json!({ "execute": command, "arguments": args }),
            None => json!({ "execute": command }),
        };
        let mut payload = serde_json::to_string(&req).map_err(|e| Error::Protocol {
            protocol: "qga",
            message: e.to_string(),
        })?;
        payload.push('\n');

        self.writer
            .write_all(payload.as_bytes())
            .map_err(|e| Error::Protocol {
                protocol: "qga",
                message: format!("write failed for '{command}': {e}"),
            })?;
        self.writer.flush().map_err(|e| Error::Protocol {
            protocol: "qga",
            message: format!("flush failed for '{command}': {e}"),
        })?;

        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| Error::Protocol {
                protocol: "qga",
                message: format!("read failed for '{command}': {e}"),
            })?;
        if n == 0 {
            return Err(Error::Protocol {
                protocol: "qga",
                message: "unexpected EOF on QGA socket".into(),
            });
        }
        let msg: Value = serde_json::from_str(&line).map_err(|e| Error::Protocol {
            protocol: "qga",
            message: format!("invalid JSON from QGA: {e}"),
        })?;
        if let Some(err) = msg.get("error") {
            return Err(Error::Protocol {
                protocol: "qga",
                message: format!("command '{command}' returned error: {err}"),
            });
        }
        msg.get("return").cloned().ok_or_else(|| Error::Protocol {
            protocol: "qga",
            message: format!("unexpected QGA response to '{command}': {msg}"),
        })
    }
}

/// Execute a command in the guest, preferring `qemu-guest-agent` (`qga.sock`)
/// and falling back to SSH over `passt` when networking is online and a TCP
/// port forward to guest port 22 is configured.
pub fn exec_in_guest(
    config: &VmConfig,
    runtime: &RuntimePaths,
    cmd: &[String],
    ssh_user: Option<&str>,
) -> Result<GuestExecOutput> {
    let (program, args) = cmd
        .split_first()
        .ok_or_else(|| Error::Validation("exec command must not be empty".into()))?;

    // 0. Try native `crucible-guestd` over `virtio-vsock` first (only for running native VMs).
    if (runtime.cua_socket().exists() || runtime.vmm_socket().exists())
        && Path::new("/dev/vhost-vsock").exists()
    {
        let cid = crate::guestd::derive_vsock_cid(&config.name) as u32;
        if let Ok(mut guestd) =
            crate::guestd::GuestdClient::connect_vsock(cid, crate::guestd::CRUCIBLE_GUESTD_PORT)
        {
            return guestd.exec(program, args);
        }
    }

    // 1. Try qemu-guest-agent next.
    let qga_sock = runtime.qga_socket();
    if qga_sock.exists()
        && let Ok(mut qga) = QgaClient::connect(&qga_sock)
        && qga.ping().is_ok()
    {
        return qga.exec(program, args, QGA_EXEC_DEFAULT_TIMEOUT);
    }

    // 2. Fallback to SSH over passt only when networking is online.
    if !config.network.online {
        return Err(Error::Protocol {
            protocol: "qga",
            message: "qemu-guest-agent is not responding and VM networking is offline (SSH fallback unavailable)".into(),
        });
    }

    let ssh_port = config
        .network
        .port_forwards
        .iter()
        .find(|pf| pf.protocol == PortProtocol::Tcp && pf.guest_port == 22)
        .map(|pf| pf.host_port);

    if let Some(host_port) = ssh_port {
        let user = ssh_user.unwrap_or("root");
        return exec_via_ssh(host_port, user, &runtime.known_hosts_file(), cmd);
    }

    Err(Error::Protocol {
        protocol: "qga",
        message: "qemu-guest-agent is not responding and no TCP port forward to guest port 22 is configured for SSH fallback".into(),
    })
}

/// Run a command in the guest over SSH via a `passt` localhost port forward,
/// preserving exact argument boundaries via POSIX single-quoting and using a
/// per-VM `known_hosts` file.
pub fn exec_via_ssh(
    host_port: u16,
    user: &str,
    known_hosts: &Path,
    cmd: &[String],
) -> Result<GuestExecOutput> {
    validate_ssh_user(user)?;
    let remote_cmd = build_ssh_remote_command(cmd)?;

    let output = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            &format!("UserKnownHostsFile={}", known_hosts.display()),
            "-o",
            "ConnectTimeout=5",
            "-p",
            &host_port.to_string(),
            "-l",
            user,
            "--",
            "127.0.0.1",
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

/// Validate an SSH username so it cannot inject OpenSSH options.
pub fn validate_ssh_user(user: &str) -> Result<()> {
    if user.is_empty() || user.starts_with('-') {
        return Err(Error::Validation(format!("invalid SSH username '{user}'")));
    }
    if !user
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(Error::Validation(format!(
            "invalid SSH username '{user}': contains disallowed characters"
        )));
    }
    Ok(())
}

/// Quote each argument for POSIX `/bin/sh` so SSH preserves exact argv
/// boundaries (spaces, quotes, empty strings, shell metacharacters).
pub fn build_ssh_remote_command(cmd: &[String]) -> Result<String> {
    if cmd.is_empty() {
        return Err(Error::Validation("exec command must not be empty".into()));
    }
    Ok(cmd
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" "))
}

fn shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_owned();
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

/// Probe the honest live status of a VM from its runtime directory, QMP,
/// QGA, and serial socket.
pub fn query_vm_status(name: &str, runtime: &RuntimePaths) -> Result<VmStatus> {
    let state_manifest = RuntimeState::load(runtime)?;
    let alive_state = state_manifest.filter(|s| crate::supervisor::is_vm_state_alive(s, runtime));

    let Some(rt_state) = alive_state else {
        return Ok(VmStatus {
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
        });
    };

    let (qmp_state, display_size) = match QmpClient::connect(&runtime.qmp_socket()) {
        Ok(mut qmp) => {
            let st = qmp
                .query_status()
                .map(|s| s.status)
                .unwrap_or_else(|_| "unknown".into());
            let size = qmp.query_display_size().ok();
            (st, size)
        }
        Err(_) => {
            // Native `crucible-vmm` exposes `cua.sock` + `vmm.sock` (and `display.sock` when
            // graphical) instead of QEMU's `qmp.sock`. Query `cua.sock` for live paused state
            // and display dimensions when available.
            if runtime.cua_socket().exists()
                && let Ok(resp) = crucible_vmm::cua_server::send_cua_request(
                    &runtime.cua_socket(),
                    &crucible_vmm::CuaRequest::Status,
                )
                && resp.ok
            {
                let st = if resp.paused == Some(true) {
                    "paused".into()
                } else {
                    "running".into()
                };
                let size = resp
                    .frame
                    .filter(|f| f.width > 0 && f.height > 0)
                    .map(|f| (f.width, f.height));
                (st, size)
            } else if runtime.vmm_socket().exists() || runtime.display_socket().exists() {
                ("running".into(), None)
            } else {
                ("starting".into(), None)
            }
        }
    };

    let guest_agent = runtime.qga_socket().exists()
        && QgaClient::connect(&runtime.qga_socket())
            .ok()
            .and_then(|mut c| c.ping().ok())
            .is_some();

    Ok(VmStatus {
        name: name.to_owned(),
        state: qmp_state,
        pid: Some(rt_state.qemu.pid),
        display_size,
        guest_agent,
        serial_ready: is_serial_ready(runtime),
        ephemeral: rt_state.ephemeral,
        headless: rt_state.headless,
        embedded_display: rt_state.embedded_display,
        secure_boot: rt_state.secure_boot,
        tpm: rt_state.tpm,
        graphics_backend: Some(rt_state.graphics_backend),
    })
}

fn decode_b64_field(val: &Value, key: &str) -> String {
    val.get(key)
        .and_then(Value::as_str)
        .and_then(|s| BASE64.decode(s).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// Wait for `duration` using a Linux `timerfd` + `poll` (event-driven kernel
/// timer for QGA `guest-exec-status` backoff, never `std::thread::sleep`).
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
    #[allow(unsafe_code, reason = "wrap timerfd in OwnedFd for guaranteed close")]
    // SAFETY: `raw_fd` was just returned by `timerfd_create`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: duration.as_secs() as libc::time_t,
            tv_nsec: i64::from(duration.subsec_nanos()),
        },
    };
    #[allow(unsafe_code, reason = "arm one-shot timerfd")]
    // SAFETY: `fd` is valid and `spec` is initialized.
    let set_rc = unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
    if set_rc == 0 {
        let mut pfd = [libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        #[allow(unsafe_code, reason = "wait on timerfd via poll")]
        // SAFETY: `pfd` is a valid 1-element pollfd array.
        let _ = unsafe { libc::poll(pfd.as_mut_ptr(), 1, -1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CreationMode;
    use crate::paths::StorageLayout;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn qga_client_sync_delimited_ping_and_exec_decodes_base64_output() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("qga.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            // 1. guest-sync-delimited (emit a stale garbage line first to verify recovery)
            let mut raw = Vec::new();
            reader.read_until(b'\n', &mut raw).unwrap();
            let json_start = raw.iter().position(|&b| b == b'{').unwrap();
            let req: Value = serde_json::from_slice(&raw[json_start..]).unwrap();
            assert_eq!(req["execute"], "guest-sync-delimited");
            let token = req["arguments"]["id"].as_i64().unwrap();
            stream.write_all(b"{\"return\":\"stale\"}\n").unwrap();
            stream.write_all(&[QGA_SYNC_SENTINEL]).unwrap();
            writeln!(stream, r#"{{"return":{token}}}"#).unwrap();

            let mut line = String::new();
            // 2. guest-ping
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("guest-ping"));
            writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
            line.clear();

            // 3. guest-exec
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("guest-exec"));
            writeln!(stream, r#"{{"return":{{"pid":42}}}}"#).unwrap();
            line.clear();

            // 4. guest-exec-status (first running, then exited)
            reader.read_line(&mut line).unwrap();
            writeln!(stream, r#"{{"return":{{"exited":false}}}}"#).unwrap();
            line.clear();

            reader.read_line(&mut line).unwrap();
            let out_b64 = BASE64.encode(b"hello from guest\n");
            writeln!(
                stream,
                r#"{{"return":{{"exited":true,"exitcode":0,"out-data":"{out_b64}"}}}}"#
            )
            .unwrap();
        });

        let mut client = QgaClient::connect(&sock_path).unwrap();
        client.ping().unwrap();
        let res = client
            .exec("echo", &["hello".into()], Duration::from_secs(5))
            .unwrap();
        assert_eq!(res.transport, "qga");
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "hello from guest\n");
        assert_eq!(res.stderr, "");

        server.join().unwrap();
    }

    #[test]
    fn ssh_quoting_and_offline_rejection_work() {
        assert!(validate_ssh_user("root").is_ok());
        assert!(validate_ssh_user("sid.dev_1").is_ok());
        assert!(validate_ssh_user("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_user("a b").is_err());

        let cmd = vec![
            "printf".into(),
            "%s\n".into(),
            "hello world".into(),
            "it's $HOME; rm -rf /".into(),
            "".into(),
        ];
        let quoted = build_ssh_remote_command(&cmd).unwrap();
        assert_eq!(
            quoted,
            "'printf' '%s\n' 'hello world' 'it'\\''s $HOME; rm -rf /' ''"
        );

        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("offline").unwrap();
        let mut cfg = VmConfig::new("offline", CreationMode::LiveIso);
        cfg.iso = Some(tmp.path().join("x.iso"));
        cfg.network.online = false;

        let err = exec_in_guest(&cfg, &rt, &["true".into()], None).unwrap_err();
        assert!(err.to_string().contains("offline"));
    }
}
