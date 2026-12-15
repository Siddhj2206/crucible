//! QEMU Guest Agent (`qga.sock`) exec client, SSH-over-`passt` fallback,
//! and honest live VM status reporting.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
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
use crate::supervisor::{RuntimeState, is_pid_alive};

const QGA_IO_TIMEOUT: Duration = Duration::from_secs(3);
const QGA_EXEC_DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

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

/// Honest runtime status report for a VM (used by `crucible status` and GUI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStatus {
    /// VM name.
    pub name: String,
    /// High-level run state (`"running"`, `"paused"`, `"stopped"`, etc.).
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
    /// Connect to `qga.sock` with a short I/O timeout.
    pub fn connect(socket_path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket_path).map_err(|e| Error::io(socket_path, e))?;
        stream
            .set_read_timeout(Some(QGA_IO_TIMEOUT))
            .map_err(|e| Error::io(socket_path, e))?;
        stream
            .set_write_timeout(Some(QGA_IO_TIMEOUT))
            .map_err(|e| Error::io(socket_path, e))?;
        let writer = stream.try_clone().map_err(|e| Error::io(socket_path, e))?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
        })
    }

    /// Check whether the guest agent is responsive (`guest-ping`).
    pub fn ping(&mut self) -> Result<()> {
        let _ = self.execute("guest-ping", None)?;
        Ok(())
    }

    /// Execute a command inside the guest via `guest-exec` + `guest-exec-status`.
    pub fn exec(
        &mut self,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<GuestExecOutput> {
        let ret = self.execute(
            "guest-exec",
            Some(json!({
                "path": program,
                "arg": args,
                "capture-output": true,
            })),
        )?;

        let pid = ret
            .get("pid")
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::Protocol {
                protocol: "qga",
                message: format!("guest-exec response missing pid: {ret}"),
            })?;

        let deadline = Instant::now() + timeout;
        loop {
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
                return Ok(GuestExecOutput {
                    transport: "qga".into(),
                    exit_code,
                    stdout,
                    stderr,
                });
            }

            if Instant::now() >= deadline {
                return Err(Error::Timeout(format!(
                    "guest-exec pid {pid} ({program}) to exit"
                )));
            }

            // Brief kernel wait between guest-exec-status queries (QGA has no push event).
            wait_ms_via_poll(25);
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
/// and falling back to SSH over `passt` if a TCP port forward to guest port 22
/// is configured.
pub fn exec_in_guest(
    config: &VmConfig,
    runtime: &RuntimePaths,
    cmd: &[String],
    ssh_user: Option<&str>,
) -> Result<GuestExecOutput> {
    let (program, args) = cmd
        .split_first()
        .ok_or_else(|| Error::Validation("exec command must not be empty".into()))?;

    // 1. Try qemu-guest-agent first.
    let qga_sock = runtime.qga_socket();
    if qga_sock.exists()
        && let Ok(mut qga) = QgaClient::connect(&qga_sock)
        && qga.ping().is_ok()
    {
        return qga.exec(program, args, QGA_EXEC_DEFAULT_TIMEOUT);
    }

    // 2. Fallback to SSH over passt if guest port 22 is forwarded.
    let ssh_port = config
        .network
        .port_forwards
        .iter()
        .find(|pf| pf.protocol == PortProtocol::Tcp && pf.guest_port == 22)
        .map(|pf| pf.host_port);

    if let Some(host_port) = ssh_port {
        let user = ssh_user.unwrap_or("root");
        return exec_via_ssh(host_port, user, cmd);
    }

    Err(Error::Protocol {
        protocol: "qga",
        message: "qemu-guest-agent is not responding and no TCP port forward to guest port 22 is configured for SSH fallback".into(),
    })
}

/// Run a command in the guest over SSH via a `passt` localhost port forward.
pub fn exec_via_ssh(host_port: u16, user: &str, cmd: &[String]) -> Result<GuestExecOutput> {
    let output = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
            "-p",
            &host_port.to_string(),
            &format!("{user}@127.0.0.1"),
            "--",
        ])
        .args(cmd)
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

/// Probe the honest live status of a VM from its runtime directory, QMP,
/// QGA, and serial socket.
pub fn query_vm_status(name: &str, runtime: &RuntimePaths) -> Result<VmStatus> {
    let state_manifest = RuntimeState::load(runtime)?;
    let alive_state = state_manifest.filter(|s| is_pid_alive(s.qemu_pid));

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
            graphics_backend: None,
        });
    };

    let qmp_state = QmpClient::connect(&runtime.qmp_socket())
        .ok()
        .and_then(|mut c| c.query_status().ok())
        .map(|s| s.status)
        .unwrap_or_else(|| "running".into());

    let guest_agent = runtime.qga_socket().exists()
        && QgaClient::connect(&runtime.qga_socket())
            .ok()
            .and_then(|mut c| c.ping().ok())
            .is_some();

    Ok(VmStatus {
        name: name.to_owned(),
        state: qmp_state,
        pid: Some(rt_state.qemu_pid),
        display_size: None,
        guest_agent,
        serial_ready: is_serial_ready(runtime),
        ephemeral: rt_state.ephemeral,
        headless: rt_state.headless,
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

fn wait_ms_via_poll(ms: i32) {
    #[allow(
        unsafe_code,
        reason = "poll with empty fd set waits briefly for async QGA exec completion without std::thread::sleep"
    )]
    // SAFETY: `poll(null, 0, ms)` is a standard POSIX kernel wait taking no pointers.
    let _ = unsafe { libc::poll(std::ptr::null_mut(), 0, ms) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn qga_client_ping_and_exec_decodes_base64_output() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("qga.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();

            // 1. guest-ping
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("guest-ping"));
            writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
            line.clear();

            // 2. guest-exec
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("guest-exec"));
            writeln!(stream, r#"{{"return":{{"pid":42}}}}"#).unwrap();
            line.clear();

            // 3. guest-exec-status (first running, then exited)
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
}
