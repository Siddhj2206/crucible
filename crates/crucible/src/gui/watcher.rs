//! Event-driven filesystem watchers, live serial streaming, and background VM
//! action workers (0% idle CPU, zero `std::thread::sleep` polling).

use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use crucible_core::{
    CreationMode, Error, HostCapabilities, QmpClient, StorageLayout, VmConfig, VmLifecycleLock,
    VmStatus, attach_iso, create_sparse_qcow2, eject_iso, exec_in_guest, is_vm_running,
    query_vm_status, read_serial_log, stop_running_vm, verify_ephemeral_overlay,
};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use triton_engine::{EventSender, PortalError};
use triton_kit::{ConsoleLine, Theme};

use super::theme::{load_theme_from_path, triton_palette_path};

/// Snapshot of one configured VM combining persistent `vm.toml` and live state.
#[derive(Debug, Clone)]
pub struct VmSnapshot {
    pub config: VmConfig,
    pub status: VmStatus,
    /// `true` when a `BootDiskImage` VM's ephemeral overlay is older than its
    /// rebuilt backing image.
    pub stale_overlay: bool,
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
    SerialStateChanged { vm: String, connected: bool },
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
                matches!(
                    verify_ephemeral_overlay(
                        backing,
                        &vm_paths.overlay_file(),
                        &vm_paths.overlay_meta_file(),
                    ),
                    Err(Error::StaleOverlay { .. })
                )
            })
        } else {
            false
        };
        out.push(VmSnapshot {
            config,
            status,
            stale_overlay,
        });
    }
    out
}

/// Keeps Linux `inotify` watches alive for Crucible's XDG data/state dirs and
/// Triton's `palette.json` directory. Dropping this handle stops the watcher.
pub struct LiveWatcher {
    _watcher: RecommendedWatcher,
}

impl LiveWatcher {
    /// Start watching `layout` (VMs + runtime state) and Triton's `palette.json`.
    pub fn start(layout: StorageLayout, sender: EventSender<GuiEvent>) -> Option<Self> {
        let vms_dir = layout.vms_dir();
        let state_dir = layout.state_dir.clone();
        let _ = fs::create_dir_all(&vms_dir);
        let _ = fs::create_dir_all(&state_dir);

        let palette_path = triton_palette_path();
        let palette_dir = palette_path
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf));

        let cb_layout = layout.clone();
        let cb_vms_dir = vms_dir.clone();
        let cb_state_dir = state_dir.clone();
        let cb_palette_path = palette_path.clone();
        let cb_palette_dir = palette_dir.clone();
        let cb_sender = sender.clone();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let mut reload_vms = false;
            let mut reload_theme = false;

            for path in &event.paths {
                if path.starts_with(&cb_vms_dir) || path.starts_with(&cb_state_dir) {
                    reload_vms = true;
                }
                if cb_palette_path
                    .as_ref()
                    .is_some_and(|p| path == p || cb_palette_dir.as_deref() == Some(path.as_path()))
                {
                    reload_theme = true;
                }
            }

            if reload_vms {
                let vms = scan_vms(&cb_layout);
                let _ = cb_sender.send(GuiEvent::VmsReloaded(vms));
            }
            if reload_theme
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
        if let Some(dir) = palette_dir
            && dir.is_dir()
            && let Err(err) = watcher.watch(&dir, RecursiveMode::NonRecursive)
        {
            tracing::warn!(%err, path = %dir.display(), "failed to watch Triton palette dir");
        }

        Some(Self { _watcher: watcher })
    }
}

/// Manages a single live `serial.sock` streaming thread for the selected VM.
#[derive(Default)]
pub struct SerialStreamHandle {
    active_vm: Option<String>,
    socket: Arc<Mutex<Option<UnixStream>>>,
}

impl SerialStreamHandle {
    /// Stop any active serial stream immediately by shutting down its socket.
    pub fn stop(&mut self) {
        self.active_vm = None;
        if let Ok(mut guard) = self.socket.lock()
            && let Some(stream) = guard.take()
        {
            let _ = stream.shutdown(Shutdown::Both);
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
        self.active_vm = Some(vm_name.clone());
        let socket_slot = Arc::clone(&self.socket);

        let _ = thread::Builder::new()
            .name(format!("crucible-serial-{vm}"))
            .spawn(move || {
                // 1. Load existing serial.log tail immediately.
                let initial = read_serial_log(&rt_paths, Some(400)).unwrap_or_default();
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
                        connected: false,
                    });
                    return;
                };

                if let Ok(clone) = stream.try_clone()
                    && let Ok(mut guard) = socket_slot.lock()
                {
                    *guard = Some(clone);
                }
                let _ = sender.send(GuiEvent::SerialStateChanged {
                    vm: vm_name.clone(),
                    connected: true,
                });

                let mut buf = [0u8; 4096];
                let mut pending = String::new();
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            pending.push_str(&chunk);
                            let mut ready = Vec::new();
                            while let Some(pos) = pending.find('\n') {
                                let line = pending[..pos].trim_end_matches('\r').to_owned();
                                pending.drain(..=pos);
                                ready.push(classify_console_line(line));
                            }
                            if !ready.is_empty() {
                                let _ = sender.send(GuiEvent::SerialBatch {
                                    vm: vm_name.clone(),
                                    lines: ready,
                                    reset: false,
                                });
                            }
                        }
                    }
                }

                if !pending.is_empty() {
                    let _ = sender.send(GuiEvent::SerialBatch {
                        vm: vm_name.clone(),
                        lines: vec![classify_console_line(pending)],
                        reset: false,
                    });
                }
                let _ = sender.send(GuiEvent::SerialStateChanged {
                    vm: vm_name,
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

/// Force reset a running VM via QMP `system_reset`, or for ephemeral disk-image
/// VMs, stop and relaunch cleanly so the ephemeral overlay is discarded & recreated.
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

/// Insert or eject an ISO image (updating `vm.toml` and hot-swapping via QMP if running).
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
            cfg.save(&vm_paths.config_file())?;

            if is_vm_running(&rt_paths)
                && let Ok(mut qmp) = QmpClient::connect(&rt_paths.qmp_socket())
            {
                if let Some(ref path) = iso {
                    qmp.insert_media("cd0", path)?;
                } else {
                    qmp.eject_media("cd0")?;
                }
            }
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
            let vm_paths = layout.vm_paths(&params.name)?;
            if vm_paths.config_file().exists() {
                return Err(Error::VmAlreadyExists(params.name.clone()));
            }
            let mut cfg = VmConfig::new(params.name.clone(), params.mode);
            cfg.vcpus = params.vcpus;
            cfg.memory_mib = params.memory_mib;

            match params.mode {
                CreationMode::InstallFromIso => {
                    cfg.iso = Some(params.media_path.clone());
                    let disk_path = vm_paths.disk_file();
                    cfg.disk = Some(disk_path.clone());
                    cfg.validate_for_creation()?;
                    let caps = HostCapabilities::probe();
                    let qemu_img = caps
                        .qemu_img
                        .as_ref()
                        .ok_or_else(|| Error::MissingCapability("qemu-img not found".into()))?;
                    layout.ensure_vm_dir(&params.name)?;
                    create_sparse_qcow2(&qemu_img.path, &disk_path, params.disk_gib)?;
                }
                CreationMode::BootDiskImage => {
                    cfg.disk = Some(params.media_path.clone());
                    cfg.validate_for_creation()?;
                    layout.ensure_vm_dir(&params.name)?;
                }
                CreationMode::LiveIso => unreachable!(),
            }

            cfg.save(&vm_paths.config_file())?;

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
