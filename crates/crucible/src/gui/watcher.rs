//! Event-driven filesystem watchers, coalesced background VM scanning, live
//! serial streaming, and background VM action workers (0% idle CPU, zero
//! `std::thread::sleep` polling).

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crucible_core::{
    CreationMode, Error, HostCapabilities, QmpClient, StorageLayout, VmConfig, VmLifecycleLock,
    VmStatus, attach_iso, create_sparse_qcow2, eject_iso, exec_in_guest, is_vm_running,
    query_vm_status, read_serial_log, stop_running_vm, verify_ephemeral_overlay,
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use triton_engine::{EventSender, PortalError};
use triton_kit::{ConsoleLine, Theme};

use super::theme::{load_theme_from_path, triton_palette_path};

/// Maximum bytes buffered for a single newline-free serial line before flushing.
const MAX_PENDING_LINE_BYTES: usize = 4096;

/// Snapshot of one configured VM combining persistent `vm.toml` and live state.
#[derive(Debug, Clone)]
pub struct VmSnapshot {
    pub config: VmConfig,
    pub status: VmStatus,
    /// `true` when a `BootDiskImage` VM's active or persistent overlay is older
    /// than its rebuilt backing image.
    pub stale_overlay: bool,
    /// Shared folder tags that have an active `virtiofsd` socket for this running VM.
    pub active_shares: HashSet<String>,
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
    /// VM inventory or runtime state changed on disk.
    VmsReloaded(Vec<VmSnapshot>),
    /// Triton updated `$XDG_STATE_HOME/triton/palette.json`.
    ThemeChanged(Box<Theme>),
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
    /// A background VM action or clipboard copy finished.
    ActionCompleted {
        title: String,
        detail: Option<String>,
        is_error: bool,
        refresh_vms: bool,
        select_vm: Option<String>,
    },
}

/// Read all configured VMs from `layout` and query their live status.
/// Always run this off the GUI thread (e.g. via [`ScanWorker`]) because
/// `query_vm_status` talks to running VMs over QMP/QGA sockets.
pub fn scan_vms(layout: &StorageLayout) -> Vec<VmSnapshot> {
    let names = match layout.list_vm_names() {
        Ok(names) => names,
        Err(err) => {
            tracing::warn!(%err, "failed to list VMs");
            return Vec::new();
        }
    };

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let Ok(vm_paths) = layout.vm_paths(&name) else {
            continue;
        };
        let Ok(config) = VmConfig::load(&vm_paths.config_file()) else {
            continue;
        };
        let Ok(rt_paths) = layout.runtime_paths(&name) else {
            continue;
        };
        let status = query_vm_status(&name, &rt_paths).unwrap_or(VmStatus {
            name: name.clone(),
            state: "stopped".into(),
            pid: None,
            display_size: None,
            guest_agent: false,
            serial_ready: false,
            ephemeral: false,
            headless: false,
            graphics_backend: None,
        });

        let stale_overlay = if config.mode == CreationMode::BootDiskImage {
            config.disk.as_deref().is_some_and(|backing| {
                let persistent_stale = matches!(
                    verify_ephemeral_overlay(
                        backing,
                        &vm_paths.overlay_file(),
                        &vm_paths.overlay_meta_file(),
                    ),
                    Err(Error::StaleOverlay { .. })
                );
                let runtime_stale = matches!(
                    verify_ephemeral_overlay(
                        backing,
                        &rt_paths.ephemeral_overlay_file(),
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

        out.push(VmSnapshot {
            config,
            status,
            stale_overlay,
            active_shares,
        });
    }
    out
}

/// Coalescing single-thread background scanner for [`scan_vms`] so the Wayland
/// GUI thread never blocks on QMP/QGA I/O and rapid `inotify` bursts collapse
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
                pending: false,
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
        !(name == "serial.log" || name.ends_with(".lock") || name.starts_with(".tmp"))
    })
}

/// Keeps Linux `inotify` watches alive for Crucible's XDG data/state dirs and
/// Triton's `palette.json` (including late creation of `$XDG_STATE_HOME/triton/`).
pub struct LiveWatcher {
    _watcher: RecommendedWatcher,
}

impl LiveWatcher {
    /// Start watching `layout` (VMs + runtime state) and Triton's `palette.json`.
    pub fn start(
        layout: StorageLayout,
        scanner: ScanWorker,
        sender: EventSender<GuiEvent>,
    ) -> Option<Self> {
        let vms_dir = layout.vms_dir();
        let state_dir = layout.state_dir.clone();
        let _ = fs::create_dir_all(&vms_dir);
        let _ = fs::create_dir_all(&state_dir);

        let palette_path = triton_palette_path();
        let palette_dir = palette_path
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let palette_parent = palette_dir
            .as_ref()
            .and_then(|d| d.parent().map(Path::to_path_buf));

        let cb_vms_dir = vms_dir.clone();
        let cb_state_dir = state_dir.clone();
        let cb_palette_path = palette_path.clone();
        let cb_palette_dir = palette_dir.clone();
        let cb_sender = sender.clone();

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

            let palette_touched = event.paths.iter().any(|path| {
                cb_palette_path.as_ref().is_some_and(|p| path == p)
                    || cb_palette_dir
                        .as_ref()
                        .is_some_and(|d| path == d || path.starts_with(d))
            });
            if palette_touched
                && let Some(ref p) = cb_palette_path
                && let Some(theme) = load_theme_from_path(p)
            {
                let _ = cb_sender.send(GuiEvent::ThemeChanged(Box::new(theme)));
            }
        })
        .ok()?;

        if let Err(err) = watcher.watch(&vms_dir, RecursiveMode::Recursive) {
            tracing::warn!(%err, path = %vms_dir.display(), "failed to watch VMs dir");
        }
        if let Err(err) = watcher.watch(&state_dir, RecursiveMode::Recursive) {
            tracing::warn!(%err, path = %state_dir.display(), "failed to watch state dir");
        }
        if let Some(dir) = palette_dir {
            if dir.is_dir() {
                if let Err(err) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
                    tracing::warn!(%err, path = %dir.display(), "failed to watch Triton palette dir");
                }
            } else if let Some(parent) = palette_parent
                && parent.is_dir()
            {
                // Watch parent recursively so late Triton startup creating
                // `$XDG_STATE_HOME/triton/palette.json` is detected immediately.
                let _ = watcher.watch(&parent, RecursiveMode::Recursive);
            }
        }

        Some(Self { _watcher: watcher })
    }
}

/// Manages a single live `serial.sock` streaming thread for the selected VM
/// with generation-stamped cancellation and automatic reconnect support.
#[derive(Default)]
pub struct SerialStreamHandle {
    active_vm: Option<String>,
    generation: Arc<AtomicU64>,
    cancelled: Option<Arc<AtomicBool>>,
    socket: Arc<Mutex<Option<(u64, UnixStream)>>>,
}

impl SerialStreamHandle {
    /// Stop any active serial stream immediately by cancelling and shutting down its socket.
    pub fn stop(&mut self) {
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
                let mut pending = String::new();
                loop {
                    if cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            let ready = flush_bounded_serial_lines(&mut pending, &chunk);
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

                if !pending.is_empty() && !cancelled.load(Ordering::SeqCst) {
                    let _ = sender.send(GuiEvent::SerialBatch {
                        vm: vm_name.clone(),
                        lines: vec![classify_console_line(pending)],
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

/// Append `chunk` to `pending`, emitting complete lines and bounding `pending`
/// to [`MAX_PENDING_LINE_BYTES`] so continuous newline-free output never grows
/// unboundedly in memory.
pub(crate) fn flush_bounded_serial_lines(pending: &mut String, chunk: &str) -> Vec<ConsoleLine> {
    pending.push_str(chunk);
    let mut ready = Vec::new();
    while let Some(pos) = pending.find('\n') {
        let line = pending[..pos].trim_end_matches('\r').to_owned();
        pending.drain(..=pos);
        ready.push(classify_console_line(line));
    }
    while pending.len() > MAX_PENDING_LINE_BYTES {
        let mut split_at = MAX_PENDING_LINE_BYTES;
        while split_at > 0 && !pending.is_char_boundary(split_at) {
            split_at -= 1;
        }
        if split_at == 0 {
            break;
        }
        let part = pending[..split_at].to_owned();
        pending.drain(..split_at);
        ready.push(classify_console_line(part));
    }
    ready
}

fn split_console_lines(raw: &str) -> Vec<ConsoleLine> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.lines()
        .map(|l| classify_console_line(l.trim_end_matches('\r').to_owned()))
        .collect()
}

fn classify_console_line(line: String) -> ConsoleLine {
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
                return GuiEvent::ActionCompleted {
                    title: format!("Failed to start {label}"),
                    detail: Some(err.to_string()),
                    is_error: true,
                    refresh_vms: false,
                    select_vm: None,
                };
            }
        };

        let mut cmd = Command::new(&exe);
        cmd.arg("run").arg(&target).arg("--detach").arg("--json");
        if ephemeral {
            cmd.arg("--ephemeral");
        }
        if safe_2d {
            cmd.arg("--safe-2d");
        }
        match cmd.output() {
            Ok(out) if out.status.success() => GuiEvent::ActionCompleted {
                title: if safe_2d {
                    format!("Started {label} (Safe 2D)")
                } else {
                    format!("Started {label}")
                },
                detail: None,
                is_error: false,
                refresh_vms: true,
                select_vm: None,
            },
            Ok(out) => {
                let detail = extract_cli_error(&out.stdout, &out.stderr);
                GuiEvent::ActionCompleted {
                    title: format!("Failed to start {label}"),
                    detail: Some(detail),
                    is_error: true,
                    refresh_vms: true,
                    select_vm: None,
                }
            }
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to start {label}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: false,
                select_vm: None,
            },
        }
    });
}

/// Pause or resume a running VM via QMP (`stop` / `cont`).
pub fn spawn_pause_resume(
    vm: String,
    pause: bool,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("pause", sender, move || {
        let res = (|| -> crucible_core::Result<()> {
            let rt = layout.runtime_paths(&vm)?;
            let mut qmp = QmpClient::connect(&rt.qmp_socket())?;
            if pause { qmp.pause() } else { qmp.resume() }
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
                title: format!("QMP error on {vm}"),
                detail: Some(err.to_string()),
                is_error: true,
                refresh_vms: true,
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
            } else {
                let mut qmp = QmpClient::connect(&rt.qmp_socket())?;
                qmp.system_powerdown()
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

/// Force reset a running VM via QMP `system_reset`, or stop & relaunch cleanly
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
                cmd.arg("run").arg(&vm).arg("--detach").arg("--json");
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
            } else {
                let mut qmp = QmpClient::connect(&rt.qmp_socket())?;
                qmp.system_reset()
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

/// Insert or eject an ISO image. When the VM is running, hot-swaps via QMP
/// first (propagating connection/command errors) before persisting `vm.toml`.
pub fn spawn_set_iso(
    vm: String,
    iso: Option<PathBuf>,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("iso", sender, move || {
        let is_eject = iso.is_none();
        let res = (|| -> crucible_core::Result<()> {
            let vm_paths = layout.vm_paths(&vm)?;
            let rt_paths = layout.runtime_paths(&vm)?;
            let mut cfg = VmConfig::load(&vm_paths.config_file())?;
            if let Some(ref path) = iso {
                attach_iso(&mut cfg, path.clone())?;
            } else {
                eject_iso(&mut cfg);
            }

            // If running, perform the live QMP media change first so a failed
            // QMP connection never silently leaves vm.toml out of sync.
            if is_vm_running(&rt_paths) {
                let mut qmp = QmpClient::connect(&rt_paths.qmp_socket())?;
                if let Some(ref path) = iso {
                    qmp.insert_media("cd0", path)?;
                } else {
                    qmp.eject_media("cd0")?;
                }
            }

            cfg.save(&vm_paths.config_file())?;
            Ok(())
        })();

        match res {
            Ok(()) => GuiEvent::ActionCompleted {
                title: if is_eject {
                    format!("Ejected ISO from {vm}")
                } else {
                    format!("Inserted ISO into {vm}")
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

/// Mount a `virtiofs` shared folder inside the guest via `qemu-guest-agent`.
pub fn spawn_mount_shared_folder(
    vm: String,
    tag: String,
    readonly: bool,
    layout: StorageLayout,
    sender: EventSender<GuiEvent>,
) {
    spawn_action("mount-share", sender, move || {
        let res = (|| -> crucible_core::Result<()> {
            let vm_paths = layout.vm_paths(&vm)?;
            let rt_paths = layout.runtime_paths(&vm)?;
            let cfg = VmConfig::load(&vm_paths.config_file())?;
            let mountpoint = format!("/mnt/{tag}");
            let opts = if readonly { "-o ro " } else { "" };
            let script = format!(
                "mkdir -p '{mountpoint}' && mount -t virtiofs {opts}'{tag}' '{mountpoint}'"
            );
            let cmd = vec!["sh".to_owned(), "-c".to_owned(), script];
            let out = exec_in_guest(&cfg, &rt_paths, &cmd, None)?;
            if out.exit_code != 0 {
                return Err(Error::CommandFailed {
                    program: "mount".into(),
                    message: if out.stderr.trim().is_empty() {
                        format!("exit code {}", out.exit_code)
                    } else {
                        out.stderr.trim().to_owned()
                    },
                });
            }
            Ok(())
        })();

        match res {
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
    pub ephemeral_overlay: bool,
    pub boot_now: bool,
}

/// Atomically create a persistent VM directory, disk (if InstallFromIso), and
/// `vm.toml`, refusing to overwrite any existing VM directory or orphaned disk.
pub(crate) fn create_persistent_vm(
    params: &CreateVmParams,
    layout: &StorageLayout,
) -> crucible_core::Result<()> {
    let vm_paths = layout.vm_paths(&params.name)?;
    fs::create_dir_all(layout.vms_dir()).map_err(|e| Error::io(layout.vms_dir(), e))?;

    // Atomically reserve the VM directory so concurrent creation or an orphaned
    // disk directory can never be overwritten.
    match fs::create_dir(vm_paths.dir()) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::VmAlreadyExists(params.name.clone()));
        }
        Err(err) => return Err(Error::io(vm_paths.dir(), err)),
    }

    let setup_res = (|| -> crucible_core::Result<()> {
        let mut cfg = VmConfig::new(params.name.clone(), params.mode);
        cfg.vcpus = params.vcpus;
        cfg.memory_mib = params.memory_mib;

        match params.mode {
            CreationMode::InstallFromIso => {
                cfg.iso = Some(params.media_path.clone());
                let disk_path = vm_paths.disk_file();
                if disk_path.exists() {
                    return Err(Error::VmAlreadyExists(params.name.clone()));
                }
                cfg.disk = Some(disk_path.clone());
                cfg.validate_for_creation()?;
                let caps = HostCapabilities::probe();
                let qemu_img = caps
                    .qemu_img
                    .as_ref()
                    .ok_or_else(|| Error::MissingCapability("qemu-img not found".into()))?;
                create_sparse_qcow2(&qemu_img.path, &disk_path, params.disk_gib)?;
            }
            CreationMode::BootDiskImage => {
                cfg.disk = Some(params.media_path.clone());
                cfg.validate_for_creation()?;
            }
            CreationMode::LiveIso => {
                return Err(Error::Validation(
                    "LiveIso VMs do not create persistent storage".into(),
                ));
            }
        }

        cfg.save(&vm_paths.config_file())?;
        Ok(())
    })();

    if setup_res.is_err() {
        // Only remove the directory we atomically created in this call.
        let _ = fs::remove_dir_all(vm_paths.dir());
    }
    setup_res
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
                .arg("--json")
                .output();
            return match out {
                Ok(res) if res.status.success() => GuiEvent::ActionCompleted {
                    title: format!("Booted Live ISO ({})", params.name),
                    detail: Some("Throwaway session — vanishes cleanly when closed.".into()),
                    is_error: false,
                    refresh_vms: true,
                    select_vm: None,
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

        let res = (|| -> crucible_core::Result<()> {
            create_persistent_vm(&params, &layout)?;

            if params.boot_now {
                let exe =
                    std::env::current_exe().map_err(|e| Error::io(PathBuf::from("crucible"), e))?;
                let mut cmd = Command::new(&exe);
                cmd.arg("run")
                    .arg(&params.name)
                    .arg("--detach")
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
                select_vm: Some(params.name),
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: format!("Failed to create {}", params.name),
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
        let res = (|| -> crucible_core::Result<()> {
            let vm_paths = layout.vm_paths(&vm)?;
            let rt_paths = layout.runtime_paths(&vm)?;
            if is_vm_running(&rt_paths) {
                stop_running_vm(&rt_paths, true)?;
            }
            let _lock = if rt_paths.dir().exists() {
                Some(VmLifecycleLock::try_acquire(&vm, &rt_paths)?)
            } else {
                None
            };
            if vm_paths.dir().exists() {
                fs::remove_dir_all(vm_paths.dir()).map_err(|e| Error::io(vm_paths.dir(), e))?;
            }
            drop(_lock);
            if rt_paths.dir().exists() {
                fs::remove_dir_all(rt_paths.dir()).map_err(|e| Error::io(rt_paths.dir(), e))?;
            }
            Ok(())
        })();

        match res {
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

/// Copy `text` to the Wayland clipboard using `wl-copy`.
pub fn spawn_copy_clipboard(label: String, text: String, sender: EventSender<GuiEvent>) {
    spawn_action("clipboard", sender, move || {
        let res = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(text.as_bytes())?;
                }
                let status = child.wait()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!(
                        "wl-copy exited with {status}"
                    )))
                }
            });

        match res {
            Ok(()) => GuiEvent::ActionCompleted {
                title: format!("Copied {label}"),
                detail: Some(text),
                is_error: false,
                refresh_vms: false,
                select_vm: None,
            },
            Err(err) => GuiEvent::ActionCompleted {
                title: "Clipboard copy failed".into(),
                detail: Some(format!("Install wl-clipboard (wl-copy): {err}")),
                is_error: true,
                refresh_vms: false,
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

    #[test]
    fn bounded_serial_buffer_flushes_newline_free_output() {
        let mut pending = String::new();
        let big = "a".repeat(MAX_PENDING_LINE_BYTES * 2 + 123);
        let lines = flush_bounded_serial_lines(&mut pending, &big);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text.len(), MAX_PENDING_LINE_BYTES);
        assert_eq!(lines[1].text.len(), MAX_PENDING_LINE_BYTES);
        assert_eq!(pending.len(), 123);
    }

    #[test]
    fn create_persistent_vm_refuses_to_overwrite_existing_dir_or_orphan_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let vm_paths = layout.ensure_vm_dir("orphan").expect("vm dir");
        fs::write(vm_paths.disk_file(), b"important-data").expect("write orphan disk");

        let params = CreateVmParams {
            name: "orphan".into(),
            mode: CreationMode::InstallFromIso,
            media_path: PathBuf::from("/tmp/fake.iso"),
            vcpus: 4,
            memory_mib: 4096,
            disk_gib: 20,
            ephemeral_overlay: false,
            boot_now: false,
        };
        let err = create_persistent_vm(&params, &layout).expect_err("must reject existing dir");
        assert!(matches!(err, Error::VmAlreadyExists(_)));
        assert_eq!(
            fs::read(vm_paths.disk_file()).expect("orphan disk intact"),
            b"important-data"
        );
    }
}
