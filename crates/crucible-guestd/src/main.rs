//! `crucible-guestd` — lightweight static Linux guest daemon for Crucible VMs.
//!
//! Listens on `AF_VSOCK` (`VMADDR_CID_ANY`, port `4444`) — or `--unix <path>` for
//! local testing — with 0% idle CPU and handles JSON-line RPC requests:
//! - `ping`: daemon health, hostname, PID
//! - `exec`: run commands with captured stdout/stderr/exit code
//! - `clipboard_get` / `clipboard_set`: Wayland (`wl-paste`/`wl-copy`) & X11 clipboard bridge
//! - `type_unicode`: inject arbitrary Unicode strings via `wtype`/`ydotool`
//! - `atspi_tree`: query the desktop AT-SPI2 accessibility tree for AI agents
//!
//! Security boundary: on `AF_VSOCK`, only connections originating from the host
//! hypervisor (`VMADDR_CID_HOST = 2`) are accepted; all other peers are dropped.

#![allow(
    unsafe_code,
    reason = "Audited Linux AF_VSOCK socket/bind/listen/accept4 syscalls"
)]

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default `virtio-vsock` port for `crucible-guestd`.
const DEFAULT_VSOCK_PORT: u32 = 4444;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EXEC_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum GuestdRequest {
    Ping,
    Exec {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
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
        #[serde(default = "default_max_depth")]
        max_depth: usize,
        #[serde(default = "default_max_nodes")]
        max_nodes: usize,
    },
}

fn default_max_depth() -> usize {
    8
}

fn default_max_nodes() -> usize {
    256
}

#[derive(Debug, Serialize)]
struct GuestdResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<Value>,
}

impl GuestdResponse {
    fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            version: None,
            hostname: None,
            pid: None,
            exit_code: None,
            stdout: None,
            stderr: None,
            text: None,
            method: None,
            tree: None,
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            version: None,
            hostname: None,
            pid: None,
            exit_code: None,
            stdout: None,
            stderr: None,
            text: None,
            method: None,
            tree: None,
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut unix_path: Option<PathBuf> = None;
    let mut port: u32 = DEFAULT_VSOCK_PORT;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--unix" => {
                if let Some(p) = args.get(i + 1) {
                    unix_path = Some(PathBuf::from(p));
                    i += 2;
                    continue;
                }
            }
            "--port" => {
                if let Some(p) = args.get(i + 1)
                    && let Ok(parsed) = p.parse::<u32>()
                {
                    port = parsed;
                    i += 2;
                    continue;
                }
            }
            "--version" | "-V" => {
                println!("crucible-guestd {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!(
                    "crucible-guestd [--port <vsock_port>] [--unix <socket_path>]\n\
                     Default: listen on AF_VSOCK VMADDR_CID_ANY:{DEFAULT_VSOCK_PORT}"
                );
                return;
            }
            _ => {}
        }
        i += 1;
    }

    let res = if let Some(path) = unix_path {
        bind_unix(&path).and_then(serve_unix_listener)
    } else {
        serve_vsock(port)
    };
    if let Err(err) = res {
        eprintln!("crucible-guestd: {err}");
        std::process::exit(1);
    }
}

fn bind_unix(path: &Path) -> io::Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to remove non-socket path {}", path.display()),
            ));
        }
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn serve_unix_listener(listener: UnixListener) -> io::Result<()> {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        thread::spawn(move || {
            let Ok(writer) = stream.try_clone() else {
                return;
            };
            handle_connection(stream, writer);
        });
    }
    Ok(())
}

fn serve_vsock(port: u32) -> io::Result<()> {
    // SAFETY: Standard Linux `socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0)`.
    let raw = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a valid newly created vsock descriptor.
    let listener = unsafe { OwnedFd::from_raw_fd(raw) };

    // SAFETY: `libc::sockaddr_vm` is a plain C struct where all-zeroes is valid.
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_port = port;
    addr.svm_cid = libc::VMADDR_CID_ANY;

    // SAFETY: `listener` and `addr` are valid for `bind`.
    let rc = unsafe {
        libc::bind(
            listener.as_raw_fd(),
            (&addr as *const libc::sockaddr_vm).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `listener` is bound; listen with backlog 16.
    if unsafe { libc::listen(listener.as_raw_fd(), 16) } < 0 {
        return Err(io::Error::last_os_error());
    }

    loop {
        // SAFETY: `libc::sockaddr_vm` is a plain C struct where all-zeroes is valid.
        let mut peer: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        let mut peer_len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        // SAFETY: `listener` is a valid listening vsock fd, `peer` is a writable stack
        // `sockaddr_vm` buffer, and `peer_len` holds its exact byte capacity.
        let client_raw = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                (&mut peer as *mut libc::sockaddr_vm).cast::<libc::sockaddr>(),
                &mut peer_len,
                libc::SOCK_CLOEXEC,
            )
        };
        if client_raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        // SAFETY: `client_raw` is a newly accepted socket fd.
        let client_fd = unsafe { OwnedFd::from_raw_fd(client_raw) };

        // Enforce host-only trust boundary: reject connections from non-host CIDs
        // (such as local guest processes on VMADDR_CID_LOCAL or sibling VMs).
        if peer.svm_cid != libc::VMADDR_CID_HOST {
            drop(client_fd);
            continue;
        }

        let Ok(writer_fd) = client_fd.try_clone() else {
            continue;
        };
        thread::spawn(move || {
            let reader = fs::File::from(client_fd);
            let writer = fs::File::from(writer_fd);
            handle_connection(reader, writer);
        });
    }
}

/// Reads a single newline-delimited record up to `max_bytes`, rejecting oversized
/// frames instead of splitting them into multiple protocol records.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos + 1 > max_bytes {
                reader.consume(pos + 1);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request exceeds maximum line length",
                ));
            }
            buf.extend_from_slice(&available[..=pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if buf.len() + len > max_bytes {
            reader.consume(len);
            loop {
                let more = reader.fill_buf()?;
                if more.is_empty() {
                    break;
                }
                if let Some(pos) = more.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let n = more.len();
                reader.consume(n);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request exceeds maximum line length",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn handle_connection<R: Read, W: Write>(reader: R, mut writer: W) {
    let mut buf_reader = BufReader::new(reader);
    loop {
        let line = match read_bounded_line(&mut buf_reader, MAX_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(err) => {
                let resp = GuestdResponse::err(err.to_string());
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    let _ = writer.write_all(out.as_bytes());
                    let _ = writer.flush();
                }
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<GuestdRequest>(trimmed) {
            Ok(req) => dispatch(req),
            Err(err) => GuestdResponse::err(format!("invalid JSON request: {err}")),
        };
        if let Ok(mut out) = serde_json::to_string(&resp) {
            out.push('\n');
            if writer.write_all(out.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        }
    }
}

fn dispatch(req: GuestdRequest) -> GuestdResponse {
    match req {
        GuestdRequest::Ping => {
            let mut r = GuestdResponse::ok();
            r.version = Some(env!("CARGO_PKG_VERSION"));
            r.hostname = fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_owned());
            r.pid = Some(std::process::id());
            r
        }
        GuestdRequest::Exec {
            program,
            args,
            cwd,
            env: extra_env,
        } => {
            let mut cmd = Command::new(&program);
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            match cmd.output() {
                Ok(out) => {
                    let mut r = GuestdResponse::ok();
                    r.exit_code = Some(out.status.code().unwrap_or(-1));
                    let stdout_slice = &out.stdout[..out.stdout.len().min(MAX_EXEC_OUTPUT_BYTES)];
                    let stderr_slice = &out.stderr[..out.stderr.len().min(MAX_EXEC_OUTPUT_BYTES)];
                    r.stdout = Some(String::from_utf8_lossy(stdout_slice).into_owned());
                    r.stderr = Some(String::from_utf8_lossy(stderr_slice).into_owned());
                    r
                }
                Err(err) => GuestdResponse::err(format!("exec '{program}' failed: {err}")),
            }
        }
        GuestdRequest::ClipboardGet => match run_clipboard_get() {
            Some((text, method)) => {
                let mut r = GuestdResponse::ok();
                r.text = Some(text);
                r.method = Some(method.into());
                r
            }
            None => GuestdResponse::err(
                "no desktop clipboard utility available (install wl-clipboard, xclip, or xsel in guest)",
            ),
        },
        GuestdRequest::ClipboardSet { text } => match run_clipboard_set(&text) {
            Some(method) => {
                let mut r = GuestdResponse::ok();
                r.method = Some(method.into());
                r
            }
            None => GuestdResponse::err(
                "failed to update desktop clipboard (install wl-clipboard, xclip, or xsel in guest)",
            ),
        },
        GuestdRequest::TypeUnicode { text } => match run_type_unicode(&text) {
            Some(method) => {
                let mut r = GuestdResponse::ok();
                r.method = Some(method.into());
                r
            }
            None => GuestdResponse::err(
                "failed to inject Unicode text (install wtype or ydotool in guest)",
            ),
        },
        GuestdRequest::AtspiTree {
            max_depth,
            max_nodes,
        } => match query_atspi_tree(max_depth, max_nodes) {
            Ok(tree) => {
                let mut r = GuestdResponse::ok();
                r.tree = Some(tree);
                r
            }
            Err(err) => GuestdResponse::err(err),
        },
    }
}

fn run_clipboard_get() -> Option<(String, &'static str)> {
    for (prog, args) in [
        ("wl-paste", &["--no-newline"][..]),
        ("xclip", &["-o", "-selection", "clipboard"][..]),
        ("xsel", &["-ob"][..]),
    ] {
        if let Ok(out) = Command::new(prog).args(args).output()
            && out.status.success()
        {
            return Some((String::from_utf8_lossy(&out.stdout).into_owned(), prog));
        }
    }
    None
}

fn run_clipboard_set(text: &str) -> Option<&'static str> {
    for (prog, args) in [
        ("wl-copy", &[][..]),
        ("xclip", &["-i", "-selection", "clipboard"][..]),
        ("xsel", &["-ib"][..]),
    ] {
        if let Ok(mut child) = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return Some(prog);
            }
        }
    }
    None
}

fn run_type_unicode(text: &str) -> Option<&'static str> {
    for (prog, args) in [
        ("wtype", vec!["--", text]),
        ("ydotool", vec!["type", "--", text]),
    ] {
        if let Ok(status) = Command::new(prog)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            && status.success()
        {
            return Some(prog);
        }
    }
    None
}

/// Queries the live GNOME/Wayland AT-SPI2 accessibility tree via Python `gi.repository.Atspi`
/// (standard on Fedora Workstation / Ubuntu / Debian desktops) with bounded depth & node count.
fn query_atspi_tree(max_depth: usize, max_nodes: usize) -> Result<Value, String> {
    const PY_SCRIPT: &str = r#"
import json, sys
max_depth = int(sys.argv[1])
max_nodes = int(sys.argv[2])
try:
    import gi
    gi.require_version('Atspi', '2.0')
    from gi.repository import Atspi
except Exception as e:
    print(json.dumps({"error": f"AT-SPI2 Python bindings unavailable: {e}"}))
    sys.exit(0)

count = 0
def walk(acc, depth):
    global count
    if acc is None or depth > max_depth or count >= max_nodes:
        return None
    count += 1
    try:
        name = acc.get_name() or ""
    except Exception:
        name = ""
    try:
        role = acc.get_role_name() or ""
    except Exception:
        role = ""
    bounds = None
    try:
        comp = acc.get_component_iface()
        if comp is not None:
            ext = comp.get_extents(Atspi.CoordType.SCREEN)
            if ext.width > 0 and ext.height > 0:
                bounds = {"x": ext.x, "y": ext.y, "w": ext.width, "h": ext.height}
    except Exception:
        pass
    children = []
    if depth < max_depth and count < max_nodes:
        try:
            n = acc.get_child_count()
        except Exception:
            n = 0
        for i in range(min(n, 64)):
            if count >= max_nodes:
                break
            try:
                c = walk(acc.get_child_at_index(i), depth + 1)
                if c is not None:
                    children.append(c)
            except Exception:
                pass
    node = {"name": name, "role": role}
    if bounds is not None:
        node["bounds"] = bounds
    if children:
        node["children"] = children
    return node

desktop = Atspi.get_desktop(0)
tree = walk(desktop, 0)
print(json.dumps({"tree": tree, "nodes": count}))
"#;

    let out = Command::new("python3")
        .args([
            "-c",
            PY_SCRIPT,
            &max_depth.to_string(),
            &max_nodes.to_string(),
        ])
        .output()
        .map_err(|e| format!("failed to run python3 for AT-SPI2 query: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "AT-SPI2 query failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("invalid AT-SPI2 JSON output: {e}"))?;
    if let Some(err) = val.get("error").and_then(Value::as_str) {
        return Err(err.to_owned());
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn unix_socket_rpc_handles_ping_exec_and_refuses_non_socket() {
        let dir = std::env::temp_dir().join(format!("crucible-guestd-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // Verify bind_unix refuses to unlink a regular file.
        let regular = dir.join("not-a-socket");
        fs::write(&regular, b"keep").expect("write regular file");
        assert!(bind_unix(&regular).is_err());
        let _ = fs::remove_file(&regular);

        // Bind BEFORE spawning the server thread so connect never polls or races.
        let sock = dir.join("guestd.sock");
        let listener = bind_unix(&sock).expect("bind unix socket");
        thread::spawn(move || {
            let _ = serve_unix_listener(listener);
        });

        let mut stream = UnixStream::connect(&sock).expect("connect to guestd unix socket");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));

        // 1. Ping
        writeln!(stream, r#"{{"op":"ping"}}"#).expect("write ping");
        let mut line = String::new();
        reader.read_line(&mut line).expect("read ping");
        let v: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(v["ok"], true);
        assert!(v["pid"].as_u64().is_some());

        // 2. Exec
        line.clear();
        writeln!(
            stream,
            r#"{{"op":"exec","program":"echo","args":["hello-guestd"]}}"#
        )
        .expect("write exec");
        reader.read_line(&mut line).expect("read exec");
        let v: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(v["ok"], true);
        assert_eq!(v["exit_code"], 0);
        assert_eq!(v["stdout"], "hello-guestd\n");

        let _ = fs::remove_file(&sock);
        let _ = fs::remove_dir(&dir);
    }
}
