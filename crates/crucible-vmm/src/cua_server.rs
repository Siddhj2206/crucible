//! First-class Skydive Computer-Use (`cua.sock`) server and `ScanoutBroker`.
//!
//! Zero `unsafe` code: uses `rustix::fs` for sealed `memfd` snapshots and
//! `vmm_sys_util::epoll::Epoll` for the 0%-idle-CPU accept loop, with bounded
//! concurrent client slots and cancellation propagation across waits/batches.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};
use serde::{Deserialize, Serialize};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::checkpoint::{CheckpointInfo, RewindReport};
use crate::cua::{
    ActionBatch, BatchReport, CuaAction, FrameMeta, FrameSurface, execute_batch_with_cancel,
};
use crate::error::{Result, VmmError};
use crate::machine::VmmControlHandle;
use crate::virtio::input::{
    InputArbitrationPolicy, InputArbitrationStatus, InputSource, VirtioInputMux,
};

const CUA_DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CUA_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_CUA_CLIENTS: usize = 16;
const EPOLL_LISTEN: u64 = 1;
const EPOLL_STOP: u64 = 2;

fn create_sealed_memfd(rgba: &[u8]) -> Option<OwnedFd> {
    if rgba.is_empty() {
        return None;
    }
    let fd = memfd_create(
        c"crucible-cua-cap",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .ok()?;
    ftruncate(&fd, rgba.len() as u64).ok()?;
    let file = File::from(fd);
    file.write_all_at(rgba, 0).ok()?;
    let fd = OwnedFd::from(file);
    fcntl_add_seals(
        &fd,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )
    .ok()?;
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

    pub fn capture_sealed_memfd(&self) -> Option<(u32, u32, u64, OwnedFd)> {
        let (w, h, generation, pixels) = self.surface.try_snapshot_rgba().ok()?;
        let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if w == 0 || h == 0 || pixels.len() < expected {
            return None;
        }
        let fd = create_sealed_memfd(&pixels[..expected])?;
        Some((w, h, generation, fd))
    }

    pub fn capture_png(&self, dest: &Path) -> Result<(u32, u32, u64)> {
        let (w, h, generation, pixels) = self
            .surface
            .try_snapshot_rgba()
            .map_err(|reason| VmmError::Config(format!("3D scanout readback failed: {reason}")))?;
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
        let mut encoder = png::Encoder::new(BufWriter::new(file), w, h);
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseInputSource {
    #[default]
    Agent,
    Human,
    All,
}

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

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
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
            ..Self::default()
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            ..Self::default()
        }
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                String::from_utf8(buf)
                    .map(Some)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let need = buf.len() + pos + 1;
            if need > max_bytes {
                reader.consume(pos + 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request line exceeds maximum length",
                ));
            }
            buf.extend_from_slice(&available[..=pos]);
            reader.consume(pos + 1);
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e));
        }
        let len = available.len();
        if buf.len() + len > max_bytes {
            reader.consume(len);
            while let Ok(more) = reader.fill_buf() {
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
}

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

struct ClientSlotGuard(Arc<AtomicUsize>);

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Zero-idle-CPU multi-client `cua.sock` server running inside `crucible vmm-worker`.
pub struct CuaServer {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    stop_fd: EventFd,
    handle: Option<JoinHandle<()>>,
}

impl CuaServer {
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
    let Ok(epoll) = Epoll::new() else {
        return;
    };
    let _ = epoll.ctl(
        ControlOperation::Add,
        listener.as_raw_fd(),
        EpollEvent::new(EventSet::IN, EPOLL_LISTEN),
    );
    let _ = epoll.ctl(
        ControlOperation::Add,
        stop_fd.as_raw_fd(),
        EpollEvent::new(EventSet::IN, EPOLL_STOP),
    );

    let active_clients = Arc::new(AtomicUsize::new(0));
    let mut clients: Vec<JoinHandle<()>> = Vec::new();
    let mut events = [EpollEvent::new(EventSet::empty(), 0); 8];

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let n = match epoll.wait(-1, &mut events) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut should_stop = false;
        for ev in &events[..n] {
            if ev.data() == EPOLL_STOP {
                should_stop = true;
                break;
            }
            if ev.data() == EPOLL_LISTEN {
                while let Ok((mut stream, _)) = listener.accept() {
                    let prev = active_clients.fetch_add(1, Ordering::AcqRel);
                    if prev >= MAX_CONCURRENT_CUA_CLIENTS {
                        active_clients.fetch_sub(1, Ordering::AcqRel);
                        let resp = CuaResponse::err("too many concurrent CUA clients");
                        if let Ok(mut encoded) = serde_json::to_string(&resp) {
                            encoded.push('\n');
                            let _ = stream.write_all(encoded.as_bytes());
                        }
                        continue;
                    }
                    let _ = stream.set_nonblocking(false);
                    let guard = ClientSlotGuard(Arc::clone(&active_clients));
                    let ctl_c = ctl.clone();
                    let broker_c = Arc::clone(&broker);
                    let mux_c = input_mux.clone();
                    let stop_c = Arc::clone(&stop);
                    if let Ok(h) = thread::Builder::new()
                        .name("crucible-cua-cli".into())
                        .spawn(move || {
                            let _slot = guard;
                            handle_cua_client(stream, &stop_c, &ctl_c, &broker_c, mux_c.as_ref());
                        })
                    {
                        clients.push(h);
                    }
                }
            }
        }
        clients.retain(|h| !h.is_finished());
        if should_stop {
            break;
        }
    }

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
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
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
                send_json_line(&mut writer, &CuaResponse::err(err.to_string()));
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<CuaRequest>(trimmed) {
            Ok(req) => dispatch_cua_request(req, stop, ctl, broker, input_mux),
            Err(err) => CuaResponse::err(format!("invalid request JSON: {err}")),
        };
        if !send_json_line(&mut writer, &resp) {
            break;
        }
    }
}

fn send_json_line(writer: &mut UnixStream, resp: &CuaResponse) -> bool {
    let Ok(mut encoded) = serde_json::to_string(resp) else {
        return false;
    };
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).is_ok() && writer.flush().is_ok()
}

fn dispatch_cua_request(
    req: CuaRequest,
    stop: &AtomicBool,
    ctl: &VmmControlHandle,
    broker: &ScanoutBroker,
    input_mux: Option<&VirtioInputMux>,
) -> CuaResponse {
    match req {
        CuaRequest::Status => CuaResponse {
            frame: Some(broker.surface().snapshot_meta()),
            input: input_mux.map(VirtioInputMux::arbitration_status),
            paused: Some(ctl.is_paused()),
            checkpoints: Some(ctl.list_checkpoints()),
            ..CuaResponse::ok()
        },
        CuaRequest::Batch { actions } => {
            let Some(mux) = input_mux else {
                return CuaResponse::err("VM is headless (no virtio-input device attached)");
            };
            let _batch_guard = mux.lock_batch();
            let mut actuator = mux.clone();
            let report = execute_batch_with_cancel(
                &ActionBatch { actions },
                broker.surface(),
                &mut actuator,
                stop,
            );
            CuaResponse {
                frame: Some(report.frame.clone()),
                batch: Some(report),
                ..CuaResponse::ok()
            }
        }
        CuaRequest::WaitChange {
            since_generation,
            timeout_ms,
        } => {
            let updated = broker.surface().wait_for_change_or_cancel(
                since_generation,
                Some(Duration::from_millis(timeout_ms)),
                stop,
            );
            CuaResponse {
                changed: Some(updated.is_some()),
                frame: Some(updated.unwrap_or_else(|| broker.surface().snapshot_meta())),
                ..CuaResponse::ok()
            }
        }
        CuaRequest::WaitIdle {
            quiet_ms,
            timeout_ms,
        } => {
            let settled = broker.surface().wait_for_idle_or_cancel(
                Duration::from_millis(quiet_ms),
                Duration::from_millis(timeout_ms),
                stop,
            );
            CuaResponse {
                settled: Some(settled.is_some()),
                frame: Some(settled.unwrap_or_else(|| broker.surface().snapshot_meta())),
                ..CuaResponse::ok()
            }
        }
        CuaRequest::Capture { path } => match broker.capture_png(&path) {
            Ok((w, h, generation)) => CuaResponse {
                frame: Some(FrameMeta {
                    generation,
                    width: w,
                    height: h,
                    dirty_rects: Vec::new(),
                }),
                capture_path: Some(path),
                ..CuaResponse::ok()
            },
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
            CuaResponse {
                input: Some(mux.arbitration_status()),
                ..CuaResponse::ok()
            }
        }
        CuaRequest::SetInputPolicy { policy } => {
            let Some(mux) = input_mux else {
                return CuaResponse::err("VM is headless (no virtio-input device attached)");
            };
            mux.set_policy(policy);
            CuaResponse {
                input: Some(mux.arbitration_status()),
                ..CuaResponse::ok()
            }
        }
        CuaRequest::Checkpoint { name } => match ctl.checkpoint(&name) {
            Ok(info) => CuaResponse {
                checkpoint: Some(info),
                ..CuaResponse::ok()
            },
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::Rewind { name } => match ctl.rewind(&name) {
            Ok(report) => CuaResponse {
                rewind: Some(report),
                ..CuaResponse::ok()
            },
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::ListCheckpoints => CuaResponse {
            checkpoints: Some(ctl.list_checkpoints()),
            ..CuaResponse::ok()
        },
        CuaRequest::DeleteCheckpoint { name } => match ctl.delete_checkpoint(&name) {
            Ok(true) => CuaResponse {
                checkpoints: Some(ctl.list_checkpoints()),
                ..CuaResponse::ok()
            },
            Ok(false) => CuaResponse::err(format!("checkpoint '{name}' not found")),
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::Pause => match ctl.pause() {
            Ok(()) => CuaResponse {
                paused: Some(ctl.is_paused()),
                ..CuaResponse::ok()
            },
            Err(err) => CuaResponse::err(err.to_string()),
        },
        CuaRequest::Resume => {
            ctl.resume();
            CuaResponse {
                paused: Some(ctl.is_paused()),
                ..CuaResponse::ok()
            }
        }
    }
}
