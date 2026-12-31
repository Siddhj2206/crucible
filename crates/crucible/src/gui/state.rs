//! Crucible desktop application state, message handling, and `DesktopApp` impl.
//!
//! Built on Triton's Libadwaita-class desktop primitives:
//! - [`NavigationStack<ViewPage>`] for Library → VM Display transitions with
//!   automatic `HeaderBar` back navigation and directional spring slide/fade.
//! - [`ToastQueue<Msg>`] managed by [`triton_kit::ApplicationWindow`] (zero
//!   per-app toast timers or overlay stacking).
//! - Engine-anchored popover menus, modal portals, and typed `PreferencesGroup`
//!   rows (`SpinRow`, `SwitchRow`, `ComboRow`, `ActionRow`, `EntryRow`).

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crucible_core::{
    CreationMode, DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, FeatureMode, GraphicsMode, PortForward,
    PortProtocol, SharedFolder, StorageLayout, VmConfig, detect_os_profile, validate_vm_name,
};
use triton_design::icon::Icon;
use triton_engine::services::{DesktopEvent, DesktopServices, Notification};
use triton_engine::{
    AppCommand, BuiltFrame, DesktopApp, DesktopWindow, DragEvent, DragPhase, Element, EventSender,
    FileDialogRequest, FileDropEvent, FileFilter, ImageStore, InputEvent, InputGrab, PointerButton,
    PortalError, RawInputEvent, ViewContext, WindowSpec, spawn_file_dialog,
};
use triton_kit::{
    ConsoleLine, ConsoleView, LiveThemeWatcher, NavigationStack, StatusTone, TextInputAction,
    TextInputState, Toast, ToastQueue,
};

use super::view;
use super::viewport::{DisplayScaleMode, ViewportManager};
use super::watcher::{
    CreateVmParams, FileDialogPurpose, GuiEvent, ScanWorker, SerialStreamHandle, VmSnapshot,
    scan_vms, spawn_create_vm, spawn_delete_checkpoint, spawn_delete_vm, spawn_launch_vm,
    spawn_mount_shared_folder, spawn_pause_resume, spawn_release_agent_input, spawn_reset_vm,
    spawn_rewind_checkpoint, spawn_save_checkpoint, spawn_set_input_policy, spawn_set_iso,
    spawn_stop_vm, spawn_take_screenshot,
};

/// Maximum lines retained in memory for the serial console drawer.
const MAX_SERIAL_BUFFER: usize = 2000;
/// Error toasts stay visible longer than informational notices.
const ERROR_TOAST_TIMEOUT: Duration = Duration::from_secs(8);

/// The library and guest workspace have separate input routing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ViewPage {
    /// Collection overview of all configured VMs.
    #[default]
    Library,
    /// Edge-to-edge display workspace for the named VM.
    Vm(String),
}

/// Active tab inside the machine settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefsTab {
    Session,
    /// CPU, memory, graphics acceleration, disk/ephemeral overlay, danger zone.
    #[default]
    Resources,
    /// CD-ROM / ISO media and virtiofs shared folders.
    Devices,
    /// User-mode networking (`passt`), SSH forwarding, and port rules.
    Network,
}

pub const MIN_VCPUS: u32 = 1;
pub const MAX_VCPUS: u32 = 64;
pub const MIN_MEMORY_GIB: u64 = 1;
pub const MAX_MEMORY_GIB: u64 = 256;
pub const MIN_DISK_GIB: u64 = 4;
pub const MAX_DISK_GIB: u64 = 2048;

/// Machine settings can be opened from either workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefsDialogState {
    pub vm: String,
    pub tab: PrefsTab,
}

/// Anchored toolbar popover menu currently open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveMenu {
    /// Display scaling, auto-resize to window, resolution presets, pointer lock.
    Display,
    /// Send host-intercepted key chords (`Ctrl+Alt+Del`, `Ctrl+Alt+F1..F7`, `Super`).
    SendKeys,
    /// Top-level guest actions.
    Machine,
    /// VM power & lifecycle actions (Pause, Shut Down, Reset, Restart Fresh, Safe 2D).
    Power,
}

/// Standard host-intercepted key chords offered in the Send Keys menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyChordPreset {
    CtrlAltDel,
    CtrlAltBackspace,
    CtrlAltF1,
    CtrlAltF2,
    CtrlAltF3,
    CtrlAltF7,
    Super,
    PrintScreen,
}

impl KeyChordPreset {
    /// Linux evdev keycodes sent in press order (and released in reverse).
    pub const fn evdev_codes(self) -> &'static [u32] {
        match self {
            Self::CtrlAltDel => &[29, 56, 111], // LeftCtrl + LeftAlt + Delete
            Self::CtrlAltBackspace => &[29, 56, 14], // LeftCtrl + LeftAlt + Backspace
            Self::CtrlAltF1 => &[29, 56, 59],   // LeftCtrl + LeftAlt + F1
            Self::CtrlAltF2 => &[29, 56, 60],   // LeftCtrl + LeftAlt + F2
            Self::CtrlAltF3 => &[29, 56, 61],   // LeftCtrl + LeftAlt + F3
            Self::CtrlAltF7 => &[29, 56, 65],   // LeftCtrl + LeftAlt + F7
            Self::Super => &[125],              // LeftMeta (Super)
            Self::PrintScreen => &[99],         // SysRq / PrintScreen
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::CtrlAltDel => "Ctrl + Alt + Delete",
            Self::CtrlAltBackspace => "Ctrl + Alt + Backspace",
            Self::CtrlAltF1 => "Ctrl + Alt + F1 (TTY 1)",
            Self::CtrlAltF2 => "Ctrl + Alt + F2 (TTY 2)",
            Self::CtrlAltF3 => "Ctrl + Alt + F3 (TTY 3)",
            Self::CtrlAltF7 => "Ctrl + Alt + F7 (TTY 7)",
            Self::Super => "Super (Meta)",
            Self::PrintScreen => "Print Screen",
        }
    }
}

/// Pending destructive confirmation modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingConfirm {
    /// Permanently delete a VM and its disk images.
    DeleteVm(String),
    Reset {
        vm: String,
        safe_2d: bool,
    },
    DeleteCheckpoint {
        vm: String,
        name: String,
    },
    /// Stop and discard a running ephemeral session (fresh restart or Safe 2D reboot).
    DiscardEphemeral {
        vm: String,
        safe_2d: bool,
    },
    /// Rewind a running VM to a saved CoW checkpoint (discards unsaved RAM/disk state).
    RewindCheckpoint {
        vm: String,
        name: String,
    },
}

/// State of the "New Virtual Machine" modal creation assistant (3 instant flows).
#[derive(Debug, Clone)]
pub struct CreateDialogState {
    pub mode: CreationMode,
    pub name: TextInputState,
    pub name_error: Option<String>,
    pub media_path: Option<PathBuf>,
    pub detected_os: Option<&'static str>,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub secure_boot: FeatureMode,
    pub tpm: FeatureMode,
    pub ephemeral_overlay: bool,
    pub boot_now: bool,
}

impl CreateDialogState {
    pub fn new(mode: CreationMode, media_path: Option<PathBuf>) -> Self {
        let derived_name = media_path
            .as_deref()
            .map(derive_vm_name)
            .unwrap_or_default();
        let mem_gib = (DEFAULT_MEMORY_MIB / 1024).max(MIN_MEMORY_GIB);
        let mut state = Self {
            mode,
            name: TextInputState::new(derived_name),
            name_error: None,
            media_path: None,
            detected_os: None,
            vcpus: DEFAULT_VCPUS,
            memory_mib: mem_gib * 1024,
            disk_gib: 32,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
            ephemeral_overlay: mode == CreationMode::BootDiskImage,
            boot_now: true,
        };
        if let Some(path) = media_path {
            state.apply_media_profile(&path);
            state.media_path = Some(path);
        }
        state
    }

    pub fn set_media_path(&mut self, path: PathBuf) {
        if self.name.value.trim().is_empty() {
            self.name = TextInputState::new(derive_vm_name(&path));
            self.name_error = None;
        }
        self.apply_media_profile(&path);
        self.media_path = Some(path);
    }

    fn apply_media_profile(&mut self, path: &Path) {
        let profile = detect_os_profile(path);
        self.detected_os = Some(profile.display_name);
        self.vcpus = profile.recommended_vcpus.clamp(MIN_VCPUS, MAX_VCPUS);
        let mem_gib = (profile.recommended_memory_mib / 1024).clamp(MIN_MEMORY_GIB, MAX_MEMORY_GIB);
        self.memory_mib = mem_gib * 1024;
        self.disk_gib = profile
            .recommended_disk_gib
            .clamp(MIN_DISK_GIB, MAX_DISK_GIB);
        self.secure_boot = profile.secure_boot;
        self.tpm = profile.tpm;
    }
}

/// UI messages emitted by interactive widgets in [`view`].
#[derive(Debug, Clone)]
pub enum Msg {
    ToggleNotifications,
    RequestBackground,
    ToggleSuspend,
    // ── Navigation & Library overview ───────────────────────────────────────
    GoLibrary,
    FocusSearch,
    OpenVm(String),
    ClearSearch,
    LibrarySearchInput(InputEvent),

    // ── Anchored popover menus ──────────────────────────────────────────────
    ToggleMenu(ActiveMenu),
    CloseMenu,

    // ── VM Preferences modal ────────────────────────────────────────────────
    OpenPrefs {
        vm: String,
        tab: PrefsTab,
    },
    SetPrefsTab(PrefsTab),
    ClosePrefs,

    // ── VM lifecycle controls ───────────────────────────────────────────────
    StartVm {
        vm: String,
        safe_2d: bool,
    },
    TogglePauseVm(String),
    SaveCheckpoint(String),
    RewindCheckpoint {
        vm: String,
        name: String,
    },
    DeleteCheckpoint {
        vm: String,
        name: String,
    },
    SetInputPolicy {
        vm: String,
        policy: crucible_vmm::virtio::input::InputArbitrationPolicy,
    },
    TakeScreenshot(String),
    ReleaseAgentInput(String),
    ShutdownVm(String),
    ResetVm {
        vm: String,

        safe_2d: bool,
    },
    RequestDiscardEphemeral {
        vm: String,
        safe_2d: bool,
    },
    RequestDeleteVm(String),
    CancelConfirm,
    ConfirmPending,

    // ── VM hardware & media settings (Preferences) ──────────────────────────
    SetVmVcpus {
        vm: String,
        vcpus: u32,
    },
    SetVmMemory {
        vm: String,
        memory_mib: u64,
    },
    SetGraphicsMode {
        vm: String,
        mode: GraphicsMode,
    },
    SetSecureBoot {
        vm: String,
        mode: FeatureMode,
    },
    SetTpm {
        vm: String,
        mode: FeatureMode,
    },
    ToggleEphemeralPref(String),
    PickInsertIso(String),
    EjectIso(String),

    // ── 3 instant VM creation flows ─────────────────────────────────────────
    OpenCreateDialog(CreationMode),
    CloseCreateDialog,
    CreateSetMode(CreationMode),
    CreateNameInput(InputEvent),
    CreatePickMedia,
    CreateSetVcpus(u32),
    CreateSetMemory(u64),
    CreateSetDiskGib(u64),
    CreateSetSecureBoot(FeatureMode),
    CreateSetTpm(FeatureMode),
    CreateToggleEphemeral,
    CreateToggleBootNow,
    CreateSubmit,

    // ── Shared folders ──────────────────────────────────────────────────────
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
    MountSharedFolderGuestd {
        vm: String,
        tag: String,
        readonly: bool,
    },

    // ── Networking ──────────────────────────────────────────────────────────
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

    // ── Serial console drawer ───────────────────────────────────────────────
    ToggleSerialDrawer,
    ResizeSerial(f32),
    ClearSerialLog,
    CopySerialLog,

    // ── Embedded zero-copy VM viewport & display controls ───────────────────
    ToggleAutoResize,
    SetScaleMode(DisplayScaleMode),
    ToggleFullscreen,
    SetFixedResolution(u32, u32),
    SendKeyChord(KeyChordPreset),
    GrabViewport {
        vm: String,
        lock_pointer: bool,
    },
    ReleaseViewportGrab,
    ViewportDrag {
        vm: String,
        event: DragEvent,
    },

    // ── Toast ───────────────────────────────────────────────────────────────
    DismissToast,
}

/// Root desktop application state for Crucible.
pub struct CrucibleApp {
    pub theme: LiveThemeWatcher,
    pub desktop: Option<DesktopServices>,
    pub suspend_requested: bool,
    pub suspend_pending: bool,
    pub launch_notifications: bool,
    pub background: Option<bool>,
    portal_parent: Option<String>,
    pub layout: StorageLayout,
    pub vms: Vec<VmSnapshot>,

    /// Navigation stack (`Library` root → `Vm(name)` display workspace).
    pub nav: NavigationStack<ViewPage>,
    pub search_input: TextInputState,

    /// Per-VM preference for booting `BootDiskImage` VMs with an ephemeral overlay
    /// (defaults to `true`).
    pub ephemeral_prefs: HashMap<String, bool>,
    /// VMs with an in-flight `spawn_launch_vm` so double-clicks / rapid opens never
    /// race on the lifecycle lock and pop a spurious "already running" error toast.
    pub launching_vms: HashSet<String>,
    /// VMs whose `spawn_launch_vm` succeeded and are waiting for the next scanner
    /// refresh so even an immediate guest exit clears the launch guard cleanly.
    launch_awaiting_scan: HashSet<String>,

    // Modals, sheets, anchored menus & managed toast queue
    pub active_menu: Option<ActiveMenu>,
    pub fullscreen: bool,
    pub prefs_dialog: Option<PrefsDialogState>,
    pub create_dialog: Option<CreateDialogState>,
    pub pending_confirm: Option<PendingConfirm>,
    pub drop_hover: bool,
    pub toasts: ToastQueue<Msg>,

    // Inline port-forward input inside Preferences -> Network
    pub port_input: TextInputState,
    pub port_input_error: Option<String>,

    // Serial console bottom drawer state (in VM Display view)
    pub serial_open: bool,
    pub serial_height: f32,
    pub serial_lines: Vec<ConsoleLine>,
    pub serial_connected: bool,

    // Embedded zero-copy VM viewports & live Library thumbnails
    pub viewports: ViewportManager,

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
        let theme = LiveThemeWatcher::new();
        let vms = if scanner.is_some() {
            Vec::new()
        } else {
            scan_vms(&layout)
        };

        let mut viewports = ViewportManager::new();
        viewports.sync_running_vms(&vms, &layout, events.as_ref());

        Self {
            theme,
            desktop: None,
            suspend_requested: false,
            suspend_pending: false,
            launch_notifications: false,
            background: None,
            portal_parent: None,
            layout,
            vms,
            nav: NavigationStack::new(ViewPage::Library),

            search_input: TextInputState::default(),
            ephemeral_prefs: HashMap::new(),
            launching_vms: HashSet::new(),
            launch_awaiting_scan: HashSet::new(),
            active_menu: None,
            fullscreen: false,
            prefs_dialog: None,
            create_dialog: None,
            pending_confirm: None,
            drop_hover: false,
            toasts: ToastQueue::new(),
            port_input: TextInputState::default(),
            port_input_error: None,
            serial_open: false,
            serial_height: 240.,
            serial_lines: Vec::new(),
            serial_connected: false,
            viewports,
            events,
            scanner,
            serial_stream: SerialStreamHandle::default(),
        }
    }

    /// Currently active top-level page.
    pub fn page(&self) -> &ViewPage {
        self.nav.current()
    }

    /// Name of the VM currently open in [`ViewPage::Vm`], if any.
    pub fn active_vm_name(&self) -> Option<&str> {
        match self.nav.current() {
            ViewPage::Vm(name) => Some(name.as_str()),
            ViewPage::Library => None,
        }
    }

    /// Return the [`VmSnapshot`] for the VM currently open in Display view.
    pub fn active_vm(&self) -> Option<&VmSnapshot> {
        let name = self.active_vm_name()?;
        self.vm_by_name(name)
    }

    /// Look up any VM by name.
    pub fn vm_by_name(&self, name: &str) -> Option<&VmSnapshot> {
        self.vms.iter().find(|v| v.config.name == name)
    }

    /// Return VMs filtered by the Library search query, with running/paused VMs
    /// surfaced first (matching GNOME Boxes overview ordering).
    pub fn filtered_vms(&self) -> Vec<&VmSnapshot> {
        let query = self.search_input.value.trim().to_ascii_lowercase();
        let mut list: Vec<&VmSnapshot> = self
            .vms
            .iter()
            .filter(|vm| query.is_empty() || vm.config.name.to_ascii_lowercase().contains(&query))
            .collect();
        list.sort_by_key(|vm| match vm.status.state.as_str() {
            "running" => 0u8,
            "paused" => 1,
            "starting" => 2,
            _ => 3,
        });
        list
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

    /// Handle a background [`GuiEvent`] delivered via `calloop`.
    pub fn on_background_event(
        &mut self,
        event: GuiEvent,
        now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, ()>> {
        let mut cmds = vec![AppCommand::Redraw(DesktopWindow)];
        match event {
            GuiEvent::Desktop(event) => match event {
                DesktopEvent::Activate { token, action, .. } => {
                    if let Some(token) = token {
                        cmds.push(AppCommand::ActivateSurface {
                            id: DesktopWindow,
                            token,
                        });
                    }
                    if action.as_deref() == Some("library") {
                        self.return_to_library(&mut cmds);
                    }
                }
                DesktopEvent::Background(result) => {
                    self.background = match result {
                        Ok(true) => {
                            self.push_toast("Background access granted", None, false, now);
                            Some(true)
                        }
                        Ok(false) => {
                            self.push_toast("Background access declined", None, false, now);
                            None
                        }
                        Err(err) => {
                            self.push_toast("Background access unavailable", Some(&err), true, now);
                            None
                        }
                    };
                }
                DesktopEvent::Inhibited(result) => {
                    self.suspend_pending = false;
                    let acquired = matches!(result, Ok(true));
                    match result {
                        Ok(active) => self.suspend_requested = active,
                        Err(err) => self.push_toast(
                            "Could not change suspend setting",
                            Some(&err),
                            true,
                            now,
                        ),
                    }
                    if acquired
                        && !self
                            .vms
                            .iter()
                            .any(|v| matches!(v.status.state.as_str(), "running" | "paused"))
                    {
                        return self.update(Msg::ToggleSuspend, now);
                    }
                }
                DesktopEvent::NotificationError(err) => {
                    tracing::debug!(%err,"desktop notification unavailable")
                }
            },
            GuiEvent::VmsReloaded(vms) => {
                self.apply_vm_list(vms, &mut cmds);
                let vp_out =
                    self.viewports
                        .sync_running_vms(&self.vms, &self.layout, self.events.as_ref());
                if vp_out.release_grab {
                    cmds.push(AppCommand::SetInputGrab(None));
                }
                self.sync_serial_stream();
            }
            GuiEvent::FrameReady => {}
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
            GuiEvent::ThemeChanged => {
                if self.theme.poll() {
                    cmds.push(AppCommand::SetReduceMotion(self.theme.reduce_motion()));
                } else {
                    cmds.clear();
                }
            }
            GuiEvent::SerialBatch { vm, lines, reset } => {
                if self.active_vm_name() == Some(vm.as_str()) {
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
                if self.active_vm_name() == Some(vm.as_str()) {
                    self.serial_connected = connected;
                }
            }
            GuiEvent::FileDialogResult { purpose, result } => match result {
                Ok(paths) => {
                    if let Some(path) = paths.into_iter().next() {
                        cmds.extend(self.handle_picked_path(purpose, path, now));
                    }
                }
                Err(PortalError::Cancelled | PortalError::Closed) => {}
                Err(err) => {
                    self.push_toast("File picker unavailable", Some(&err.to_string()), true, now);
                }
            },
            GuiEvent::LaunchCompleted {
                vm,
                title,
                detail,
                is_error,
                refresh_vms,
            } => {
                if self.launch_notifications
                    && let Some(service) = &self.desktop
                {
                    service.notify(
                        format!("launch-{vm}"),
                        Notification {
                            title: title.clone(),
                            default_action: Some("show".into()),
                            buttons: vec![("Show library".into(), "library".into())],
                            ..Default::default()
                        },
                    );
                }
                if is_error {
                    self.launching_vms.remove(&vm);
                    self.launch_awaiting_scan.remove(&vm);
                    if self.active_vm_name() == Some(vm.as_str()) {
                        self.return_to_library(&mut cmds);
                    }
                } else {
                    self.launch_awaiting_scan.insert(vm);
                }
                if refresh_vms {
                    if let Some(ref scanner) = self.scanner {
                        scanner.request();
                    } else {
                        let vms = scan_vms(&self.layout);
                        self.apply_vm_list(vms, &mut cmds);
                    }
                }
                self.sync_serial_stream();
                self.push_toast(&title, detail.as_deref(), is_error, now);
            }
            GuiEvent::ActionCompleted {
                title,
                detail,
                is_error,
                refresh_vms,
                select_vm,
            } => {
                if let Some(name) = select_vm {
                    self.navigate_to_vm(name);
                }
                if refresh_vms {
                    if let Some(ref scanner) = self.scanner {
                        scanner.request();
                    } else {
                        let vms = scan_vms(&self.layout);
                        self.apply_vm_list(vms, &mut cmds);
                    }
                }
                self.sync_serial_stream();
                self.push_toast(&title, detail.as_deref(), is_error, now);
            }
        }
        cmds
    }

    fn navigate_to_vm(&mut self, name: String) {
        if self.nav.can_pop() {
            self.nav.replace_top(ViewPage::Vm(name));
        } else {
            self.nav.push(ViewPage::Vm(name));
        }
    }

    fn return_to_library(&mut self, cmds: &mut Vec<AppCommand<DesktopWindow, ()>>) {
        self.release_grab_if_active(cmds);
        if self.fullscreen {
            self.fullscreen = false;
            cmds.push(AppCommand::SetFullscreen(DesktopWindow, false));
        }
        self.active_menu = None;
        self.nav.pop_to_root();
        self.serial_open = false;
        self.serial_lines.clear();
        self.serial_connected = false;
        self.sync_serial_stream();
    }

    fn apply_vm_list(
        &mut self,
        vms: Vec<VmSnapshot>,
        cmds: &mut Vec<AppCommand<DesktopWindow, ()>>,
    ) {
        self.vms = vms;
        if self.suspend_requested
            && !self.suspend_pending
            && !self
                .vms
                .iter()
                .any(|v| matches!(v.status.state.as_str(), "running" | "paused"))
            && let Some(service) = &self.desktop
        {
            self.suspend_pending = true;
            service.inhibit_suspend("", None);
        }
        for done in self.launch_awaiting_scan.drain() {
            self.launching_vms.remove(&done);
        }
        self.launching_vms.retain(|name| {
            self.vms
                .iter()
                .any(|v| v.config.name == *name && v.status.state == "stopped")
        });
        if let ViewPage::Vm(name) = self.nav.current().clone()
            && !self.vms.iter().any(|v| v.config.name == name)
        {
            self.return_to_library(cmds);
        }
        if let Some(ref prefs) = self.prefs_dialog
            && !self.vms.iter().any(|v| v.config.name == prefs.vm)
        {
            self.prefs_dialog = None;
        }
        if self.vms.is_empty() {
            self.search_input.clear();
        }
    }

    fn sync_serial_stream(&mut self) {
        if !self.serial_open {
            self.serial_stream.stop();
            self.serial_connected = false;
            return;
        }
        if let (Some(vm), Some(tx)) = (
            self.active_vm_name().map(str::to_owned),
            self.events.clone(),
        ) {
            self.serial_stream.follow(&vm, &self.layout, tx);
        } else {
            self.serial_stream.stop();
            self.serial_connected = false;
        }
    }

    fn release_grab_if_active(&mut self, cmds: &mut Vec<AppCommand<DesktopWindow, ()>>) {
        if self.viewports.grabbed_vm.is_some() {
            self.viewports.release_grab();
            cmds.push(AppCommand::SetInputGrab(None));
        }
    }

    fn push_toast(&mut self, title: &str, detail: Option<&str>, is_error: bool, now: Instant) {
        let message = match detail {
            Some(d) if !d.is_empty() => format!("{title}: {d}"),
            _ => title.to_owned(),
        };
        let mut toast = Toast::new(message, now)
            .icon(if is_error {
                Icon::Error
            } else {
                Icon::CheckCircle
            })
            .tone(if is_error {
                StatusTone::Error
            } else {
                StatusTone::Accent
            });
        if is_error {
            toast = toast.timeout(ERROR_TOAST_TIMEOUT);
        }
        self.toasts.push(toast);
    }

    fn handle_picked_path(
        &mut self,
        purpose: FileDialogPurpose,
        path: PathBuf,
        now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, ()>> {
        match purpose {
            FileDialogPurpose::NewVmMedia => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.set_media_path(path);
                    if dialog.mode != CreationMode::LiveIso {
                        return vec![AppCommand::Focus(DesktopWindow, view::create_name_key())];
                    }
                }
                Vec::new()
            }
            FileDialogPurpose::InsertIso { vm } => {
                if let Some(tx) = self.events.clone() {
                    spawn_set_iso(vm, Some(path), self.layout.clone(), tx);
                }
                Vec::new()
            }
            FileDialogPurpose::AddSharedFolder { vm } => self.add_shared_folder(&vm, path, now),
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
        now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, ()>> {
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
            Ok(_) => {
                self.push_toast(
                    "Shared folder added",
                    Some("Applies on next boot if the VM is currently running."),
                    false,
                    now,
                );
            }
            Err(err) => {
                self.push_toast("Could not add shared folder", Some(&err), true, now);
            }
        }
        Vec::new()
    }

    fn open_file_picker(&mut self, purpose: FileDialogPurpose, mut request: FileDialogRequest) {
        let Some(tx) = self.events.clone() else {
            return;
        };
        request.parent_window.clone_from(&self.portal_parent);
        spawn_file_dialog(request, tx, move |result| GuiEvent::FileDialogResult {
            purpose,
            result,
        });
    }

    fn handle_dropped_paths(
        &mut self,
        paths: Vec<PathBuf>,
        now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, ()>> {
        let Some(path) = paths.into_iter().next() else {
            return Vec::new();
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let mode = match ext.as_deref() {
            Some("iso") => CreationMode::InstallFromIso,
            Some("img" | "raw") => CreationMode::BootDiskImage,
            _ => {
                self.push_toast(
                    "Unsupported file type",
                    Some("Drop an .iso, .img, or .raw file to create a VM."),
                    true,
                    now,
                );
                return Vec::new();
            }
        };
        self.active_menu = None;
        self.prefs_dialog = None;
        self.create_dialog = Some(CreateDialogState::new(mode, Some(path)));
        let mut cmds = vec![AppCommand::Focus(DesktopWindow, view::create_name_key())];
        self.release_grab_if_active(&mut cmds);
        cmds
    }
}

impl DesktopApp for CrucibleApp {
    type Message = Msg;
    type Timer = ();

    fn on_start(&mut self, _now: Instant) -> Vec<AppCommand<DesktopWindow, ()>> {
        vec![AppCommand::SetReduceMotion(self.theme.reduce_motion())]
    }

    fn on_portal_parent(&mut self, _: DesktopWindow, handle: String) {
        self.portal_parent = Some(handle);
    }

    fn window(&self) -> (WindowSpec, (u32, u32)) {
        (
            WindowSpec {
                title: "Crucible".into(),
                app_id: "io.github.siddhj2206.crucible".into(),
                min_size: Some((760, 520)),
            },
            (1160, 760),
        )
    }

    fn view(&self, ctx: &mut ViewContext<'_>) -> Element<Self::Message> {
        view::build_view(self, ctx)
    }

    fn update(
        &mut self,
        msg: Self::Message,
        now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        let mut cmds = vec![AppCommand::Redraw(DesktopWindow)];
        match msg {
            Msg::ToggleNotifications => {
                self.launch_notifications = !self.launch_notifications;
                if !self.launch_notifications
                    && let Some(service) = &self.desktop
                {
                    for vm in &self.launching_vms {
                        service.withdraw(format!("launch-{vm}"));
                    }
                }
            }
            Msg::RequestBackground => {
                if let Some(service) = &self.desktop
                    && self.background.is_none()
                {
                    self.background = Some(false);
                    service.request_background(
                        self.portal_parent.as_deref().unwrap_or_default(),
                        "Keep virtual machines running after closing Crucible",
                    );
                }
            }
            Msg::ToggleSuspend => {
                if let Some(service) = &self.desktop
                    && !self.suspend_pending
                {
                    self.suspend_pending = true;
                    service.inhibit_suspend(
                        self.portal_parent.as_deref().unwrap_or_default(),
                        (!self.suspend_requested)
                            .then_some("Keep the host awake while virtual machines run"),
                    );
                }
            }
            // ── Navigation & Library ────────────────────────────────────────
            Msg::GoLibrary => {
                self.return_to_library(&mut cmds);
            }
            Msg::FocusSearch => {
                cmds.push(AppCommand::Focus(DesktopWindow, view::library_search_key()))
            }
            Msg::OpenVm(vm) => {
                self.prefs_dialog = None;
                self.release_grab_if_active(&mut cmds);
                self.active_menu = None;
                self.navigate_to_vm(vm);
                self.serial_open = self.active_vm().is_some_and(|v| {
                    v.status.headless || (v.status.state == "running" && !v.status.embedded_display)
                });
                self.serial_lines.clear();
                self.serial_connected = false;
                self.sync_serial_stream();
            }
            Msg::ClearSearch => {
                self.search_input.clear();
                cmds.push(AppCommand::Focus(DesktopWindow, view::library_search_key()));
            }
            Msg::LibrarySearchInput(event) => match self.search_input.apply_key(&event) {
                Some(TextInputAction::Escape) => {
                    self.search_input.clear();
                }
                Some(TextInputAction::Copy(s) | TextInputAction::Cut(s)) => {
                    cmds.push(AppCommand::CopyClipboard(s));
                }
                Some(TextInputAction::RequestPaste) => {
                    cmds.push(AppCommand::RequestClipboardPaste(DesktopWindow));
                }
                Some(TextInputAction::Changed | TextInputAction::Submit) | None => {}
            },

            // ── Anchored menus ──────────────────────────────────────────────
            Msg::ToggleMenu(menu) => {
                if self.active_menu.as_ref() == Some(&menu) {
                    self.active_menu = None;
                } else {
                    self.release_grab_if_active(&mut cmds);
                    self.active_menu = Some(menu);
                }
            }
            Msg::CloseMenu => {
                self.active_menu = None;
            }

            // ── Machine properties ───────────────────────────────────────────
            Msg::OpenPrefs { vm, tab } => {
                self.release_grab_if_active(&mut cmds);
                self.active_menu = None;
                self.port_input.clear();
                self.port_input_error = None;
                self.prefs_dialog = Some(PrefsDialogState { vm, tab });
            }
            Msg::SetPrefsTab(tab) => {
                if let Some(prefs) = self.prefs_dialog.as_mut() {
                    prefs.tab = tab;
                    self.port_input_error = None;
                }
            }
            Msg::ClosePrefs => {
                self.prefs_dialog = None;
                self.port_input.clear();
                self.port_input_error = None;
            }

            // ── VM lifecycle ────────────────────────────────────────────────
            Msg::StartVm { vm, safe_2d } => {
                self.prefs_dialog = None;
                self.active_menu = None;
                let ephemeral = self
                    .vm_by_name(&vm)
                    .is_some_and(|v| self.ephemeral_enabled(v));
                if *self.nav.current() == ViewPage::Library {
                    self.navigate_to_vm(vm.clone());
                }
                let can_start = !self.launching_vms.contains(&vm)
                    && self
                        .vm_by_name(&vm)
                        .is_some_and(|v| v.status.state == "stopped");
                if can_start && let Some(tx) = self.events.clone() {
                    if self.launch_notifications
                        && let Some(service) = &self.desktop
                    {
                        service.notify(
                            format!("launch-{vm}"),
                            Notification {
                                title: format!("Starting {vm}"),
                                default_action: Some("show".into()),
                                ..Default::default()
                            },
                        );
                    }
                    self.launching_vms.insert(vm.clone());
                    spawn_launch_vm(vm.clone(), vm, ephemeral, safe_2d, tx);
                }
            }
            Msg::TogglePauseVm(vm) => {
                self.active_menu = None;
                let is_paused = self
                    .vm_by_name(&vm)
                    .is_some_and(|v| v.status.state == "paused");
                if let Some(tx) = self.events.clone() {
                    spawn_pause_resume(vm, !is_paused, self.layout.clone(), tx);
                }
            }
            Msg::SaveCheckpoint(vm) => {
                self.active_menu = None;
                let existing: HashSet<String> = self
                    .vm_by_name(&vm)
                    .map(|v| v.checkpoints.iter().map(|c| c.name.clone()).collect())
                    .unwrap_or_default();
                let mut idx = existing.len() + 1;
                let mut name = format!("cp-{idx}");
                while existing.contains(&name) {
                    idx += 1;
                    name = format!("cp-{idx}");
                }
                if let Some(tx) = self.events.clone() {
                    spawn_save_checkpoint(vm, name, self.layout.clone(), tx);
                }
            }
            Msg::RewindCheckpoint { vm, name } => {
                self.active_menu = None;
                self.pending_confirm = Some(PendingConfirm::RewindCheckpoint { vm, name });
            }
            Msg::DeleteCheckpoint { vm, name } => {
                self.active_menu = None;
                self.pending_confirm = Some(PendingConfirm::DeleteCheckpoint { vm, name });
            }
            Msg::SetInputPolicy { vm, policy } => {
                self.active_menu = None;
                if let Some(tx) = self.events.clone() {
                    spawn_set_input_policy(vm, policy, self.layout.clone(), tx);
                }
            }
            Msg::TakeScreenshot(vm) => {
                self.active_menu = None;
                if let Some(tx) = self.events.clone() {
                    spawn_take_screenshot(vm, self.layout.clone(), tx);
                }
            }
            Msg::ReleaseAgentInput(vm) => {
                self.active_menu = None;
                if let Some(tx) = self.events.clone() {
                    spawn_release_agent_input(vm, self.layout.clone(), tx);
                }
            }
            Msg::ShutdownVm(vm) => {
                self.active_menu = None;
                if let Some(tx) = self.events.clone() {
                    spawn_stop_vm(vm, false, self.layout.clone(), tx);
                }
            }
            Msg::ResetVm { vm, safe_2d } => {
                self.active_menu = None;
                self.pending_confirm = Some(PendingConfirm::Reset { vm, safe_2d });
            }
            Msg::RequestDiscardEphemeral { vm, safe_2d } => {
                self.active_menu = None;
                self.pending_confirm = Some(PendingConfirm::DiscardEphemeral { vm, safe_2d });
            }
            Msg::RequestDeleteVm(vm) => {
                self.active_menu = None;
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
                        PendingConfirm::Reset { vm, safe_2d } => {
                            spawn_reset_vm(vm, false, safe_2d, self.layout.clone(), tx)
                        }
                        PendingConfirm::DeleteCheckpoint { vm, name } => {
                            spawn_delete_checkpoint(vm, name, self.layout.clone(), tx)
                        }
                        PendingConfirm::DeleteVm(vm) => {
                            if self.prefs_dialog.as_ref().is_some_and(|p| p.vm == vm) {
                                self.prefs_dialog = None;
                            }
                            if self.active_vm_name() == Some(vm.as_str()) {
                                self.return_to_library(&mut cmds);
                            }
                            spawn_delete_vm(vm, self.layout.clone(), tx);
                        }
                        PendingConfirm::DiscardEphemeral { vm, safe_2d } => {
                            spawn_reset_vm(vm, true, safe_2d, self.layout.clone(), tx);
                        }
                        PendingConfirm::RewindCheckpoint { vm, name } => {
                            spawn_rewind_checkpoint(vm, name, self.layout.clone(), tx);
                        }
                    }
                }
            }

            // ── Hardware & Media settings ───────────────────────────────────
            Msg::SetVmVcpus { vm, vcpus } => {
                let clamped = vcpus.clamp(MIN_VCPUS, MAX_VCPUS);
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.vcpus = clamped;
                    Ok(())
                }) {
                    self.push_toast("Failed to update vCPUs", Some(&err), true, now);
                }
            }
            Msg::SetVmMemory { vm, memory_mib } => {
                let gib = (memory_mib / 1024).clamp(MIN_MEMORY_GIB, MAX_MEMORY_GIB);
                let clamped_mib = gib * 1024;
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.memory_mib = clamped_mib;
                    Ok(())
                }) {
                    self.push_toast("Failed to update memory", Some(&err), true, now);
                }
            }
            Msg::SetGraphicsMode { vm, mode } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.graphics = mode;
                    Ok(())
                }) {
                    self.push_toast("Failed to update graphics", Some(&err), true, now);
                }
            }
            Msg::SetSecureBoot { vm, mode } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.secure_boot = mode;
                    Ok(())
                }) {
                    self.push_toast("Failed to update Secure Boot", Some(&err), true, now);
                }
            }
            Msg::SetTpm { vm, mode } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.tpm = mode;
                    Ok(())
                }) {
                    self.push_toast("Failed to update TPM 2.0", Some(&err), true, now);
                }
            }
            Msg::ToggleEphemeralPref(vm) => {
                let current = self.ephemeral_prefs.get(&vm).copied().unwrap_or(true);
                self.ephemeral_prefs.insert(vm, !current);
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

            // ── 3 instant creation flows ────────────────────────────────────
            Msg::OpenCreateDialog(mode) => {
                self.active_menu = None;
                self.prefs_dialog = None;
                self.create_dialog = Some(CreateDialogState::new(mode, None));
                cmds.push(AppCommand::Focus(
                    DesktopWindow,
                    triton_engine::NodeKey::named("create-pick-media"),
                ));
            }
            Msg::CloseCreateDialog => {
                self.create_dialog = None;
            }
            Msg::CreateSetMode(mode) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    if dialog.mode == mode {
                        return cmds;
                    }
                    if mode == CreationMode::BootDiskImage
                        || dialog.mode == CreationMode::BootDiskImage
                    {
                        *dialog = CreateDialogState::new(mode, None);
                    }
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
                        Some(TextInputAction::Copy(s) | TextInputAction::Cut(s)) => {
                            cmds.push(AppCommand::CopyClipboard(s));
                        }
                        Some(TextInputAction::RequestPaste) => {
                            cmds.push(AppCommand::RequestClipboardPaste(DesktopWindow));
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
                            .filter(FileFilter::new("Disk images", ["*.img", "*.raw"]))
                    }
                };
                self.open_file_picker(FileDialogPurpose::NewVmMedia, req);
            }
            Msg::CreateSetVcpus(vcpus) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.vcpus = vcpus.clamp(MIN_VCPUS, MAX_VCPUS);
                }
            }
            Msg::CreateSetMemory(memory_mib) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    let gib = (memory_mib / 1024).clamp(MIN_MEMORY_GIB, MAX_MEMORY_GIB);
                    dialog.memory_mib = gib * 1024;
                }
            }
            Msg::CreateSetDiskGib(disk_gib) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.disk_gib = disk_gib.clamp(MIN_DISK_GIB, MAX_DISK_GIB);
                }
            }
            Msg::CreateSetSecureBoot(mode) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.secure_boot = mode;
                }
            }
            Msg::CreateSetTpm(mode) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    dialog.tpm = mode;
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
                    self.push_toast("Failed to update folder", Some(&err), true, now);
                }
            }
            Msg::RemoveSharedFolder { vm, tag } => {
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.shared_folders.retain(|f| f.tag != tag);
                    Ok(())
                }) {
                    self.push_toast("Failed to remove folder", Some(&err), true, now);
                }
            }
            Msg::CopyMountCommand { tag, readonly } => {
                let opts = if readonly { "-o ro " } else { "" };
                let cmd = format!(
                    "sudo mkdir -p /mnt/{tag} && sudo mount -t virtiofs {opts}{tag} /mnt/{tag}"
                );
                cmds.push(AppCommand::CopyClipboard(cmd.clone()));
                self.push_toast(&format!("Copied mount command for {tag}"), None, false, now);
            }
            Msg::MountSharedFolderGuestd { vm, tag, readonly } => {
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
                    self.push_toast("Failed to update network", Some(&err), true, now);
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
                    self.push_toast("Failed to update SSH forward", Some(&err), true, now);
                }
            }
            Msg::CopySshCommand(host_port) => {
                let cmd = format!("ssh -p {host_port} localhost");
                cmds.push(AppCommand::CopyClipboard(cmd));
                self.push_toast("Copied SSH command", None, false, now);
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
                    if let Some(vm) = self.prefs_dialog.as_ref().map(|p| p.vm.clone()) {
                        cmds.extend(self.add_port_forward_from_input(&vm));
                    }
                }
                Some(TextInputAction::Copy(s) | TextInputAction::Cut(s)) => {
                    cmds.push(AppCommand::CopyClipboard(s));
                }
                Some(TextInputAction::RequestPaste) => {
                    cmds.push(AppCommand::RequestClipboardPaste(DesktopWindow));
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
                    self.push_toast("Failed to remove port forward", Some(&err), true, now);
                }
            }

            // ── Serial console drawer ───────────────────────────────────────
            Msg::ResizeSerial(height) => self.serial_height = height,
            Msg::ToggleSerialDrawer => {
                self.active_menu = None;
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
                self.push_toast("Copied serial console log", None, false, now);
            }

            // ── Embedded viewport & display controls ────────────────────────
            Msg::ToggleAutoResize => {
                let next = !self.viewports.auto_resize;
                let vm = self.active_vm_name().map(str::to_owned);
                self.viewports.set_auto_resize(vm.as_deref(), next);
            }
            Msg::SetScaleMode(mode) => {
                self.viewports.scale_mode = mode;
            }
            Msg::ToggleFullscreen => {
                self.active_menu = None;
                self.fullscreen = !self.fullscreen;
                cmds.push(AppCommand::SetFullscreen(DesktopWindow, self.fullscreen));
                if self.fullscreen
                    && let Some(vm) = self.active_vm()
                    && (vm.status.state == "running" || vm.status.state == "paused")
                    && !vm.status.headless
                    && vm.status.embedded_display
                {
                    let name = vm.config.name.clone();
                    self.viewports.start_grab(name, false);
                    cmds.push(AppCommand::SetInputGrab(Some((
                        DesktopWindow,
                        InputGrab {
                            lock_pointer: false,
                            inhibit_shortcuts: true,
                        },
                    ))));
                }
            }
            Msg::SetFixedResolution(w, h) => {
                self.active_menu = None;
                if let Some(vm) = self.active_vm_name().map(str::to_owned) {
                    self.viewports.set_fixed_resolution(&vm, w, h);
                }
            }
            Msg::SendKeyChord(preset) => {
                self.active_menu = None;
                if let Some(vm) = self.active_vm_name() {
                    self.viewports.send_key_chord(vm, preset.evdev_codes());
                    self.push_toast(&format!("Sent {}", preset.label()), None, false, now);
                }
            }
            Msg::GrabViewport { vm, lock_pointer } => {
                self.active_menu = None;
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
                self.active_menu = None;
                self.viewports.release_grab();
                cmds.push(AppCommand::SetInputGrab(None));
            }
            Msg::ViewportDrag { vm, event } => {
                self.active_menu = None;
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

            // ── Toast ───────────────────────────────────────────────────────
            Msg::DismissToast => {
                self.toasts.dismiss_current_at(now);
            }
        }
        cmds
    }

    fn on_raw_input(
        &mut self,
        event: RawInputEvent,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        let active_vm = match self.nav.current() {
            _ if self.create_dialog.is_some() || self.prefs_dialog.is_some() => None,
            ViewPage::Vm(name) => Some(name.as_str()),
            ViewPage::Library => None,
        };
        let released = self.viewports.handle_raw_input(event, active_vm);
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
        self.viewports.remove_images(images);
    }

    fn sync_frame_images(&mut self, images: &mut ImageStore) {
        self.viewports.sync_images(images);
    }

    fn on_file_drop(
        &mut self,
        event: FileDropEvent,
        now: Instant,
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
                cmds.extend(self.handle_dropped_paths(paths, now));
            }
        }
        cmds
    }

    fn on_layout(&mut self, frame: &BuiltFrame<Self::Message>, scale: f32, _now: Instant) {
        if let Some(vm_name) = self.active_vm_name().map(str::to_owned)
            && let Some(rect) = frame.rect_of(view::viewport_surface_key(&vm_name))
        {
            self.viewports.update_viewport_layout(&vm_name, rect, scale);
        }
    }
}

impl CrucibleApp {
    fn submit_create_dialog(&mut self) -> Vec<AppCommand<DesktopWindow, ()>> {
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
        if dialog.mode != CreationMode::LiveIso
            && self.layout.vm_paths(&name).is_ok_and(|p| p.dir().exists())
        {
            dialog.name_error = Some("Name already in use. Choose another name.".into());
            return Vec::new();
        }
        let Some(media_path) = dialog.media_path.clone() else {
            dialog.name_error = Some("Choose an ISO or disk image first.".into());
            return Vec::new();
        };

        let vcpus = dialog.vcpus.clamp(MIN_VCPUS, MAX_VCPUS);
        let mem_gib = (dialog.memory_mib / 1024).clamp(MIN_MEMORY_GIB, MAX_MEMORY_GIB);
        let disk_gib = dialog.disk_gib.clamp(MIN_DISK_GIB, MAX_DISK_GIB);

        let params = CreateVmParams {
            name: if name.is_empty() {
                derive_vm_name(&media_path)
            } else {
                name
            },
            mode: dialog.mode,
            media_path,
            vcpus,
            memory_mib: mem_gib * 1024,
            disk_gib,
            secure_boot: dialog.secure_boot,
            tpm: dialog.tpm,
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

    fn add_port_forward_from_input(&mut self, vm: &str) -> Vec<AppCommand<DesktopWindow, ()>> {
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
