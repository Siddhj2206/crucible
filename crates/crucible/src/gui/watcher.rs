//! Event-driven filesystem watchers, coalesced background VM scanning, live
//! serial streaming, and background VM action workers (0% idle CPU, zero
//! `std::thread::sleep` polling).

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crucible_core::{
    BoundedLineBuffer, CreationMode, DisplayEvent, Error, FeatureMode, StorageLayout, VmConfig,
    VmStatus, create_vm, delete_vm, is_vm_running, mount_shared_folder, query_vm_session,
    read_serial_log, set_vm_iso, stop_running_vm, verify_ephemeral_overlay,
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use triton_engine::{EventSender, PortalError};
use triton_kit::ConsoleLine;

/// Snapshot of one configured VM combining persistent `vm.toml` and live state.
#[derive(Debug, Clone)]
pub struct VmSnapshot {
    pub transient: bool,
    pub graphics_error: bool,
    pub checkpoint_blockers: Vec<String>,
    pub capabilities: Option<crucible_core::VmmHandshake>,
    pub config: VmConfig,
    pub status: VmStatus,
    /// `true` when a `BootDiskImage` VM's active or persistent overlay is older
    /// than its rebuilt backing image.
    pub stale_overlay: bool,
    /// Shared folder tags that have an active `virtiofsd` socket for this running VM.
    pub active_shares: HashSet<String>,
    /// Whether native `cua.sock` is active on this running VM.
    pub cua_ready: bool,
    /// Active human/agent input arbitration policy on this running VM.
    pub input_policy: Option<crucible_vmm::virtio::input::InputArbitrationPolicy>,
    /// Active sub-50ms CoW checkpoints on this running VM.
    pub checkpoints: Vec<crucible_vmm::CheckpointInfo>,
}

/// Purpose for an asynchronous XDG Desktop Portal `FileChooser` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDialogPurpose {
    /// Pick an `.iso` or disk image inside the "New VM" creation dialog.
    NewVmMedia,
    /// Pick an `.iso` file to insert into `vm`.
    InsertIso { vm: String },
    /// Pick a host directory to share with `vm` via `virtiofsd`.
    AddSharedFolder { vm: String },
}

/// Typed background events delivered to [`super::state::CrucibleApp`] via `calloop`.
#[derive(Debug)]
pub enum GuiEvent {
    Desktop(triton_engine::services::DesktopEvent),
    /// VM inventory or runtime state changed on disk.
    VmsReloaded(Vec<VmSnapshot>),
    /// Triton updated `$XDG_STATE_HOME/triton/palette.json`.
    ThemeChanged,
    /// Serial console output lines arrived for `vm`.
    SerialBatch {
        vm: String,
        lines: Vec<ConsoleLine>,
        reset: bool,
    },
    /// Live `serial.sock` connection status changed for `vm`.
    SerialStateChanged {
        vm: String,
        generation: u64,
        connected: bool,
    },
    /// XDG Desktop Portal file/folder chooser completed.
    FileDialogResult {
        purpose: FileDialogPurpose,
        result: Result<Vec<PathBuf>, PortalError>,
    },
    /// Zero-copy DMA-BUF or 2D display event from a running VMM display socket.
    Display {
        vm: String,
        event: DisplayEvent,
    },
    /// A stream has transitioned from empty to ready.
    FrameReady,
    /// A background VM launch (`crucible run --detach`) finished.
    LaunchCompleted {
        vm: String,
        title: String,
        detail: Option<String>,
        is_error: bool,
        refresh_vms: bool,
    },
    /// A background VM action or clipboard copy finished.
    ActionCompleted {
        title: String,
        detail: Option<String>,
        is_error: bool,
        refresh_vms: bool,
        select_vm: Option<String>,
    },
}

// virglrenderer writes context failures to the worker's stderr. Read only the
// end of this launch's log, never the guest disk or the full log on every scan.
fn renderer_failed(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let start = file.metadata().map_or(0, |m| m.len().saturating_sub(16384));
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(16384).read_to_end(&mut bytes).is_err()
    {
        return false;
    }
    let log = String::from_utf8_lossy(&bytes);
    log.contains("context error reported") || log.contains("failed to dispatch DRAW_VBO")
}

/// Read all configured VMs from `layout` and query their live status.
/// Always run this off the GUI thread (e.g. via [`ScanWorker`]) because
/// `query_vm_session` talks to running VMs over `cua.sock` / `vsock`.
pub fn scan_vms(layout: &StorageLayout) -> Vec<VmSnapshot> {
    let mut names = match layout.list_vm_names() {
        Ok(names) => names,
        Err(err) => {
            tracing::warn!(%err, "failed to list VMs");
            Vec::new()
        }
    };

    // A detached ISO/image launch has a runtime manifest but no saved vm.toml.
    if let Ok(dirs) = fs::read_dir(&layout.state_dir) {
        names.extend(
            dirs.flatten()
                .filter(|d| d.path().join("state.json").is_file())
                .filter_map(|d| d.file_name().into_string().ok()),
        );
    }
    names.sort();
    names.dedup();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let Ok(vm_paths) = layout.vm_paths(&name) else {
            continue;
        };
        let Ok(rt_paths) = layout.runtime_paths(&name) else {
            continue;
        };
        let Ok(report) = query_vm_session(&name, &rt_paths) else {
            continue;
        };
        let status = report.status;
        let session = report.cua;
        let transient = !vm_paths.config_file().exists();
        let config = match VmConfig::load(&vm_paths.config_file()) {
            Ok(config) => config,
            Err(_) if status.ephemeral && transient => VmConfig::new(&name, CreationMode::LiveIso),
            Err(_) => continue,
        };

        let stale_overlay = if config.mode == CreationMode::BootDiskImage {
            config.disk.as_deref().is_some_and(|backing| {
                let persistent_stale = matches!(
                    verify_ephemeral_overlay(
                        backing,
                        &vm_paths.raw_overlay_file(),
                        &vm_paths.overlay_meta_file(),
                    ),
                    Err(Error::StaleOverlay { .. })
                );
                let runtime_stale = matches!(
                    verify_ephemeral_overlay(
                        backing,
                        &rt_paths.ephemeral_raw_overlay_file(),
                        &rt_paths.ephemeral_meta_file(),
                    ),
                    Err(Error::StaleOverlay { .. })
                );
                persistent_stale || runtime_stale
            })
        } else {
            false
        };

        let is_running = status.state == "running" || status.state == "paused";
        let active_shares = if is_running {
            config
                .shared_folders
                .iter()
                .filter(|f| {
                    fs::metadata(rt_paths.virtiofs_socket(&f.tag))
                        .map(|m| m.file_type().is_socket())
                        .unwrap_or(false)
                })
                .map(|f| f.tag.clone())
                .collect()
        } else {
            HashSet::new()
        };

        let cua_ready = session.is_some();
        let (input_policy, checkpoints, checkpoint_blockers) = session
            .map(|reply| {
                (
                    reply.input.map(|input| input.policy),
                    reply.checkpoints.unwrap_or_default(),
                    reply.checkpoint_blockers,
                )
            })
            .unwrap_or_default();

        out.push(VmSnapshot {
            transient,
            graphics_error: is_running && renderer_failed(&rt_paths.dir().join("vmm.log")),
            checkpoint_blockers,
            capabilities: report.capabilities,
            config,
            status,
            stale_overlay,
            active_shares,
            cua_ready,
            input_policy,
            checkpoints,
        });
    }
    out
}

/// Coalescing single-thread background scanner for [`scan_vms`] so the Wayland
/// GUI thread never blocks on VM socket I/O and rapid `inotify` bursts collapse
/// into one scan.
#[derive(Clone)]
pub struct ScanWorker {
    state: Arc<(Mutex<ScanState>, Condvar)>,
}

struct ScanState {
    pending: bool,
    closed: bool,
}

impl ScanWorker {
    /// Spawn the background scan thread wired to `sender`.
    pub fn start(layout: StorageLayout, sender: EventSender<GuiEvent>) -> Self {
        let state = Arc::new((
            Mutex::new(ScanState {
                pending: true,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_state = Arc::clone(&state);
        let _ = thread::Builder::new()
            .name("crucible-vm-scanner".into())
            .spawn(move || {
                let (lock, cvar) = &*worker_state;
                loop {
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    while !guard.pending && !guard.closed {
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if guard.closed {
                        return;
                    }
                    guard.pending = false;
                    drop(guard);

                    let vms = scan_vms(&layout);
                    if sender.send(GuiEvent::VmsReloaded(vms)).is_err() {
                        return;
                    }
                }
            });
        Self { state }
    }

    /// Schedule a background VM scan (coalesced if one is already queued).
    pub fn request(&self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.pending = true;
            cvar.notify_one();
        }
    }

    /// Signal the background scanner to exit cleanly.
    pub fn shutdown(&self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
            cvar.notify_one();
        }
    }
}

/// Return `true` if a `notify` event kind represents an actual mutation rather
/// than a read/open access (preventing self-triggering scan loops).
fn is_mutation_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

/// Return `true` if a mutated path inside Crucible's data/state dirs should
/// trigger a VM inventory/status rescan (ignoring `serial.log` writes).
pub(crate) fn should_trigger_vm_reload(event: &Event, vms_dir: &Path, state_dir: &Path) -> bool {
    if !is_mutation_event(&event.kind) {
        return false;
    }
    event.paths.iter().any(|path| {
        if !(path.starts_with(vms_dir) || path.starts_with(state_dir)) {
            return false;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return true;
        };
        // Ignore high-frequency log/lock writes that don't change VM inventory/status.
        !(matches!(name, "serial.log" | "passt.log")
            || name.ends_with(".lock")
            || name.starts_with(".tmp")
            || (name.ends_with(".img")
                && matches!(
                    event.kind,
                    EventKind::Modify(notify::event::ModifyKind::Data(_))
                )))
    })
}

/// Keeps Linux inotify watches alive for Crucible's VM and runtime directories.
pub struct LiveWatcher {
    _watcher: RecommendedWatcher,
}

impl LiveWatcher {
    pub fn start(layout: StorageLayout, scanner: ScanWorker) -> Option<Self> {
        let vms_dir = layout.vms_dir();
        let state_dir = layout.state_dir.clone();
        let _ = fs::create_dir_all(&vms_dir);
        let _ = fs::create_dir_all(&state_dir);

        let cb_vms_dir = vms_dir.clone();
        let cb_state_dir = state_dir.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            if !is_mutation_event(&event.kind) {
                return;
            }

            if should_trigger_vm_reload(&event, &cb_vms_dir, &cb_state_dir) {
                scanner.request();
            }
        })
        .ok()?;

        if let Err(err) = watcher.watch(&vms_dir, RecursiveMode::Recursive) {
            tracing::warn!(%err, path = %vms_dir.display(), "failed to watch VMs dir");
        }
        if let Err(err) = watcher.watch(&state_dir, RecursiveMode::Recursive) {
            tracing::warn!(%err, path = %state_dir.display(), "failed to watch state dir");
        }
        Some(Self { _watcher: watcher })
    }
}

/// The native serial log is append-only. Bound the initial read and recover
/// from truncation or replacement without replaying partial lines.
#[derive(Default)]
struct SerialTail {
    position: Option<(u64, u64)>,
    buffer: BoundedLineBuffer,
}

impl SerialTail {
    fn read(&mut self, path: &Path) -> std::io::Result<(bool, Vec<ConsoleLine>)> {
        use std::os::unix::fs::MetadataExt;
        const LIMIT: u64 = 256 * 1024;
        let mut file = fs::File::open(path)?;
        let meta = file.metadata()?;
        let end = meta.len();
        let (start, reset) = match self.position {
            Some((ino, old)) if ino == meta.ino() && old <= end && end - old <= LIMIT => {
                (old, false)
            }
            _ => (end.saturating_sub(LIMIT), true),
        };
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(end - start).read_to_end(&mut bytes)?;
        self.position = Some((meta.ino(), start + bytes.len() as u64));
        if reset {
            self.buffer = BoundedLineBuffer::default();
        }
        let lines = self
            .buffer
            .push(&String::from_utf8_lossy(&bytes))
            .into_iter()
            .map(classify_console_line)
            .collect();
        Ok((reset, lines))
    }
}

/// Manages a single live serial log or socket stream for the selected VM
/// with generation-stamped cancellation and automatic reconnect support.
#[derive(Default)]
pub struct SerialStreamHandle {
    active_vm: Option<String>,
    generation: Arc<AtomicU64>,
    cancelled: Option<Arc<AtomicBool>>,
    socket: Arc<Mutex<Option<(u64, UnixStream)>>>,
    log_watch: Option<RecommendedWatcher>,
}

impl SerialStreamHandle {
    /// Stop any active serial stream immediately by cancelling and shutting down its socket.
    pub fn stop(&mut self) {
        self.log_watch = None;
        self.active_vm = None;
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(flag) = self.cancelled.take() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Ok(mut guard) = self.socket.lock()
            && let Some((_, stream)) = guard.take()
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Clear active ownership when the current generation terminates (EOF or
    /// connect failure) so a subsequent VM start/restart reconnects cleanly.
    pub fn mark_disconnected(&mut self, vm: &str, generation: u64) {
        if self.active_vm.as_deref() == Some(vm)
            && self.generation.load(Ordering::SeqCst) == generation
        {
            self.active_vm = None;
        }
    }

    /// Start (or switch) live serial streaming for `vm` if not already streaming it.
    pub fn follow(&mut self, vm: &str, layout: &StorageLayout, sender: EventSender<GuiEvent>) {
        if self.active_vm.as_deref() == Some(vm) {
            return;
        }
        self.stop();

        let Ok(rt_paths) = layout.runtime_paths(vm) else {
            return;
        };
        let vm_name = vm.to_owned();
        let stream_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active_vm = Some(vm_name.clone());
        self.cancelled = Some(Arc::clone(&cancelled));

        // Native workers append COM1 output to serial.log. Register before
        // reading the initial tail so output cannot fall between the two.
        if !rt_paths.serial_socket().exists() && rt_paths.dir().is_dir() {
            let path = rt_paths.serial_log_file();
            let (wake, changes) = std::sync::mpsc::sync_channel(1);
            let log = path.clone();
            if let Ok(mut watcher) =
                notify::recommended_watcher(move |event: notify::Result<Event>| {
                    if let Ok(event) = event
                        && is_mutation_event(&event.kind)
                        && event.paths.contains(&log)
                    {
                        let _ = wake.try_send(());
                    }
                })
                && watcher
                    .watch(rt_paths.dir(), RecursiveMode::NonRecursive)
                    .is_ok()
            {
                self.log_watch = Some(watcher);
                let _ = thread::Builder::new()
                    .name(format!("serial-log-{vm}"))
                    .spawn(move || {
                        let mut tail = SerialTail::default();
                        let _ = sender.send(GuiEvent::SerialStateChanged {
                            vm: vm_name.clone(),
                            generation: stream_gen,
                            connected: true,
                        });
                        loop {
                            if cancelled.load(Ordering::SeqCst) {
                                break;
                            }
                            if let Ok((reset, lines)) = tail.read(&path)
                                && (reset || !lines.is_empty())
                                && !cancelled.load(Ordering::SeqCst)
                            {
                                let _ = sender.send(GuiEvent::SerialBatch {
                                    vm: vm_name.clone(),
                                    lines,
                                    reset,
                                });
                            }
                            if changes.recv().is_err() {
                                break;
                            }
                        }
                    });
                return;
            }
        }
        let socket_slot = Arc::clone(&self.socket);
        let gen_counter = Arc::clone(&self.generation);

        let _ = thread::Builder::new()
            .name(format!("crucible-serial-{vm}"))
            .spawn(move || {
                // 1. Load existing serial.log tail immediately.
                let initial = read_serial_log(&rt_paths, Some(400)).unwrap_or_default();
                if cancelled.load(Ordering::SeqCst) {
                    return;
                }
                let initial_lines = split_console_lines(&initial);
                let _ = sender.send(GuiEvent::SerialBatch {
                    vm: vm_name.clone(),
                    lines: initial_lines,
                    reset: true,
                });

                // 2. Connect to live serial.sock if the VM is running.
                let sock_path = rt_paths.serial_socket();
                let Ok(mut stream) = UnixStream::connect(&sock_path) else {
                    let _ = sender.send(GuiEvent::SerialStateChanged {
                        vm: vm_name,
                        generation: stream_gen,
                        connected: false,
                    });
                    return;
                };

                if cancelled.load(Ordering::SeqCst)
                    || gen_counter.load(Ordering::SeqCst) != stream_gen
                {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }

                if let Ok(clone) = stream.try_clone()
                    && let Ok(mut guard) = socket_slot.lock()
                {
                    if gen_counter.load(Ordering::SeqCst) == stream_gen {
                        *guard = Some((stream_gen, clone));
                    } else {
                        let _ = clone.shutdown(Shutdown::Both);
                        return;
                    }
                }
                let _ = sender.send(GuiEvent::SerialStateChanged {
                    vm: vm_name.clone(),
                    generation: stream_gen,
                    connected: true,
                });

                let mut buf = [0u8; 4096];
                let mut line_buf = BoundedLineBuffer::default();
                loop {
                    if cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            let ready: Vec<ConsoleLine> = line_buf
                                .push(&chunk)
                                .into_iter()
                                .map(classify_console_line)
                                .collect();
                            if !ready.is_empty() && !cancelled.load(Ordering::SeqCst) {
                                let _ = sender.send(GuiEvent::SerialBatch {
                                    vm: vm_name.clone(),
                                    lines: ready,
                                    reset: false,
                                });
                            }
                        }
                    }
                }

                if let Some(tail) = line_buf.finish()
                    && !cancelled.load(Ordering::SeqCst)
                {
                    let _ = sender.send(GuiEvent::SerialBatch {
                        vm: vm_name.clone(),
                        lines: vec![classify_console_line(tail)],
                        reset: false,
                    });
                }

                if let Ok(mut guard) = socket_slot.lock()
                    && guard.as_ref().is_some_and(|(g, _)| *g == stream_gen)
                {
                    *guard = None;
                }
                let _ = sender.send(GuiEvent::SerialStateChanged {
                    vm: vm_name,
                    generation: stream_gen,
                    connected: false,
                });
            });
    }
}

impl Drop for SerialStreamHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn split_console_lines(raw: &str) -> Vec<ConsoleLine> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.lines()
        .map(|l| classify_console_line(l.trim_end_matches('\r').to_owned()))
        .collect()
}

/// Strip terminal commands from the read-only log while retaining diagnostics.
fn clean_serial_line(line: &str) -> String {
    let mut chars = line.chars();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    chars.find(|ch| ('@'..='~').contains(ch));
                }
                Some(']') => {
                    let mut esc = false;
                    for ch in chars.by_ref() {
                        if ch == '\x07' || (esc && ch == '\\') {
                            break;
                        }
                        esc = ch == '\x1b';
                    }
                }
                _ => {}
            },
            '\x08' => {
                text.pop();
            }
            '\t' => text.push(' '),
            c if !c.is_control() => text.push(c),
            _ => {}
        }
    }
    text
}

fn classify_console_line(line: String) -> ConsoleLine {
    let line = clean_serial_line(&line);
    let lower = line.to_ascii_lowercase();
    if lower.contains("panic") || lower.contains("error") || lower.contains("failed") {
        ConsoleLine::error(line)
    } else if lower.contains("warn") {
        ConsoleLine::warning(line)
    } else {
        ConsoleLine::normal(line)
    }
}

/// Spawn a one-shot background thread to run a blocking VM/system action and
/// report the result back to the UI event loop.
fn spawn_action<F>(name: &str, sender: EventSender<GuiEvent>, task: F)
where
    F: FnOnce() -> GuiEvent + Send + 'static,
{
    let _ = thread::Builder::new()
        .name(format!("crucible-{name}"))
        .spawn(move || {
            let ev = task();
            let _ = sender.send(ev);
        });
}

/// Launch a VM (or throwaway `.iso` path) via `crucible run <target> --detach`.
pub fn spawn_launch_vm(
    target: String,
    label: String,
    ephemeral: bool,
    safe_2d: bool,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("launch", sender, move || {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                return GuiEvent::LaunchCompleted {
                    vm: label.clone(),
                    title: format!("Failed to start {label}"),
                    detail: Some(err.to_string()),
                    is_error: true,
                    refresh_vms: false,
                };
            }
        };

        let mut cmd = Command::new(&exe);
        cmd.arg("run")
            .arg(&target)
            .arg("--detach")
            .arg("--embedded")
            .arg("--json");
        if ephemeral {
            cmd.arg("--ephemeral");
        }
        if safe_2d {
            cmd.arg("--safe-2d");
        }
        match cmd.output() {
            Ok(out) if out.status.success() => GuiEvent::LaunchCompleted {
                vm: label.clone(),
                title: if safe_2d {
                    format!("Started {label} (Safe 2D)")
                } else {
                    format!("Started {label}")
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
            },
            Ok(out) => {
                let detail = extract_cli_error(&out.stdout, &out.stderr);
                GuiEvent::LaunchCompleted {
                    vm: label.clone(),
                    title: format!("Failed to start {label}"),
                    detail: Some(detail),
                    is_error: true,
                    refresh_vms: true,
                }
            }
            Err(err) => GuiEvent::LaunchCompleted {
                vm: label.clone(),
                title: format!("Failed to start {label}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
            },
        }
    });
}

/// Shared checked CUA socket RPC helper for GUI background workers.
fn call_cua(
    layout: &StorageLayout,
    vm: &str,
    req: &crucible_vmm::CuaRequest,
) -> crucible_core::Result<crucible_vmm::CuaResponse> {
    let rt = layout.runtime_paths(vm)?;
    let resp = crucible_vmm::cua_server::send_cua_request(&rt.cua_socket(), req).map_err(|e| {
        Error::Protocol {
            protocol: "cua",
            message: e.to_string(),
        }
    })?;
    if !resp.ok {
        return Err(Error::Protocol {
            protocol: "cua",
            message: resp
                .error
                .unwrap_or_else(|| "CUA request returned error".into()),
        });
    }
    Ok(resp)
}

/// Pause or resume a running VM via `cua.sock`.
pub fn spawn_pause_resume(
    vm: String,
    pause: bool,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("pause", sender, move || {
        let res = (|| -> crucible_core::Result<()> {
            let rt = layout.runtime_paths(&vm)?;
            if rt.cua_socket().exists() {
                let req = if pause {
                    crucible_vmm::CuaRequest::Pause
                } else {
                    crucible_vmm::CuaRequest::Resume
                };
                let _ = call_cua(&layout, &vm, &req)?;
                Ok(())
            } else if rt.vmm_socket().exists() {
                let cmd = if pause { "pause" } else { "resume" };
                crucible_core::vmm_control_command(
                    &rt.vmm_socket(),
                    cmd,
                    std::time::Duration::from_secs(2),
                )
                .map(|_| ())
                .map_err(|e| Error::Protocol {
                    protocol: "vmm",
                    message: e.to_string(),
                })
            } else {
                Err(Error::Protocol {
                    protocol: "vmm",
                    message: "VM control socket is not available".into(),
                })
            }
        })();
        match res {
            Ok(()) => GuiEvent::ActionCompleted {
                title: if pause {
                    format!("Paused {vm}")
                } else {
                    format!("Resumed {vm}")
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Pause/resume failed on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
                select_vm: None,
            },
        }
    });
}

/// Save a sub-50ms CoW checkpoint via `cua.sock`.
pub fn spawn_save_checkpoint(
    vm: String,
    name: String,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("checkpoint", sender, move || {
        let res = call_cua(&layout, &vm, &crucible_vmm::CuaRequest::Checkpoint { name }).and_then(
            |resp| {
                resp.checkpoint.ok_or_else(|| Error::Protocol {
                    protocol: "cua",
                    message: "missing checkpoint metadata".into(),
                })
            },
        );
        match res {
            Ok(cp) => GuiEvent::ActionCompleted {
                title: format!("Saved checkpoint '{}'", cp.name),
                detail: Some(format!(
                    "{} pages, {} disks in {:.2} ms",
                    cp.saved_pages,
                    cp.disk_snapshots,
                    cp.elapsed_us as f64 / 1000.0
                )),
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Checkpoint failed on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Rewind a running VM to a named CoW checkpoint (<50 ms) via `cua.sock`.
pub fn spawn_rewind_checkpoint(
    vm: String,
    name: String,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("rewind", sender, move || {
        let res =
            call_cua(&layout, &vm, &crucible_vmm::CuaRequest::Rewind { name }).and_then(|resp| {
                resp.rewind.ok_or_else(|| Error::Protocol {
                    protocol: "cua",
                    message: "missing rewind report".into(),
                })
            });
        match res {
            Ok(rw) => GuiEvent::ActionCompleted {
                title: format!("Rewound {vm} to '{}'", rw.name),
                detail: Some(format!(
                    "{} pages, {} disks in {:.2} ms",
                    rw.restored_pages,
                    rw.restored_disks,
                    rw.elapsed_us as f64 / 1000.0
                )),
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Rewind failed on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Delete a named CoW checkpoint via `cua.sock`.
pub fn spawn_delete_checkpoint(
    vm: String,
    name: String,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("del-checkpoint", sender, move || {
        match call_cua(
            &layout,
            &vm,
            &crucible_vmm::CuaRequest::DeleteCheckpoint { name: name.clone() },
        ) {
            Ok(_) => GuiEvent::ActionCompleted {
                title: format!("Deleted checkpoint '{name}'"),
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to delete checkpoint '{name}'"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Update human/agent input arbitration policy via `cua.sock`.
pub fn spawn_set_input_policy(
    vm: String,
    policy: crucible_vmm::virtio::input::InputArbitrationPolicy,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("input-policy", sender, move || {
        match call_cua(
            &layout,
            &vm,
            &crucible_vmm::CuaRequest::SetInputPolicy { policy },
        ) {
            Ok(_) => GuiEvent::ActionCompleted {
                title: format!("Updated input policy on {vm}"),
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to set input policy on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Capture a PNG screenshot of a running VM via `cua.sock`.
pub fn spawn_take_screenshot(vm: String, layout: StorageLayout, sender: EventSender<GuiEvent>) {
    spawn_action("screenshot", sender, move || {
        let res = (|| -> crucible_core::Result<(PathBuf, u32, u32)> {
            let rt = layout.runtime_paths(&vm)?;
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let dest = rt.dir().join(format!("screenshot-{ts}.png"));
            if rt.cua_socket().exists() {
                let resp = call_cua(
                    &layout,
                    &vm,
                    &crucible_vmm::CuaRequest::Capture { path: dest.clone() },
                )?;
                let f = resp.frame.unwrap_or(crucible_vmm::FrameMeta {
                    generation: 0,
                    width: 0,
                    height: 0,
                    dirty_rects: Vec::new(),
                });
                Ok((dest, f.width, f.height))
            } else {
                Err(Error::Protocol {
                    protocol: "cua",
                    message: "VM cua.sock is not available for screenshot capture".into(),
                })
            }
        })();
        match res {
            Ok((path, w, h)) => GuiEvent::ActionCompleted {
                title: format!("Saved screenshot ({w}×{h})"),
                detail: Some(path.display().to_string()),
                is_error: false,
                refresh_vms: false,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Screenshot failed on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Release any agent-held keys/buttons on a running VM via `cua.sock`.
pub fn spawn_release_agent_input(vm: String, layout: StorageLayout, sender: EventSender<GuiEvent>) {
    spawn_action("release-input", sender, move || {
        match call_cua(
            &layout,
            &vm,
            &crucible_vmm::CuaRequest::ReleaseInput {
                source: crucible_vmm::ReleaseInputSource::Agent,
            },
        ) {
            Ok(_) => GuiEvent::ActionCompleted {
                title: format!("Released agent input on {vm}"),
                detail: None,
                is_error: false,
                refresh_vms: false,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to release input on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Send graceful ACPI shutdown (`system_powerdown`) or force stop (`stop_running_vm`).
pub fn spawn_stop_vm(
    vm: String,
    force: bool,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("stop", sender, move || {
        let res = (|| -> crucible_core::Result<()> {
            let rt = layout.runtime_paths(&vm)?;
            if force {
                stop_running_vm(&rt, true)
            } else if rt.vmm_socket().exists() {
                crucible_core::vmm_control_command(
                    &rt.vmm_socket(),
                    "powerdown",
                    std::time::Duration::from_secs(2),
                )
                .map(|_| ())
                .map_err(|e| Error::Protocol {
                    protocol: "vmm",
                    message: e.to_string(),
                })
            } else {
                Err(Error::Protocol {
                    protocol: "vmm",
                    message: "VM control socket is not available".into(),
                })
            }
        })();
        match res {
            Ok(()) => GuiEvent::ActionCompleted {
                title: if force {
                    format!("Stopped {vm}")
                } else {
                    format!("Shutdown signal sent to {vm}")
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to stop {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
                select_vm: None,
            },
        }
    });
}

/// Force reset a running VM via `cua.sock`, or stop & relaunch cleanly
/// when `recreate_ephemeral` or `safe_2d` is requested.
pub fn spawn_reset_vm(
    vm: String,
    recreate_ephemeral: bool,
    safe_2d: bool,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("reset", sender, move || {
        let res = (|| -> crucible_core::Result<()> {
            let rt = layout.runtime_paths(&vm)?;
            if recreate_ephemeral || safe_2d {
                if is_vm_running(&rt) {
                    stop_running_vm(&rt, true)?;
                }
                let exe =
                    std::env::current_exe().map_err(|e| Error::io(PathBuf::from("crucible"), e))?;
                let mut cmd = Command::new(&exe);
                cmd.arg("run")
                    .arg(&vm)
                    .arg("--detach")
                    .arg("--embedded")
                    .arg("--json");
                if recreate_ephemeral {
                    cmd.arg("--ephemeral");
                }
                if safe_2d {
                    cmd.arg("--safe-2d");
                }
                let out = cmd.output().map_err(|e| Error::CommandFailed {
                    program: exe.display().to_string(),
                    message: e.to_string(),
                })?;
                if !out.status.success() {
                    return Err(Error::CommandFailed {
                        program: "crucible".into(),
                        message: extract_cli_error(&out.stdout, &out.stderr),
                    });
                }
                Ok(())
            } else if rt.vmm_socket().exists() {
                crucible_core::vmm_control_command(
                    &rt.vmm_socket(),
                    "reset",
                    std::time::Duration::from_secs(2),
                )
                .map(|_| ())
                .map_err(|e| Error::Protocol {
                    protocol: "vmm",
                    message: e.to_string(),
                })
            } else {
                Err(Error::Protocol {
                    protocol: "vmm",
                    message: "VM control socket is not available".into(),
                })
            }
        })();

        match res {
            Ok(()) => GuiEvent::ActionCompleted {
                title: if safe_2d {
                    format!("Rebooted {vm} in Safe 2D mode")
                } else if recreate_ephemeral {
                    format!("Restarted {vm} with fresh ephemeral overlay")
                } else {
                    format!("Reset {vm}")
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to reset {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
                select_vm: None,
            },
        }
    });
}

/// Change the ISO attached at the next machine start.
pub fn spawn_set_iso(
    vm: String,
    iso: Option<PathBuf>,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("iso", sender, move || {
        let is_eject = iso.is_none();
        match set_vm_iso(&layout, &vm, iso) {
            Ok(_) => GuiEvent::ActionCompleted {
                title: if is_eject {
                    format!("Removed ISO for the next boot of {vm}")
                } else {
                    format!("Selected ISO for the next boot of {vm}")
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("ISO operation failed on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
                select_vm: None,
            },
        }
    });
}

/// Mount a `virtiofs` shared folder inside the guest via `crucible-guestd`.
pub fn spawn_mount_shared_folder(
    vm: String,
    tag: String,
    readonly: bool,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("mount-share", sender, move || {
        match mount_shared_folder(&layout, &vm, &tag, readonly) {
            Ok(()) => GuiEvent::ActionCompleted {
                title: format!("Mounted '{tag}' at /mnt/{tag}"),
                detail: None,
                is_error: false,
                refresh_vms: false,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to mount '{tag}'"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Parameters for creating a VM from the GUI creation dialog.
#[derive(Debug, Clone)]
pub struct CreateVmParams {
    pub name: String,
    pub mode: CreationMode,
    pub media_path: PathBuf,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub secure_boot: FeatureMode,
    pub tpm: FeatureMode,
    pub ephemeral_overlay: bool,
    pub boot_now: bool,
}

/// Create a persistent VM via [`crucible_core::create_vm`].
fn create_persistent_vm(
    params: &CreateVmParams,
    layout: &StorageLayout,
) -> crucible_core::Result<()> {
    let mut cfg = VmConfig::new(params.name.clone(), params.mode);
    cfg.vcpus = params.vcpus;
    cfg.memory_mib = params.memory_mib;
    cfg.secure_boot = params.secure_boot;
    cfg.tpm = params.tpm;
    match params.mode {
        CreationMode::InstallFromIso => cfg.iso = Some(params.media_path.clone()),
        CreationMode::BootDiskImage => cfg.disk = Some(params.media_path.clone()),
        CreationMode::LiveIso => {
            return Err(Error::Validation(
                "LiveIso VMs do not create persistent storage".into(),
            ));
        }
    }
    let _ = create_vm(layout, cfg, params.disk_gib)?;
    Ok(())
}

/// Create a VM (Install from ISO, Live/Throwaway ISO, or Boot Disk Image) and
/// optionally boot it immediately.
pub fn spawn_create_vm(
    params: CreateVmParams,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("create-vm", sender, move || {
        // Live / Throwaway ISO: no disk or persistent vm.toml created; vanishes cleanly on close.
        if params.mode == CreationMode::LiveIso {
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(err) => {
                    return GuiEvent::ActionCompleted {
                        title: "Failed to boot Live ISO".into(),
                        detail: Some(err.to_string()),
                        is_error: true,
                        refresh_vms: false,
                        select_vm: None,
                    };
                }
            };
            let out = Command::new(&exe)
                .arg("run")
                .arg(&params.media_path)
                .arg("--detach")
                .arg("--embedded")
                .arg("--json")
                .output();
            return match out {
                Ok(res) if res.status.success() => GuiEvent::ActionCompleted {
                    title: format!("Booted Live ISO ({})", params.name),
                    detail: Some("This session ends when the guest shuts down.".into()),
                    is_error: false,
                    refresh_vms: true,
                    select_vm: serde_json::from_slice::<crucible_core::RuntimeState>(&res.stdout)
                        .ok()
                        .map(|state| state.vm_name),
                },
                Ok(res) => GuiEvent::ActionCompleted {
                    title: "Failed to boot Live ISO".into(),
                    detail: Some(extract_cli_error(&res.stdout, &res.stderr)),
                    is_error: true,
                    refresh_vms: true,
                    select_vm: None,
                },
                Err(err) => GuiEvent::ActionCompleted {
                    title: "Failed to boot Live ISO".into(),
                    detail: Some(err.to_string()),
                    is_error: true,
                    refresh_vms: false,
                    select_vm: None,
                },
            };
        }

        let mut created = false;
        let res = (|| -> crucible_core::Result<()> {
            create_persistent_vm(&params, &layout)?;
            created = true;

            if params.boot_now {
                let exe =
                    std::env::current_exe().map_err(|e| Error::io(PathBuf::from("crucible"), e))?;
                let mut cmd = Command::new(&exe);
                cmd.arg("run")
                    .arg(&params.name)
                    .arg("--detach")
                    .arg("--embedded")
                    .arg("--json");
                if params.mode == CreationMode::BootDiskImage && params.ephemeral_overlay {
                    cmd.arg("--ephemeral");
                }
                let out = cmd.output().map_err(|e| Error::CommandFailed {
                    program: exe.display().to_string(),
                    message: e.to_string(),
                })?;
                if !out.status.success() {
                    return Err(Error::CommandFailed {
                        program: "crucible".into(),
                        message: extract_cli_error(&out.stdout, &out.stderr),
                    });
                }
            }
            Ok(())
        })();

        match res {
            Ok(()) => GuiEvent::ActionCompleted {
                title: if params.boot_now {
                    format!("Created & started {}", params.name)
                } else {
                    format!("Created {}", params.name)
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: params.boot_now.then_some(params.name),
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: if created {
                    format!("{} saved but could not start", params.name)
                } else {
                    format!("Failed to create {}", params.name)
                },
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
                select_vm: None,
            },
        }
    });
}

/// Delete a VM's persistent data and runtime state (force-stopping if running).
pub fn spawn_delete_vm(vm: String, layout: StorageLayout, sender: EventSender<GuiEvent>) {
    spawn_action("delete-vm", sender, move || {
        match delete_vm(&layout, &vm, true) {
            Ok(()) => GuiEvent::ActionCompleted {
                title: format!("Removed {vm}"),
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to remove {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
                select_vm: None,
            },
        }
    });
}

fn extract_cli_error(stdout: &[u8], stderr: &[u8]) -> String {
    let out_str = String::from_utf8_lossy(stdout);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(out_str.trim())
        && let Some(msg) = val.get("error").and_then(|v| v.as_str())
    {
        return msg.to_owned();
    }
    let err_str = String::from_utf8_lossy(stderr).trim().to_owned();
    if !err_str.is_empty() {
        return err_str;
    }
    if !out_str.trim().is_empty() {
        return out_str.trim().to_owned();
    }
    "unknown error".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, DataChange, ModifyKind};

    #[test]
    fn serial_log_strips_terminal_commands_but_preserves_errors() {
        assert_eq!(
            clean_serial_line("\x1b[0m\x1b[2J\x1b[01;01Herror: syntax error.\r"),
            "error: syntax error."
        );
    }

    #[test]
    fn serial_tail_keeps_partial_lines_and_handles_truncation() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("serial.log");
        let mut tail = SerialTail::default();
        fs::write(&log, "boot\npart").unwrap();
        let (reset, lines) = tail.read(&log).unwrap();
        assert!(reset);
        assert_eq!(lines.len(), 1);
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"ial\n")
            .unwrap();
        let (reset, lines) = tail.read(&log).unwrap();
        assert!(!reset);
        assert_eq!(lines[0].text, "partial");
        assert!(tail.read(&log).unwrap().1.is_empty());
        fs::write(&log, "new\n").unwrap();
        assert!(tail.read(&log).unwrap().0);
    }

    #[test]
    fn detects_renderer_failure_in_worker_log() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("vmm.log");
        fs::write(&log, "normal boot").unwrap();
        assert!(!renderer_failed(&log));
        fs::write(
            &log,
            "vrend_check_no_error: context error reported 3 kwin_wayland",
        )
        .unwrap();
        assert!(renderer_failed(&log));
    }

    #[test]
    fn watcher_ignores_access_events_and_serial_log_writes() {
        let vms = Path::new("/tmp/crucible/data/vms");
        let state = Path::new("/tmp/crucible/state");

        let open_ev = Event {
            kind: EventKind::Access(AccessKind::Open(notify::event::AccessMode::Read)),
            paths: vec![vms.join("mercury/vm.toml")],
            attrs: Default::default(),
        };
        assert!(!should_trigger_vm_reload(&open_ev, vms, state));

        let serial_ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![state.join("mercury/serial.log")],
            attrs: Default::default(),
        };
        assert!(!should_trigger_vm_reload(&serial_ev, vms, state));

        let vm_toml_ev = Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![vms.join("mercury/vm.toml")],
            attrs: Default::default(),
        };
        assert!(should_trigger_vm_reload(&vm_toml_ev, vms, state));

        let sock_ev = Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![state.join("mercury/serial.sock")],
            attrs: Default::default(),
        };
        assert!(should_trigger_vm_reload(&sock_ev, vms, state));
    }
}
