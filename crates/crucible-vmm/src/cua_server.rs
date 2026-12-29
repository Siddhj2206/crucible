//! First-class Skydive Computer-Use (`cua.sock`) server and `ScanoutBroker`.
//!
//! Exposes a zero-idle-CPU Unix socket (`cua.sock`) inside `crucible vmm-worker`
//! for AI agents, the CLI (`crucible cua`, `crucible screenshot`), and Crucible's
//! Triton GUI:
//! - Event-driven `DamageRect` perception (`wait_change`, `wait_idle`)
//! - `ScanoutBroker` with immutable sealed `memfd` snapshots and PNG export
//! - Serialized `ActionBatch` execution with `VirtioInputMux` human/agent arbitration
//! - Sub-50ms CoW `checkpoint` / `rewind` / `pause` / `resume`

#![allow(
    unsafe_code,
    reason = "Audited memfd_create + F_ADD_SEALS for ScanoutBroker and epoll loop for CuaServer"
)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vmm_sys_util::eventfd::EventFd;

use crate::checkpoint::{CheckpointInfo, RewindReport};
use crate::cua::{ActionBatch, BatchReport, CuaAction, FrameMeta, FrameSurface, execute_batch};
use crate::error::{Result, VmmError};
use crate::machine::VmmControlHandle;
use crate::virtio::input::{
    InputArbitrationPolicy, InputArbitrationStatus, InputSource, VirtioInputMux,
};

const CUA_DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CUA_LINE_BYTES: usize = 4 * 1024 * 1024;
const EPOLL_LISTEN: u64 = 1;
const EPOLL_STOP: u64 = 2;

/// Creates an immutable, sealed `memfd` containing a snapshot of RGBA pixels.
fn create_sealed_memfd(rgba: &[u8]) -> Option<OwnedFd> {
    if rgba.is_empty() {
        return None;
    }
    // SAFETY: `memfd_create` with a static C string and `MFD_CLOEXEC | MFD_ALLOW_SEALING`.
    let raw_fd = unsafe {
        libc::memfd_create(
            c"crucible-cua-cap".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw_fd < 0 {
        return None;
    }
    // SAFETY: `raw_fd` is a newly created valid memfd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: `fd` is valid and `rgba.len()` fits in `off_t`.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), rgba.len() as libc::off_t) } != 0 {
        return None;
    }
    let file = File::from(fd);
    file.write_all_at(rgba, 0).ok()?;
    let fd = OwnedFd::from(file);
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
    // SAFETY: `fd` is a valid memfd created with `MFD_ALLOW_SEALING`.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return None;
    }
    Some(fd)
}

/// Manages immutable sealed `memfd` snapshots and PNG export over [`FrameSurface`].
pub struct ScanoutBroker {
    surface: Arc<FrameSurface>,
}

impl ScanoutBroker {
    pub fn new(surface: Arc<FrameSurface>) -> Self {
        Self { surface }
    }

    pub fn surface(&self) -> &Arc<FrameSurface> {
        &self.surface
    }

    /// Snapshots the latest RGBA8888 frame into a fresh, read-only sealed `memfd`.
    pub fn capture_sealed_memfd(&self) -> Option<(u32, u32, u64, OwnedFd)> {
        let (w, h, generation, pixels) = self.surface.snapshot_rgba();
        let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if w == 0 || h == 0 || pixels.len() < expected {
            return None;
        }
        let fd = create_sealed_memfd(&pixels[..expected])?;
        Some((w, h, generation, fd))
    }

    /// Captures the latest frame and encodes it as a PNG file at `dest`.
    pub fn capture_png(&self, dest: &Path) -> Result<(u32, u32, u64)> {
        let (w, h, generation, pixels) = self.surface.snapshot_rgba();
        let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if w == 0 || h == 0 || pixels.len() < expected {
            return Err(VmmError::Config(
                "no scanout frame available yet (display not flushed or VM is headless)".into(),
            ));
        }
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let file = File::create(dest)?;
        let writer = BufWriter::new(file);
        let mut encoder = png::Encoder::new(writer, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut png_writer = encoder
            .write_header()
            .map_err(|e| VmmError::Config(format!("PNG header error: {e}")))?;
        png_writer
            .write_image_data(&pixels[..expected])
            .map_err(|e| VmmError::Config(format!("PNG encode error: {e}")))?;
        png_writer
            .finish()
            .map_err(|e| VmmError::Config(format!("PNG finish error: {e}")))?;
        Ok((w, h, generation))
    }
}

/// Which input source's held keys/buttons to release.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseInputSource {
    #[default]
    Agent,
    Human,
    All,
}

/// JSON-line request accepted by [`CuaServer`] over `cua.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CuaRequest {
    Status,
    Batch {
        actions: Vec<CuaAction>,
    },
    WaitChange {
        since_generation: u64,
        #[serde(default = "default_wait_timeout_ms")]
        timeout_ms: u64,
    },
    WaitIdle {
        #[serde(default = "default_quiet_ms")]
        quiet_ms: u64,
        #[serde(default = "default_wait_timeout_ms")]
        timeout_ms: u64,
    },
    Capture {
        path: PathBuf,
    },
    ReleaseInput {
        #[serde(default)]
        source: ReleaseInputSource,
    },
    SetInputPolicy {
        policy: InputArbitrationPolicy,
    },
    Checkpoint {
        name: String,
    },
    Rewind {
        name: String,
    },
    ListCheckpoints,
    DeleteCheckpoint {
        name: String,
    },
    Pause,
    Resume,
}

fn default_wait_timeout_ms() -> u64 {
    5_000
}

fn default_quiet_ms() -> u64 {
    250
}

/// JSON-line response emitted by [`CuaServer`] over `cua.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuaResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<FrameMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputArbitrationStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind: Option<RewindReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<Vec<CheckpointInfo>>,
}

impl CuaResponse {
    fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            frame: None,
            input: None,
            paused: None,
            batch: None,
            changed: None,
            settled: None,
            capture_path: None,
            checkpoint: None,
            rewind: None,
            checkpoints: None,
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            frame: None,
            input: None,
            paused: None,
            batch: None,
            changed: None,
            settled: None,
            capture_path: None,
            checkpoint: None,
            rewind: None,
            checkpoints: None,
        }
    }
}

/// Reads a single newline-delimited line up to `max_bytes`, rejecting oversized lines
/// instead of silently splitting them into multiple protocol records.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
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
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request line exceeds maximum length",
                ));
            }
            buf.extend_from_slice(&available[..=pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if buf.len() + len > max_bytes {
            // Drain until newline or EOF so the stream does not desynchronize.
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
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request line exceeds maximum length",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    let text = String::from_utf8(buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(text))
}

/// Sends a single [`CuaRequest`] to a running VM's `cua.sock` and returns the parsed response.
pub fn send_cua_request(socket_path: &Path, req: &CuaRequest) -> Result<CuaResponse> {
    let mut stream = UnixStream::connect(socket_path)?;
    let read_timeout = match req {
        CuaRequest::WaitChange { timeout_ms, .. } | CuaRequest::WaitIdle { timeout_ms, .. } => {
            Duration::from_millis(timeout_ms.saturating_add(5_000)).max(CUA_DEFAULT_IO_TIMEOUT)
        }
        _ => CUA_DEFAULT_IO_TIMEOUT,
    };
    stream.set_read_timeout(Some(read_timeout))?;
    stream.set_write_timeout(Some(CUA_DEFAULT_IO_TIMEOUT))?;

    let mut line = serde_json::to_string(req)
        .map_err(|e| VmmError::Config(format!("failed to encode CUA request: {e}")))?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let Some(resp_line) = read_bounded_line(&mut reader, MAX_CUA_LINE_BYTES)? else {
        return Err(VmmError::Config(
            "unexpected EOF from cua.sock before response".into(),
        ));
    };
    serde_json::from_str(&resp_line)
        .map_err(|e| VmmError::Config(format!("invalid CUA response JSON: {e}")))
}

/// Zero-idle-CPU multi-client `cua.sock` server running inside `crucible vmm-worker`.
pub struct CuaServer {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    stop_fd: EventFd,
    handle: Option<JoinHandle<()>>,
}

impl CuaServer {
    /// Starts the `cua.sock` listener bound at `socket_path`.
    pub fn start(
        socket_path: PathBuf,
        ctl: VmmControlHandle,
        surface: Arc<FrameSurface>,
        input_mux: Option<VirtioInputMux>,
    ) -> Result<Self> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;

        let stop_fd = EventFd::new(libc::EFD_NONBLOCK)?;
        let stop_fd_clone = stop_fd.try_clone()?;
        let broker = Arc::new(ScanoutBroker::new(surface));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("crucible-cua-srv".into())
            .spawn(move || {
                run_cua_accept_loop(listener, stop_fd_clone, stop_bg, ctl, broker, input_mux);
            })?;

        Ok(Self {
            socket_path,
            stop,
            stop_fd,
            handle: Some(handle),
        })
    }
}

impl Drop for CuaServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.stop_fd.write(1);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn run_cua_accept_loop(
    listener: UnixListener,
    stop_fd: EventFd,
    stop: Arc<AtomicBool>,
    ctl: VmmControlHandle,
    broker: Arc<ScanoutBroker>,
    input_mux: Option<VirtioInputMux>,
) {
    // SAFETY: Standard Linux `epoll_create1(EPOLL_CLOEXEC)`.
    let ep_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if ep_raw < 0 {
        return;
    }
    // SAFETY: `ep_raw` is a valid newly created epoll fd.
    let epoll_fd = unsafe { OwnedFd::from_raw_fd(ep_raw) };

    let mut ev_listen = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: EPOLL_LISTEN,
    };
    let mut ev_stop = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: EPOLL_STOP,
    };
    // SAFETY: `epoll_fd`, `listener`, and `stop_fd` are valid open descriptors.
    unsafe {
        let _ = libc::epoll_ctl(
            epoll_fd.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            listener.as_raw_fd(),
            &mut ev_listen,
        );
        let _ = libc::epoll_ctl(
            epoll_fd.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            stop_fd.as_raw_fd(),
            &mut ev_stop,
        );
    }

    let mut clients: Vec<JoinHandle<()>> = Vec::new();
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: `epoll_fd` is valid and `events` is a valid stack array.
        let n = unsafe {
            libc::epoll_wait(
                epoll_fd.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                -1,
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        let mut should_stop = false;
        for ev in &events[..n as usize] {
            if ev.u64 == EPOLL_STOP {
                should_stop = true;
                break;
            }
            if ev.u64 == EPOLL_LISTEN {
                while let Ok((stream, _)) = listener.accept() {
                    let _ = stream.set_nonblocking(false);
                    let ctl_c = ctl.clone();
                    let broker_c = Arc::clone(&broker);
                    let mux_c = input_mux.clone();
                    let stop_c = Arc::clone(&stop);
                    if let Ok(h) = thread::Builder::new()
                        .name("crucible-cua-cli".into())
                        .spawn(move || {
                            handle_cua_client(stream, &stop_c, &ctl_c, &broker_c, mux_c.as_ref());
                        })
                    {
                        clients.push(h);
                    }
                }
            }
        }
        // Reap finished client threads opportunistically.
        clients.retain(|h| !h.is_finished());
        if should_stop {
            break;
        }
    }

    // Wake any waiters and join in-flight client handlers before returning so no
    // detached thread retains the old platform/checkpoint handles across VM resets.
    broker.surface().wake_waiters();
    for h in clients {
        let _ = h.join();
    }
}

fn handle_cua_client(
    stream: UnixStream,
    stop: &AtomicBool,
    ctl: &VmmControlHandle,
    broker: &ScanoutBroker,
    input_mux: Option<&VirtioInputMux>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(CUA_DEFAULT_IO_TIMEOUT));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    while !stop.load(Ordering::Acquire) {
        let line = match read_bounded_line(&mut reader, MAX_CUA_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(err) => {
                let resp = CuaResponse::err(err.to_string());
                if let Ok(mut encoded) = serde_json::to_string(&resp) {
                    encoded.push('\n');
                    let _ = writer.write_all(encoded.as_bytes());
                    let _ = writer.flush();
                }
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<CuaRequest>(trimmed) {
            Ok(req) => dispatch_cua_request(req, ctl, broker, input_mux),
            Err(err) => CuaResponse::err(format!("invalid request JSON: {err}")),
        };
        if let Ok(mut encoded) = serde_json::to_string(&resp) {
            encoded.push('\n');
            if writer.write_all(encoded.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        }
    }
}

fn dispatch_cua_request(
    req: CuaRequest,
    ctl: &VmmControlHandle,
    broker: &ScanoutBroker,
    input_mux: Option<&VirtioInputMux>,
) -> CuaResponse {
    match req {
        CuaRequest::Status => {
            let mut resp = CuaResponse::ok();
            resp.frame = Some(broker.surface().snapshot_meta());
            resp.input = input_mux.map(VirtioInputMux::arbitration_status);
            resp.paused = Some(ctl.is_paused());
            resp.checkpoints = Some(ctl.list_checkpoints());
            resp
        }
        CuaRequest::Batch { actions } => {
            let Some(mux) = input_mux else {
                return CuaResponse::err("VM is headless (no virtio-input device attached)");
            };
            let _batch_guard = mux.lock_batch();
            let mut actuator = mux.clone();
            let report = execute_batch(&ActionBatch { actions }, broker.surface(), &mut actuator);
            let mut resp = CuaResponse::ok();
            resp.frame = Some(report.frame.clone());
            resp.batch = Some(report);
            resp
        }
        CuaRequest::WaitChange {
            since_generation,
            timeout_ms,
        } => {
            let updated = broker
                .surface()
                .wait_for_change(since_generation, Duration::from_millis(timeout_ms));
            let mut resp = CuaResponse::ok();
            resp.changed = Some(updated.is_some());
            resp.frame = Some(updated.unwrap_or_else(|| broker.surface().snapshot_meta()));
            resp
        }
        CuaRequest::WaitIdle {
            quiet_ms,
            timeout_ms,
        } => {
            let settled = broker.surface().wait_for_idle(
                Duration::from_millis(quiet_ms),
                Duration::from_millis(timeout_ms),
            );
            let mut resp = CuaResponse::ok();
            resp.settled = Some(settled.is_some());
            resp.frame = Some(settled.unwrap_or_else(|| broker.surface().snapshot_meta()));
            resp
        }
        CuaRequest::Capture { path } => match broker.capture_png(&path) {
            Ok((w, h, generation)) => {
                let mut resp = CuaResponse::ok();
                resp.frame = Some(FrameMeta {
                    generation,
                    width: w,
                    height: h,
                    dirty_rects: Vec::new(),
                });
                resp.capture_path = Some(path);
                resp
            }
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::ReleaseInput { source } => {
            let Some(mux) = input_mux else {
                return CuaResponse::err("VM is headless (no virtio-input device attached)");
            };
            match source {
                ReleaseInputSource::Agent => mux.release_source(InputSource::Agent),
                ReleaseInputSource::Human => mux.release_source(InputSource::Human),
                ReleaseInputSource::All => {
                    mux.release_source(InputSource::Agent);
                    mux.release_source(InputSource::Human);
                }
            }
            let mut resp = CuaResponse::ok();
            resp.input = Some(mux.arbitration_status());
            resp
        }
        CuaRequest::SetInputPolicy { policy } => {
            let Some(mux) = input_mux else {
                return CuaResponse::err("VM is headless (no virtio-input device attached)");
            };
            mux.set_policy(policy);
            let mut resp = CuaResponse::ok();
            resp.input = Some(mux.arbitration_status());
            resp
        }
        CuaRequest::Checkpoint { name } => match ctl.checkpoint(&name) {
            Ok(info) => {
                let mut resp = CuaResponse::ok();
                resp.checkpoint = Some(info);
                resp
            }
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::Rewind { name } => match ctl.rewind(&name) {
            Ok(report) => {
                let mut resp = CuaResponse::ok();
                resp.rewind = Some(report);
                resp
            }
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::ListCheckpoints => {
            let mut resp = CuaResponse::ok();
            resp.checkpoints = Some(ctl.list_checkpoints());
            resp
        }
        CuaRequest::DeleteCheckpoint { name } => match ctl.delete_checkpoint(&name) {
            Ok(deleted) => {
                if deleted {
                    let mut resp = CuaResponse::ok();
                    resp.checkpoints = Some(ctl.list_checkpoints());
                    resp
                } else {
                    CuaResponse::err(format!("checkpoint '{name}' not found"))
                }
            }
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::Pause => match ctl.pause() {
            Ok(()) => {
                let mut resp = CuaResponse::ok();
                resp.paused = Some(ctl.is_paused());
                resp
            }
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::Resume => {
            ctl.resume();
            let mut resp = CuaResponse::ok();
            resp.paused = Some(ctl.is_paused());
            resp
        }
    }
}
