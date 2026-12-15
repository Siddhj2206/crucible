//! Crucible desktop application state, message handling, and `DesktopApp` impl.

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crucible_core::{
    CreationMode, DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, GraphicsBackend, GraphicsMode,
    HostCapabilities, PortForward, PortProtocol, SharedFolder, StorageLayout, VmConfig,
    validate_vm_name,
};
use triton_engine::{
    AppCommand, BuiltFrame, DesktopApp, DesktopWindow, DragEvent, DragPhase, Element, EventSender,
    FileDialogRequest, FileDropEvent, FileFilter, ImageStore, InputEvent, InputGrab, NodeKey,
    PointerButton, PortalError, RawInputEvent, ViewContext, WindowSpec, spawn_file_dialog,
};
use triton_kit::{ConsoleLine, ConsoleView, TextInputAction, TextInputState, Theme};

use super::view;
use super::viewport::ViewportManager;
use super::watcher::{
    CreateVmParams, FileDialogPurpose, GuiEvent, ScanWorker, SerialStreamHandle, VmSnapshot,
    scan_vms, spawn_create_vm, spawn_delete_vm, spawn_launch_vm, spawn_mount_shared_folder,
    spawn_pause_resume, spawn_reset_vm, spawn_set_iso, spawn_stop_vm,
};

/// Auto-dismiss timeout for non-error toast notifications.
const TOAST_AUTO_DISMISS: Duration = Duration::from_secs(4);

/// Maximum lines retained in memory for the serial console drawer.
const MAX_SERIAL_BUFFER: usize = 2000;

/// Timers owned by [`CrucibleApp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuiTimer {
    /// Auto-dismiss the active toast notification.
    ToastDismiss,
}

/// Pending destructive confirmation modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingConfirm {
    /// Permanently delete a VM and its disk images.
    DeleteVm(String),
    /// Stop and discard a running ephemeral session (either fresh restart or Safe 2D reboot).
    DiscardEphemeral { vm: String, safe_2d: bool },
}
/// Active toast notification banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastNotice {
    pub title: String,
    pub body: Option<String>,
    pub is_error: bool,
}

/// State of the "New VM" modal creation dialog (3 instant flows).
#[derive(Debug, Clone)]
pub struct CreateDialogState {
    pub mode: CreationMode,
    pub name: TextInputState,
    pub name_error: Option<String>,
    pub media_path: Option<PathBuf>,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub ephemeral_overlay: bool,
    pub boot_now: bool,
}

impl CreateDialogState {
    pub fn new(mode: CreationMode, media_path: Option<PathBuf>) -> Self {
        let derived_name = media_path
            .as_deref()
            .map(derive_vm_name)
            .unwrap_or_default();
        Self {
            mode,
            name: TextInputState::new(derived_name),
            name_error: None,
            media_path,
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            disk_gib: 32,
            ephemeral_overlay: mode == CreationMode::BootDiskImage,
            boot_now: true,
        }
    }

    pub fn set_media_path(&mut self, path: PathBuf) {
        if self.name.value.trim().is_empty() {
            self.name = TextInputState::new(derive_vm_name(&path));
            self.name_error = None;
        }
        self.media_path = Some(path);
    }
}

/// UI messages emitted by interactive widgets in [`view`].
#[derive(Debug, Clone)]
pub enum Msg {
    // Navigation & selection
    SelectVm(String),

    // VM lifecycle controls (#9)
    StartVm {
        vm: String,
        safe_2d: bool,
    },
    TogglePauseVm(String),
    ShutdownVm(String),
    ResetVm {
        vm: String,
        recreate_ephemeral: bool,
        safe_2d: bool,
    },
    RequestDiscardEphemeral {
        vm: String,
        safe_2d: bool,
    },
    PickInsertIso(String),
    EjectIso(String),
    SetGraphicsMode {
        vm: String,
        mode: GraphicsMode,
    },
    ToggleEphemeralPref(String),
    RequestDeleteVm(String),
    CancelConfirm,
    ConfirmPending,

    // 3 instant VM creation flows (#10)
    OpenCreateDialog(CreationMode),
    CloseCreateDialog,
    CreateSetMode(CreationMode),
    CreateNameInput(InputEvent),
    CreatePickMedia,
    CreateSetVcpus(u32),
    CreateSetMemory(u64),
    CreateSetDiskGib(u64),
    CreateToggleEphemeral,
    CreateToggleBootNow,
    CreateSubmit,

    // Shared folders (#11)
    PickAddSharedFolder(String),
    ToggleSharedFolderRo {
        vm: String,
        tag: String,
    },
    RemoveSharedFolder {
        vm: String,
        tag: String,
    },
    CopyMountCommand {
        tag: String,
        readonly: bool,
    },
    MountSharedFolderQga {
        vm: String,
        tag: String,
        readonly: bool,
    },

    // Networking (#11)
    ToggleNetworkOnline(String),
    ToggleAutoSsh(String),
    CopySshCommand(u16),
    PortInputEvent(InputEvent),
    AddPortForward(String),
    RemovePortForward {
        vm: String,
        host_port: u16,
        protocol: PortProtocol,
    },

    // Serial console drawer (#11)
    ToggleSerialDrawer,
    ClearSerialLog,
    CopySerialLog,

    // Embedded zero-copy VM viewport (#12)
    GrabViewport {
        vm: String,
        lock_pointer: bool,
    },
    ReleaseViewportGrab,
    ToggleViewportTheater,
    ViewportDrag {
        vm: String,
        event: DragEvent,
    },

    // Toast
    DismissToast,
}

/// Root desktop application state for Crucible.
pub struct CrucibleApp {
    pub theme: Theme,
    pub layout: StorageLayout,
    pub host_caps: HostCapabilities,
    pub vms: Vec<VmSnapshot>,
    pub selected_vm: Option<String>,
    /// Per-VM preference for booting `BootDiskImage` VMs with an ephemeral overlay
    /// (defaults to `true` per #10).
    pub ephemeral_prefs: HashMap<String, bool>,

    // Overlays & modals
    pub create_dialog: Option<CreateDialogState>,
    pub pending_confirm: Option<PendingConfirm>,
    pub drop_hover: bool,
    pub toast: Option<ToastNotice>,

    // Per-VM inline port-forward input
    pub port_input: TextInputState,
    pub port_input_error: Option<String>,

    // Serial console drawer state
    pub serial_open: bool,
    pub serial_lines: Vec<ConsoleLine>,
    pub serial_connected: bool,

    // Embedded zero-copy VM viewports & live sidebar thumbnails (#12)
    pub viewports: ViewportManager,
    pub viewport_theater: bool,

    // Background event channel, scanner & serial stream handle
    events: Option<EventSender<GuiEvent>>,
    scanner: Option<ScanWorker>,
    serial_stream: SerialStreamHandle,
}

impl CrucibleApp {
    /// Create a live [`CrucibleApp`] backed by the user's XDG storage layout,
    /// live Triton theme (`palette.json`), background scanner, and `calloop`
    /// event sender.
    pub fn new(
        layout: StorageLayout,
        events: Option<EventSender<GuiEvent>>,
        scanner: Option<ScanWorker>,
    ) -> Self {
        let theme = Theme::load_system();
        let host_caps = HostCapabilities::probe();
        let vms = scan_vms(&layout);
        let selected_vm = vms.first().map(|v| v.config.name.clone());

        let mut viewports = ViewportManager::new();
        viewports.sync_running_vms(&vms, &layout, events.as_ref());

        Self {
            theme,
            layout,
            host_caps,
            vms,
            selected_vm,
            ephemeral_prefs: HashMap::new(),
            create_dialog: None,
            pending_confirm: None,
            drop_hover: false,
            toast: None,
            port_input: TextInputState::default(),
            port_input_error: None,
            serial_open: false,
            serial_lines: Vec::new(),
            serial_connected: false,
            viewports,
            viewport_theater: false,
            events,
            scanner,
            serial_stream: SerialStreamHandle::default(),
        }
    }

    /// Return the currently selected [`VmSnapshot`], if any.
    pub fn current_vm(&self) -> Option<&VmSnapshot> {
        let name = self.selected_vm.as_deref()?;
        self.vms.iter().find(|v| v.config.name == name)
    }

    /// Whether ephemeral overlay is enabled for `vm` (defaults to `true` for
    /// `BootDiskImage` VMs).
    pub fn ephemeral_enabled(&self, vm: &VmSnapshot) -> bool {
        if vm.config.mode != CreationMode::BootDiskImage {
            return false;
        }
        self.ephemeral_prefs
            .get(&vm.config.name)
            .copied()
            .unwrap_or(true)
    }

    /// Host graphics label shown in the sidebar footer.
    pub fn host_graphics_label(&self) -> &'static str {
        match self.host_caps.resolve_graphics(GraphicsMode::Auto) {
            GraphicsBackend::Venus => "Vulkan Venus 3D",
            GraphicsBackend::Virgl => "Virgl OpenGL 3D",
            GraphicsBackend::Safe2d => "Safe 2D",
        }
    }

    /// Handle a background [`GuiEvent`] delivered via `calloop`.
    pub fn on_background_event(
        &mut self,
        event: GuiEvent,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        let mut cmds = vec![AppCommand::Redraw(DesktopWindow)];
        match event {
            GuiEvent::VmsReloaded(vms) => {
                self.apply_vm_list(vms);
                let vp_out =
                    self.viewports
                        .sync_running_vms(&self.vms, &self.layout, self.events.as_ref());
                if vp_out.release_grab {
                    cmds.push(AppCommand::SetInputGrab(None));
                }
                self.sync_serial_stream();
            }
            GuiEvent::Display { vm, event } => {
                let disconnected =
                    matches!(event, crucible_core::DisplayEvent::Disconnected { .. });
                let vp_out = self.viewports.on_display_event(&vm, event);
                if !vp_out.dirty {
                    cmds.clear();
                }
                if vp_out.release_grab {
                    cmds.push(AppCommand::SetInputGrab(None));
                }
                if disconnected && let Some(ref scanner) = self.scanner {
                    scanner.request();
                }
            }
            GuiEvent::ThemeChanged(theme) => {
                self.theme = *theme;
            }
            GuiEvent::SerialBatch { vm, lines, reset } => {
                if self.selected_vm.as_deref() == Some(vm.as_str()) {
                    if reset {
                        self.serial_lines = lines;
                    } else {
                        self.serial_lines.extend(lines);
                    }
                    if self.serial_lines.len() > MAX_SERIAL_BUFFER {
                        let excess = self.serial_lines.len() - MAX_SERIAL_BUFFER;
                        self.serial_lines.drain(..excess);
                    }
                    if self.serial_open {
                        cmds.push(AppCommand::ScrollIntoView(
                            DesktopWindow,
                            ConsoleView::tail_key(view::serial_console_key()),
                        ));
                    }
                }
            }
            GuiEvent::SerialStateChanged {
                vm,
                generation,
                connected,
            } => {
                if !connected {
                    self.serial_stream.mark_disconnected(&vm, generation);
                }
                if self.selected_vm.as_deref() == Some(vm.as_str()) {
                    self.serial_connected = connected;
                }
            }
            GuiEvent::FileDialogResult { purpose, result } => match result {
                Ok(paths) => {
                    if let Some(path) = paths.into_iter().next() {
                        cmds.extend(self.handle_picked_path(purpose, path));
                    }
                }
                Err(PortalError::Cancelled | PortalError::Closed) => {}
                Err(err) => {
                    cmds.extend(self.show_toast(
                        "File picker unavailable".into(),
                        Some(err.to_string()),
                        true,
                    ));
                }
            },
            GuiEvent::ActionCompleted {
                title,
                detail,
                is_error,
                refresh_vms,
                select_vm,
            } => {
                if let Some(name) = select_vm {
                    self.selected_vm = Some(name);
                }
                if refresh_vms {
                    if let Some(ref scanner) = self.scanner {
                        scanner.request();
                    } else {
                        let vms = scan_vms(&self.layout);
                        self.apply_vm_list(vms);
                    }
                }
                self.sync_serial_stream();
                cmds.extend(self.show_toast(title, detail, is_error));
            }
        }
        cmds
    }

    fn apply_vm_list(&mut self, vms: Vec<VmSnapshot>) {
        self.vms = vms;
        let still_present = self
            .selected_vm
            .as_deref()
            .is_some_and(|name| self.vms.iter().any(|v| v.config.name == name));
        if !still_present {
            self.selected_vm = self.vms.first().map(|v| v.config.name.clone());
        }
    }

    fn sync_serial_stream(&mut self) {
        if !self.serial_open {
            self.serial_stream.stop();
            self.serial_connected = false;
            return;
        }
        if let (Some(vm), Some(tx)) = (self.selected_vm.clone(), self.events.clone()) {
            self.serial_stream.follow(&vm, &self.layout, tx);
        } else {
            self.serial_stream.stop();
            self.serial_connected = false;
        }
    }

    fn show_toast(
        &mut self,
        title: String,
        body: Option<String>,
        is_error: bool,
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        self.toast = Some(ToastNotice {
            title,
            body,
            is_error,
        });
        if is_error {
            // Errors stay visible until dismissed (HIG: critical toasts stay).
            vec![AppCommand::CancelTimer(GuiTimer::ToastDismiss)]
        } else {
            vec![AppCommand::ScheduleTimer {
                tag: GuiTimer::ToastDismiss,
                delay: TOAST_AUTO_DISMISS,
            }]
        }
    }

    fn handle_picked_path(
        &mut self,
        purpose: FileDialogPurpose,
        path: PathBuf,
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        match purpose {
            FileDialogPurpose::NewVmMedia => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.set_media_path(path);
                }
                Vec::new()
            }
            FileDialogPurpose::InsertIso { vm } => {
                if let Some(tx) = self.events.clone() {
                    spawn_set_iso(vm, Some(path), self.layout.clone(), tx);
                }
                Vec::new()
            }
            FileDialogPurpose::AddSharedFolder { vm } => self.add_shared_folder(&vm, path),
        }
    }

    fn mutate_vm_config<F>(&mut self, vm: &str, mutate: F) -> Result<VmConfig, String>
    where
        F: FnOnce(&mut VmConfig) -> Result<(), String>,
    {
        let vm_paths = self.layout.vm_paths(vm).map_err(|e| e.to_string())?;
        let mut cfg = VmConfig::load(&vm_paths.config_file()).map_err(|e| e.to_string())?;
        mutate(&mut cfg)?;
        cfg.save(&vm_paths.config_file())
            .map_err(|e| e.to_string())?;
        // Update in-memory snapshot immediately without blocking the GUI thread on QMP/QGA.
        if let Some(entry) = self.vms.iter_mut().find(|v| v.config.name == vm) {
            entry.config = cfg.clone();
        }
        if let Some(ref scanner) = self.scanner {
            scanner.request();
        }
        Ok(cfg)
    }

    fn add_shared_folder(
        &mut self,
        vm: &str,
        host_path: PathBuf,
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        let base_tag = derive_share_tag(&host_path);
        match self.mutate_vm_config(vm, |cfg| {
            let mut tag = base_tag.clone();
            let mut n = 2u32;
            while cfg.shared_folders.iter().any(|f| f.tag == tag) {
                tag = format!("{base_tag}-{n}");
                n += 1;
            }
            cfg.shared_folders.push(SharedFolder {
                host_path: host_path.clone(),
                tag,
                readonly: false,
            });
            Ok(())
        }) {
            Ok(_) => self.show_toast(
                "Shared folder added".into(),
                Some("Applies on next boot if the VM is currently running.".into()),
                false,
            ),
            Err(err) => self.show_toast("Could not add shared folder".into(), Some(err), true),
        }
    }

    fn open_file_picker(&mut self, purpose: FileDialogPurpose, request: FileDialogRequest) {
        let Some(tx) = self.events.clone() else {
            return;
        };
        spawn_file_dialog(request, tx, move |result| GuiEvent::FileDialogResult {
            purpose,
            result,
        });
    }

    fn handle_dropped_paths(
        &mut self,
        paths: Vec<PathBuf>,
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        let Some(path) = paths.into_iter().next() else {
            return Vec::new();
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let mode = match ext.as_deref() {
            Some("iso") => CreationMode::InstallFromIso,
            Some("img" | "qcow2" | "qcow" | "raw") => CreationMode::BootDiskImage,
            _ => {
                return self.show_toast(
                    "Unsupported file type".into(),
                    Some("Drop an .iso, .img, or .qcow2 file to create a VM.".into()),
                    true,
                );
            }
        };
        self.create_dialog = Some(CreateDialogState::new(mode, Some(path)));
        vec![AppCommand::Focus(DesktopWindow, view::create_name_key())]
    }
}

impl DesktopApp for CrucibleApp {
    type Message = Msg;
    type Timer = GuiTimer;

    fn window(&self) -> (WindowSpec, (u32, u32)) {
        (
            WindowSpec {
                title: "Crucible".into(),
                app_id: "org.projectsolstice.crucible".into(),
                min_size: Some((840, 560)),
            },
            (1120, 740),
        )
    }

    fn view(&self, ctx: &mut ViewContext<'_>) -> Element<Self::Message> {
        view::build_view(self, ctx)
    }

    fn update(
        &mut self,
        msg: Self::Message,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        let mut cmds = vec![AppCommand::Redraw(DesktopWindow)];
        match msg {
            Msg::SelectVm(name) => {
                if self.selected_vm.as_deref() != Some(name.as_str()) {
                    if self.viewports.grabbed_vm.is_some() {
                        self.viewports.release_grab();
                        cmds.push(AppCommand::SetInputGrab(None));
                    }
                    self.selected_vm = Some(name);
                    self.serial_lines.clear();
                    self.serial_connected = false;
                    self.port_input.clear();
                    self.port_input_error = None;
                    self.sync_serial_stream();
                }
            }
            Msg::StartVm { vm, safe_2d } => {
                let ephemeral = self
                    .vms
                    .iter()
                    .find(|v| v.config.name == vm)
                    .is_some_and(|v| self.ephemeral_enabled(v));
                if let Some(tx) = self.events.clone() {
                    spawn_launch_vm(vm.clone(), vm, ephemeral, safe_2d, tx);
                }
            }
            Msg::TogglePauseVm(vm) => {
                let is_paused = self
                    .vms
                    .iter()
                    .find(|v| v.config.name == vm)
                    .is_some_and(|v| v.status.state == "paused");
                if let Some(tx) = self.events.clone() {
                    spawn_pause_resume(vm, !is_paused, self.layout.clone(), tx);
                }
            }
            Msg::ShutdownVm(vm) => {
                if let Some(tx) = self.events.clone() {
                    spawn_stop_vm(vm, false, self.layout.clone(), tx);
                }
            }
            Msg::ResetVm {
                vm,
                recreate_ephemeral,
                safe_2d,
            } => {
                if let Some(tx) = self.events.clone() {
                    spawn_reset_vm(vm, recreate_ephemeral, safe_2d, self.layout.clone(), tx);
                }
            }
            Msg::RequestDiscardEphemeral { vm, safe_2d } => {
                self.pending_confirm = Some(PendingConfirm::DiscardEphemeral { vm, safe_2d });
            }
            Msg::PickInsertIso(vm) => {
                let req = FileDialogRequest::open_file("Select ISO image")
                    .accept_label("Insert")
                    .filter(FileFilter::new("ISO images", ["*.iso", "*.ISO"]));
                self.open_file_picker(FileDialogPurpose::InsertIso { vm }, req);
            }
            Msg::EjectIso(vm) => {
                if let Some(tx) = self.events.clone() {
                    spawn_set_iso(vm, None, self.layout.clone(), tx);
                }
            }
            Msg::SetGraphicsMode { vm, mode } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.graphics = mode;
                    Ok(())
                }) {
                    cmds.extend(self.show_toast(
                        "Failed to update graphics".into(),
                        Some(err),
                        true,
                    ));
                }
            }
            Msg::ToggleEphemeralPref(vm) => {
                let current = self.ephemeral_prefs.get(&vm).copied().unwrap_or(true);
                self.ephemeral_prefs.insert(vm, !current);
            }
            Msg::RequestDeleteVm(vm) => {
                self.pending_confirm = Some(PendingConfirm::DeleteVm(vm));
            }
            Msg::CancelConfirm => {
                self.pending_confirm = None;
            }
            Msg::ConfirmPending => {
                if let Some(action) = self.pending_confirm.take()
                    && let Some(tx) = self.events.clone()
                {
                    match action {
                        PendingConfirm::DeleteVm(vm) => {
                            spawn_delete_vm(vm, self.layout.clone(), tx);
                        }
                        PendingConfirm::DiscardEphemeral { vm, safe_2d } => {
                            spawn_reset_vm(vm, true, safe_2d, self.layout.clone(), tx);
                        }
                    }
                }
            }

            // ── 3 instant creation flows ────────────────────────────────────
            Msg::OpenCreateDialog(mode) => {
                self.create_dialog = Some(CreateDialogState::new(mode, None));
                cmds.push(AppCommand::Focus(DesktopWindow, view::create_name_key()));
            }
            Msg::CloseCreateDialog => {
                self.create_dialog = None;
            }
            Msg::CreateSetMode(mode) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.mode = mode;
                    dialog.ephemeral_overlay = mode == CreationMode::BootDiskImage;
                }
            }
            Msg::CreateNameInput(event) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    match dialog.name.apply_key(&event) {
                        Some(TextInputAction::Changed) => {
                            dialog.name_error = None;
                        }
                        Some(TextInputAction::Escape) => {
                            self.create_dialog = None;
                        }
                        Some(TextInputAction::Submit) => {
                            cmds.extend(self.submit_create_dialog());
                        }
                        None => {}
                    }
                }
            }
            Msg::CreatePickMedia => {
                let mode = self
                    .create_dialog
                    .as_ref()
                    .map(|d| d.mode)
                    .unwrap_or(CreationMode::InstallFromIso);
                let req = match mode {
                    CreationMode::InstallFromIso | CreationMode::LiveIso => {
                        FileDialogRequest::open_file("Select ISO image")
                            .accept_label("Select")
                            .filter(FileFilter::new("ISO images", ["*.iso", "*.ISO"]))
                    }
                    CreationMode::BootDiskImage => {
                        FileDialogRequest::open_file("Select disk image")
                            .accept_label("Select")
                            .filter(FileFilter::new(
                                "Disk images",
                                ["*.img", "*.qcow2", "*.qcow", "*.raw"],
                            ))
                    }
                };
                self.open_file_picker(FileDialogPurpose::NewVmMedia, req);
            }
            Msg::CreateSetVcpus(vcpus) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.vcpus = vcpus;
                }
            }
            Msg::CreateSetMemory(memory_mib) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.memory_mib = memory_mib;
                }
            }
            Msg::CreateSetDiskGib(disk_gib) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.disk_gib = disk_gib;
                }
            }
            Msg::CreateToggleEphemeral => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.ephemeral_overlay = !dialog.ephemeral_overlay;
                }
            }
            Msg::CreateToggleBootNow => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.boot_now = !dialog.boot_now;
                }
            }
            Msg::CreateSubmit => {
                cmds.extend(self.submit_create_dialog());
            }

            // ── Shared folders ──────────────────────────────────────────────
            Msg::PickAddSharedFolder(vm) => {
                let req = FileDialogRequest::pick_folder("Share host folder").accept_label("Share");
                self.open_file_picker(FileDialogPurpose::AddSharedFolder { vm }, req);
            }
            Msg::ToggleSharedFolderRo { vm, tag } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    if let Some(folder) = cfg.shared_folders.iter_mut().find(|f| f.tag == tag) {
                        folder.readonly = !folder.readonly;
                    }
                    Ok(())
                }) {
                    cmds.extend(self.show_toast("Failed to update folder".into(), Some(err), true));
                }
            }
            Msg::RemoveSharedFolder { vm, tag } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.shared_folders.retain(|f| f.tag != tag);
                    Ok(())
                }) {
                    cmds.extend(self.show_toast("Failed to remove folder".into(), Some(err), true));
                }
            }
            Msg::CopyMountCommand { tag, readonly } => {
                let opts = if readonly { "-o ro " } else { "" };
                let cmd = format!(
                    "sudo mkdir -p /mnt/{tag} && sudo mount -t virtiofs {opts}{tag} /mnt/{tag}"
                );
                cmds.push(AppCommand::CopyClipboard(cmd.clone()));
                cmds.extend(self.show_toast(
                    format!("Copied mount command for {tag}"),
                    Some(cmd),
                    false,
                ));
            }
            Msg::MountSharedFolderQga { vm, tag, readonly } => {
                if let Some(tx) = self.events.clone() {
                    spawn_mount_shared_folder(vm, tag, readonly, self.layout.clone(), tx);
                }
            }

            // ── Networking ──────────────────────────────────────────────────
            Msg::ToggleNetworkOnline(vm) => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.network.online = !cfg.network.online;
                    Ok(())
                }) {
                    cmds.extend(self.show_toast(
                        "Failed to update network".into(),
                        Some(err),
                        true,
                    ));
                }
            }
            Msg::ToggleAutoSsh(vm) => {
                let used_ports: HashSet<u16> = self
                    .vms
                    .iter()
                    .flat_map(|v| v.config.network.port_forwards.iter())
                    .filter(|p| p.protocol == PortProtocol::Tcp)
                    .map(|p| p.host_port)
                    .collect();
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    if let Some(pos) = cfg
                        .network
                        .port_forwards
                        .iter()
                        .position(|p| p.protocol == PortProtocol::Tcp && p.guest_port == 22)
                    {
                        cfg.network.port_forwards.remove(pos);
                    } else {
                        let host_port = find_free_ssh_host_port(&used_ports).ok_or_else(|| {
                            "no free host TCP port available in 2222..=2322".to_owned()
                        })?;
                        cfg.network.port_forwards.push(PortForward {
                            host_port,
                            guest_port: 22,
                            protocol: PortProtocol::Tcp,
                        });
                    }
                    Ok(())
                }) {
                    cmds.extend(self.show_toast(
                        "Failed to update SSH forward".into(),
                        Some(err),
                        true,
                    ));
                }
            }
            Msg::CopySshCommand(host_port) => {
                let cmd = format!("ssh -p {host_port} localhost");
                cmds.push(AppCommand::CopyClipboard(cmd.clone()));
                cmds.extend(self.show_toast("Copied SSH command".into(), Some(cmd), false));
            }
            Msg::PortInputEvent(event) => match self.port_input.apply_key(&event) {
                Some(TextInputAction::Changed) => {
                    self.port_input_error = None;
                }
                Some(TextInputAction::Escape) => {
                    self.port_input.clear();
                    self.port_input_error = None;
                }
                Some(TextInputAction::Submit) => {
                    if let Some(vm) = self.selected_vm.clone() {
                        cmds.extend(self.add_port_forward_from_input(&vm));
                    }
                }
                None => {}
            },
            Msg::AddPortForward(vm) => {
                cmds.extend(self.add_port_forward_from_input(&vm));
            }
            Msg::RemovePortForward {
                vm,
                host_port,
                protocol,
            } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.network
                        .port_forwards
                        .retain(|p| !(p.host_port == host_port && p.protocol == protocol));
                    Ok(())
                }) {
                    cmds.extend(self.show_toast(
                        "Failed to remove port forward".into(),
                        Some(err),
                        true,
                    ));
                }
            }

            // ── Serial console drawer ───────────────────────────────────────
            Msg::ToggleSerialDrawer => {
                self.serial_open = !self.serial_open;
                self.sync_serial_stream();
                if self.serial_open {
                    cmds.push(AppCommand::ScrollIntoView(
                        DesktopWindow,
                        ConsoleView::tail_key(view::serial_console_key()),
                    ));
                }
            }
            Msg::ClearSerialLog => {
                self.serial_lines.clear();
            }
            Msg::CopySerialLog => {
                let text: String = self
                    .serial_lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                cmds.push(AppCommand::CopyClipboard(text));
                cmds.extend(self.show_toast("Copied serial console log".into(), None, false));
            }

            // ── Embedded zero-copy VM viewport (#12) ────────────────────────
            Msg::GrabViewport { vm, lock_pointer } => {
                self.viewports.start_grab(vm, lock_pointer);
                cmds.push(AppCommand::SetInputGrab(Some((
                    DesktopWindow,
                    InputGrab {
                        lock_pointer,
                        inhibit_shortcuts: true,
                    },
                ))));
            }
            Msg::ReleaseViewportGrab => {
                self.viewports.release_grab();
                cmds.push(AppCommand::SetInputGrab(None));
            }
            Msg::ToggleViewportTheater => {
                self.viewport_theater = !self.viewport_theater;
                self.viewports.last_viewport_rect = None;
            }
            Msg::ViewportDrag { vm, event } => {
                self.viewports.last_viewport_rect = Some(event.rect);
                match event.phase {
                    DragPhase::Start => {
                        if self.viewports.grabbed_vm.as_deref() != Some(vm.as_str()) {
                            self.viewports.start_grab(vm.clone(), false);
                            cmds.push(AppCommand::SetInputGrab(Some((
                                DesktopWindow,
                                InputGrab {
                                    lock_pointer: false,
                                    inhibit_shortcuts: true,
                                },
                            ))));
                        }
                        self.viewports.send_abs_pointer(&vm, event.pos, event.rect);
                        self.viewports
                            .send_mouse_button(&vm, PointerButton::BTN_LEFT, true);
                    }
                    DragPhase::Move => {
                        self.viewports.send_abs_pointer(&vm, event.pos, event.rect);
                    }
                    DragPhase::End | DragPhase::Cancel => {
                        self.viewports.send_abs_pointer(&vm, event.pos, event.rect);
                        self.viewports
                            .send_mouse_button(&vm, PointerButton::BTN_LEFT, false);
                    }
                }
            }
            Msg::DismissToast => {
                self.toast = None;
                cmds.push(AppCommand::CancelTimer(GuiTimer::ToastDismiss));
            }
        }
        cmds
    }

    fn on_timer(
        &mut self,
        tag: Self::Timer,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        match tag {
            GuiTimer::ToastDismiss => {
                self.toast = None;
                vec![AppCommand::Redraw(DesktopWindow)]
            }
        }
    }

    fn on_raw_input(
        &mut self,
        event: RawInputEvent,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        let released = self
            .viewports
            .handle_raw_input(event, self.selected_vm.as_deref());
        if released {
            vec![
                AppCommand::SetInputGrab(None),
                AppCommand::Redraw(DesktopWindow),
            ]
        } else if matches!(event, RawInputEvent::PointerLockChanged { .. }) {
            vec![AppCommand::Redraw(DesktopWindow)]
        } else {
            Vec::new()
        }
    }

    fn sync_images(&mut self, images: &mut ImageStore) {
        self.viewports.sync_images(images);
    }

    fn on_file_drop(
        &mut self,
        event: FileDropEvent,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        let mut cmds = vec![AppCommand::Redraw(DesktopWindow)];
        match event {
            FileDropEvent::Entered { .. } | FileDropEvent::Moved { .. } => {
                self.drop_hover = true;
            }
            FileDropEvent::Left => {
                self.drop_hover = false;
            }
            FileDropEvent::Dropped { paths, .. } => {
                self.drop_hover = false;
                cmds.extend(self.handle_dropped_paths(paths));
            }
        }
        cmds
    }

    fn on_layout(&mut self, frame: &BuiltFrame<Self::Message>, scale: f32, _now: Instant) {
        if let Some(vm_name) = self.selected_vm.clone()
            && let Some(rect) = frame.rect_of(view::viewport_surface_key(&vm_name))
        {
            self.viewports.update_viewport_layout(&vm_name, rect, scale);
        }
    }
}

impl CrucibleApp {
    fn submit_create_dialog(&mut self) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        let Some(dialog) = self.create_dialog.as_mut() else {
            return Vec::new();
        };
        let name = dialog.name.value.trim().to_owned();
        if dialog.mode != CreationMode::LiveIso
            && let Err(err) = validate_vm_name(&name)
        {
            dialog.name_error = Some(err.to_string());
            return Vec::new();
        }
        let Some(media_path) = dialog.media_path.clone() else {
            dialog.name_error = Some("Choose an ISO or disk image first.".into());
            return Vec::new();
        };

        let params = CreateVmParams {
            name: if name.is_empty() {
                derive_vm_name(&media_path)
            } else {
                name
            },
            mode: dialog.mode,
            media_path,
            vcpus: dialog.vcpus,
            memory_mib: dialog.memory_mib,
            disk_gib: dialog.disk_gib,
            ephemeral_overlay: dialog.ephemeral_overlay,
            boot_now: dialog.boot_now,
        };

        if params.mode == CreationMode::BootDiskImage {
            self.ephemeral_prefs
                .insert(params.name.clone(), params.ephemeral_overlay);
        }
        self.create_dialog = None;

        if let Some(tx) = self.events.clone() {
            spawn_create_vm(params, self.layout.clone(), tx);
        }
        Vec::new()
    }

    fn add_port_forward_from_input(
        &mut self,
        vm: &str,
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        let spec = self.port_input.value.trim().to_owned();
        if spec.is_empty() {
            return Vec::new();
        }
        let pf = match parse_port_spec(&spec) {
            Ok(pf) => pf,
            Err(err) => {
                self.port_input_error = Some(err);
                return Vec::new();
            }
        };
        match self.mutate_vm_config(vm, |cfg| {
            cfg.network.port_forwards.push(pf);
            Ok(())
        }) {
            Ok(_) => {
                self.port_input.clear();
                self.port_input_error = None;
                Vec::new()
            }
            Err(err) => {
                self.port_input_error = Some(err);
                Vec::new()
            }
        }
    }
}

/// Derive a valid VM name from an ISO or disk image file path.
pub fn derive_vm_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("vm")
        .to_ascii_lowercase();
    let mut cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while cleaned.contains("--") {
        cleaned = cleaned.replace("--", "-");
    }
    let trimmed = cleaned.trim_matches(['-', '_']);
    let mut out = if trimmed.is_empty()
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        format!("vm-{trimmed}")
    } else {
        trimmed.to_owned()
    };
    out.truncate(48);
    out.trim_end_matches(['-', '_']).to_owned()
}

/// Derive a valid `virtiofs` mount tag from a host directory path.
fn derive_share_tag(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("share")
        .to_ascii_lowercase();
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    cleaned.truncate(28);
    let trimmed = cleaned.trim_matches(['-', '_', '.']);
    if trimmed.is_empty() {
        "share".into()
    } else {
        trimmed.to_owned()
    }
}

/// Parse `host:guest` or `host:guest/udp` into a [`PortForward`].
pub fn parse_port_spec(raw: &str) -> Result<PortForward, String> {
    let (ports_part, protocol) = match raw.split_once('/') {
        Some((p, proto)) if proto.eq_ignore_ascii_case("tcp") => (p, PortProtocol::Tcp),
        Some((p, proto)) if proto.eq_ignore_ascii_case("udp") => (p, PortProtocol::Udp),
        Some((_, proto)) => {
            return Err(format!("invalid protocol '{proto}' (use tcp or udp)"));
        }
        None => (raw, PortProtocol::Tcp),
    };
    let (host_str, guest_str) = ports_part
        .split_once(':')
        .ok_or_else(|| "use host:guest format (e.g. 8080:80)".to_owned())?;
    let host_port: u16 = host_str
        .parse()
        .map_err(|_| format!("invalid host port '{host_str}'"))?;
    let guest_port: u16 = guest_str
        .parse()
        .map_err(|_| format!("invalid guest port '{guest_str}'"))?;
    if host_port == 0 || guest_port == 0 {
        return Err("ports must be between 1 and 65535".into());
    }
    Ok(PortForward {
        host_port,
        guest_port,
        protocol,
    })
}

/// Find an available localhost TCP port for SSH forwarding across all
/// configured VMs and active host listeners (`2222..=2322`).
fn find_free_ssh_host_port(used_by_vms: &HashSet<u16>) -> Option<u16> {
    (2222u16..=2322u16)
        .find(|port| !used_by_vms.contains(port) && TcpListener::bind(("127.0.0.1", *port)).is_ok())
}

/// Helper to construct a stable [`NodeKey`] for a VM row.
pub fn vm_nav_key(name: &str) -> NodeKey {
    NodeKey::named("vm-nav").child(name)
}
