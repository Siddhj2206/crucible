//! Crucible desktop application state, message handling, and `DesktopApp` impl.
//!
//! Structured around a clean two-page navigation model inspired by modern
//! Libadwaita GNOME Boxes and UTM:
//! - [`ViewPage::Library`]: calm VM collection overview (Grid or List) with live
//!   zero-copy GPU thumbnails, instant search, and `+ New` / drag-and-drop creation.
//! - [`ViewPage::Vm`]: full-window, edge-to-edge VM display workspace with a
//!   minimal top header bar, anchored popover menus (Display/Resize, Send Keys,
//!   Power), collapsible serial console drawer, and modal Preferences sheet.

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crucible_core::{
    CreationMode, DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, GraphicsMode, PortForward, PortProtocol,
    SharedFolder, StorageLayout, VmConfig, validate_vm_name,
};
use triton_design::motion::Motion;
use triton_engine::anim::PresenceTrack;
use triton_engine::{
    AppCommand, BuiltFrame, DesktopApp, DesktopWindow, DragEvent, DragPhase, Element, EventSender,
    FileDialogRequest, FileDropEvent, FileFilter, ImageStore, InputEvent, InputGrab, NodeKey,
    PointerButton, PortalError, RawInputEvent, Rect, ViewContext, WindowSpec, spawn_file_dialog,
};
use triton_kit::{ConsoleLine, ConsoleView, TextInputAction, TextInputState, Theme};

use super::view;
use super::viewport::{DisplayScaleMode, ViewportManager};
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
    /// Dwell delay before revealing the fullscreen top bar (300 ms, matching Triton bar).
    FullscreenBarReveal,
    /// Grace delay before retracting the fullscreen top bar (250 ms, matching Triton bar).
    FullscreenBarHide,
}

/// Fullscreen top-bar hover dwell before revealing (matches Triton's `BAR_REVEAL_DELAY_FULLSCREEN`).
const FULLSCREEN_BAR_REVEAL_DELAY: Duration = Duration::from_millis(300);
/// Fullscreen top-bar leave grace before retracting (matches Triton's `BAR_HIDE_DELAY`).
const FULLSCREEN_BAR_HIDE_DELAY: Duration = Duration::from_millis(250);

/// Top-level navigation page (two-page Libadwaita Boxes pattern).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ViewPage {
    /// Collection overview of all configured VMs.
    #[default]
    Library,
    /// Edge-to-edge display workspace for the named VM.
    Vm(String),
}

/// Layout mode for the Library collection view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryLayout {
    /// 16:10 preview card grid (GNOME Boxes default).
    #[default]
    Grid,
    /// Compact single-column list.
    List,
}

/// Active tab inside the Libadwaita-style VM Preferences modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefsTab {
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

/// Modal VM Preferences sheet state (accessible from Library cards or VM header).
#[derive(Debug, Clone)]
pub struct PrefsDialogState {
    pub vm: String,
    pub tab: PrefsTab,
    pub vcpus_input: TextInputState,
    pub memory_gib_input: TextInputState,
}

/// Anchored header/card popover menu currently open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveMenu {
    /// Display scaling, auto-resize to window, resolution presets, pointer lock.
    Display,
    /// Send host-intercepted key chords (`Ctrl+Alt+Del`, `Ctrl+Alt+F1..F7`, `Super`).
    SendKeys,
    /// VM power & lifecycle actions (Pause, Shut Down, Reset, Restart Fresh, Safe 2D).
    Power,
    /// Overflow actions (`⋯`) for a VM card/row in the Library view.
    CardActions(String),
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
    /// Stop and discard a running ephemeral session (fresh restart or Safe 2D reboot).
    DiscardEphemeral { vm: String, safe_2d: bool },
}

/// Active toast notification banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastNotice {
    pub title: String,
    pub body: Option<String>,
    pub is_error: bool,
}

/// State of the "New Virtual Machine" modal creation assistant (3 instant flows).
#[derive(Debug, Clone)]
pub struct CreateDialogState {
    pub mode: CreationMode,
    pub name: TextInputState,
    pub name_error: Option<String>,
    pub media_path: Option<PathBuf>,
    pub vcpus: u32,
    pub vcpus_input: TextInputState,
    pub memory_mib: u64,
    pub memory_gib_input: TextInputState,
    pub disk_gib: u64,
    pub disk_gib_input: TextInputState,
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
        let disk_gib = 32;
        Self {
            mode,
            name: TextInputState::new(derived_name),
            name_error: None,
            media_path,
            vcpus: DEFAULT_VCPUS,
            vcpus_input: TextInputState::new(DEFAULT_VCPUS.to_string()),
            memory_mib: mem_gib * 1024,
            memory_gib_input: TextInputState::new(mem_gib.to_string()),
            disk_gib,
            disk_gib_input: TextInputState::new(disk_gib.to_string()),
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
    // ── Navigation & Library overview ───────────────────────────────────────
    GoLibrary,
    /// Open a VM in the Display view. If `auto_start` is true and the VM is
    /// stopped, starts it immediately (GNOME Boxes click-to-run flow).
    OpenVm {
        vm: String,
        auto_start: bool,
    },
    ToggleLibraryLayout,
    ToggleLibrarySearch,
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
    RequestDeleteVm(String),
    CancelConfirm,
    ConfirmPending,

    // ── VM hardware & media settings (Preferences) ──────────────────────────
    SetVmVcpus {
        vm: String,
        vcpus: u32,
    },
    PrefsVcpusInput(InputEvent),
    SetVmMemory {
        vm: String,
        memory_mib: u64,
    },
    PrefsMemoryInput(InputEvent),
    SetGraphicsMode {
        vm: String,
        mode: GraphicsMode,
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
    CreateVcpusInput(InputEvent),
    CreateSetMemory(u64),
    CreateMemoryInput(InputEvent),
    CreateSetDiskGib(u64),
    CreateDiskInput(InputEvent),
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
    MountSharedFolderQga {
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
    ClearSerialLog,
    CopySerialLog,

    // ── Embedded zero-copy VM viewport & display controls ───────────────────
    ToggleAutoResize,
    SetScaleMode(DisplayScaleMode),
    ToggleFullscreen,
    SetFullscreenBarRevealed(bool),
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
    pub theme: Theme,
    pub layout: StorageLayout,
    pub vms: Vec<VmSnapshot>,

    /// Active page (`Library` overview vs edge-to-edge `Vm` display).
    pub page: ViewPage,
    /// Card Grid vs Compact List in Library view.
    pub library_layout: LibraryLayout,
    /// Library filter bar state.
    pub search_open: bool,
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

    // Modals, sheets & anchored menus
    pub active_menu: Option<ActiveMenu>,
    pub menu_trigger_rects: HashMap<NodeKey, Rect>,
    pub window_size: (f32, f32),
    pub fullscreen: bool,
    pub fullscreen_bar_revealed: bool,
    fullscreen_bar_hovered: bool,
    pub fullscreen_bar_anim: PresenceTrack,
    pub prefs_dialog: Option<PrefsDialogState>,
    pub create_dialog: Option<CreateDialogState>,
    pub pending_confirm: Option<PendingConfirm>,
    pub drop_hover: bool,
    pub toast: Option<ToastNotice>,

    // Inline port-forward input inside Preferences -> Network
    pub port_input: TextInputState,
    pub port_input_error: Option<String>,

    // Serial console bottom drawer state (in VM Display view)
    pub serial_open: bool,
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
        let theme = Theme::load_system();
        let vms = scan_vms(&layout);

        let mut viewports = ViewportManager::new();
        viewports.sync_running_vms(&vms, &layout, events.as_ref());

        Self {
            theme,
            layout,
            vms,
            page: ViewPage::Library,
            library_layout: LibraryLayout::Grid,
            search_open: false,
            search_input: TextInputState::default(),
            ephemeral_prefs: HashMap::new(),
            launching_vms: HashSet::new(),
            launch_awaiting_scan: HashSet::new(),
            active_menu: None,
            menu_trigger_rects: HashMap::new(),
            window_size: (1160.0, 760.0),
            fullscreen: false,
            fullscreen_bar_revealed: false,
            fullscreen_bar_hovered: false,
            fullscreen_bar_anim: PresenceTrack::new(false, Motion::ENTER, Instant::now()),
            prefs_dialog: None,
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
            events,
            scanner,
            serial_stream: SerialStreamHandle::default(),
        }
    }

    /// Name of the VM currently open in [`ViewPage::Vm`], if any.
    pub fn active_vm_name(&self) -> Option<&str> {
        match &self.page {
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
    ) -> Vec<AppCommand<DesktopWindow, GuiTimer>> {
        let mut cmds = vec![AppCommand::Redraw(DesktopWindow)];
        match event {
            GuiEvent::VmsReloaded(vms) => {
                self.apply_vm_list(vms, now, &mut cmds);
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
            GuiEvent::LaunchCompleted {
                vm,
                title,
                detail,
                is_error,
                refresh_vms,
            } => {
                if is_error {
                    self.launching_vms.remove(&vm);
                    self.launch_awaiting_scan.remove(&vm);
                } else {
                    self.launch_awaiting_scan.insert(vm);
                }
                if refresh_vms {
                    if let Some(ref scanner) = self.scanner {
                        scanner.request();
                    } else {
                        let vms = scan_vms(&self.layout);
                        self.apply_vm_list(vms, now, &mut cmds);
                    }
                }
                self.sync_serial_stream();
                cmds.extend(self.show_toast(title, detail, is_error));
            }
            GuiEvent::ActionCompleted {
                title,
                detail,
                is_error,
                refresh_vms,
                select_vm,
            } => {
                if let Some(name) = select_vm {
                    self.page = ViewPage::Vm(name);
                }
                if refresh_vms {
                    if let Some(ref scanner) = self.scanner {
                        scanner.request();
                    } else {
                        let vms = scan_vms(&self.layout);
                        self.apply_vm_list(vms, now, &mut cmds);
                    }
                }
                self.sync_serial_stream();
                cmds.extend(self.show_toast(title, detail, is_error));
            }
        }
        cmds
    }

    fn return_to_library(
        &mut self,
        now: Instant,
        cmds: &mut Vec<AppCommand<DesktopWindow, GuiTimer>>,
    ) {
        self.release_grab_if_active(cmds);
        if self.fullscreen {
            self.fullscreen = false;
            self.fullscreen_bar_revealed = false;
            self.fullscreen_bar_hovered = false;
            self.fullscreen_bar_anim.snap(false, now);
            cmds.push(AppCommand::CancelTimer(GuiTimer::FullscreenBarReveal));
            cmds.push(AppCommand::CancelTimer(GuiTimer::FullscreenBarHide));
            cmds.push(AppCommand::SetFullscreen(DesktopWindow, false));
        }
        self.active_menu = None;
        self.page = ViewPage::Library;
        self.serial_open = false;
        self.serial_lines.clear();
        self.serial_connected = false;
        self.sync_serial_stream();
    }

    fn reconcile_fullscreen_bar_hide(
        &mut self,
        cmds: &mut Vec<AppCommand<DesktopWindow, GuiTimer>>,
    ) {
        if self.fullscreen
            && self.fullscreen_bar_revealed
            && !self.fullscreen_bar_hovered
            && self.active_menu.is_none()
            && self.prefs_dialog.is_none()
        {
            cmds.push(AppCommand::ScheduleTimer {
                tag: GuiTimer::FullscreenBarHide,
                delay: FULLSCREEN_BAR_HIDE_DELAY,
            });
        }
    }

    fn apply_vm_list(
        &mut self,
        vms: Vec<VmSnapshot>,
        now: Instant,
        cmds: &mut Vec<AppCommand<DesktopWindow, GuiTimer>>,
    ) {
        self.vms = vms;
        // Clear any VM whose launch finished and has now been observed by a
        // post-completion scan (even if the guest exited immediately), as well
        // as any VM the scanner already sees as no longer stopped.
        for done in self.launch_awaiting_scan.drain() {
            self.launching_vms.remove(&done);
        }
        self.launching_vms.retain(|name| {
            self.vms
                .iter()
                .any(|v| v.config.name == *name && v.status.state == "stopped")
        });
        // If the VM open in Display view or Preferences was deleted, return to Library.
        if let ViewPage::Vm(ref name) = self.page
            && !self.vms.iter().any(|v| v.config.name == *name)
        {
            self.return_to_library(now, cmds);
        }
        if let Some(ref prefs) = self.prefs_dialog
            && !self.vms.iter().any(|v| v.config.name == prefs.vm)
        {
            self.prefs_dialog = None;
        }
        if let Some(ActiveMenu::CardActions(ref name)) = self.active_menu
            && !self.vms.iter().any(|v| v.config.name == *name)
        {
            self.active_menu = None;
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

    fn release_grab_if_active(&mut self, cmds: &mut Vec<AppCommand<DesktopWindow, GuiTimer>>) {
        if self.viewports.grabbed_vm.is_some() {
            self.viewports.release_grab();
            cmds.push(AppCommand::SetInputGrab(None));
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
        self.active_menu = None;
        self.prefs_dialog = None;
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
            // ── Navigation & Library ────────────────────────────────────────
            Msg::GoLibrary => {
                self.return_to_library(now, &mut cmds);
            }
            Msg::OpenVm { vm, auto_start } => {
                self.release_grab_if_active(&mut cmds);
                self.active_menu = None;
                let should_start = auto_start
                    && !self.launching_vms.contains(&vm)
                    && self
                        .vm_by_name(&vm)
                        .is_some_and(|s| s.status.state == "stopped");
                let ephemeral = self
                    .vm_by_name(&vm)
                    .is_some_and(|s| self.ephemeral_enabled(s));
                self.page = ViewPage::Vm(vm.clone());
                self.serial_lines.clear();
                self.serial_connected = false;
                self.sync_serial_stream();
                if should_start && let Some(tx) = self.events.clone() {
                    self.launching_vms.insert(vm.clone());
                    spawn_launch_vm(vm.clone(), vm, ephemeral, false, tx);
                }
            }
            Msg::ToggleLibraryLayout => {
                self.active_menu = None;
                self.library_layout = match self.library_layout {
                    LibraryLayout::Grid => LibraryLayout::List,
                    LibraryLayout::List => LibraryLayout::Grid,
                };
            }
            Msg::ToggleLibrarySearch => {
                self.active_menu = None;
                self.search_open = !self.search_open;
                if self.search_open {
                    cmds.push(AppCommand::Focus(DesktopWindow, view::library_search_key()));
                } else {
                    self.search_input.clear();
                }
            }
            Msg::LibrarySearchInput(event) => match self.search_input.apply_key(&event) {
                Some(TextInputAction::Escape) => {
                    self.search_input.clear();
                    self.search_open = false;
                }
                Some(TextInputAction::Changed | TextInputAction::Submit) | None => {}
            },

            // ── Anchored menus ──────────────────────────────────────────────
            Msg::ToggleMenu(menu) => {
                if self.active_menu.as_ref() == Some(&menu) {
                    self.active_menu = None;
                    self.reconcile_fullscreen_bar_hide(&mut cmds);
                } else {
                    self.release_grab_if_active(&mut cmds);
                    self.active_menu = Some(menu);
                }
            }
            Msg::CloseMenu => {
                self.active_menu = None;
                self.reconcile_fullscreen_bar_hide(&mut cmds);
            }

            // ── Preferences modal ───────────────────────────────────────────
            Msg::OpenPrefs { vm, tab } => {
                self.release_grab_if_active(&mut cmds);
                self.active_menu = None;
                self.port_input.clear();
                self.port_input_error = None;
                let (vcpus, mem_gib) = self
                    .vm_by_name(&vm)
                    .map(|snap| {
                        (
                            snap.config.vcpus,
                            (snap.config.memory_mib / 1024).max(MIN_MEMORY_GIB),
                        )
                    })
                    .unwrap_or((DEFAULT_VCPUS, (DEFAULT_MEMORY_MIB / 1024).max(1)));
                self.prefs_dialog = Some(PrefsDialogState {
                    vm,
                    tab,
                    vcpus_input: TextInputState::new(vcpus.to_string()),
                    memory_gib_input: TextInputState::new(mem_gib.to_string()),
                });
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
                self.reconcile_fullscreen_bar_hide(&mut cmds);
            }

            // ── VM lifecycle ────────────────────────────────────────────────
            Msg::StartVm { vm, safe_2d } => {
                self.active_menu = None;
                let ephemeral = self
                    .vm_by_name(&vm)
                    .is_some_and(|v| self.ephemeral_enabled(v));
                if self.page == ViewPage::Library {
                    self.page = ViewPage::Vm(vm.clone());
                }
                let can_start = !self.launching_vms.contains(&vm)
                    && self
                        .vm_by_name(&vm)
                        .is_some_and(|v| v.status.state == "stopped");
                if can_start && let Some(tx) = self.events.clone() {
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
            Msg::ShutdownVm(vm) => {
                self.active_menu = None;
                if let Some(tx) = self.events.clone() {
                    spawn_stop_vm(vm, false, self.layout.clone(), tx);
                }
            }
            Msg::ResetVm {
                vm,
                recreate_ephemeral,
                safe_2d,
            } => {
                self.active_menu = None;
                if let Some(tx) = self.events.clone() {
                    spawn_reset_vm(vm, recreate_ephemeral, safe_2d, self.layout.clone(), tx);
                }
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
                        PendingConfirm::DeleteVm(vm) => {
                            if self.prefs_dialog.as_ref().is_some_and(|p| p.vm == vm) {
                                self.prefs_dialog = None;
                            }
                            if self.active_vm_name() == Some(vm.as_str()) {
                                self.return_to_library(now, &mut cmds);
                            }
                            spawn_delete_vm(vm, self.layout.clone(), tx);
                        }
                        PendingConfirm::DiscardEphemeral { vm, safe_2d } => {
                            spawn_reset_vm(vm, true, safe_2d, self.layout.clone(), tx);
                        }
                    }
                }
            }

            // ── Hardware & Media settings ───────────────────────────────────
            Msg::SetVmVcpus { vm, vcpus } => {
                let clamped = vcpus.clamp(MIN_VCPUS, MAX_VCPUS);
                if let Some(prefs) = self.prefs_dialog.as_mut()
                    && prefs.vm == vm
                {
                    prefs.vcpus_input = TextInputState::new(clamped.to_string());
                }
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.vcpus = clamped;
                    Ok(())
                }) {
                    cmds.extend(self.show_toast("Failed to update vCPUs".into(), Some(err), true));
                }
            }
            Msg::PrefsVcpusInput(event) => {
                let parsed = self.prefs_dialog.as_mut().and_then(|prefs| {
                    apply_numeric_input(&mut prefs.vcpus_input, &event, MIN_VCPUS, MAX_VCPUS)
                        .map(|n| (prefs.vm.clone(), n))
                });
                if let Some((vm, vcpus)) = parsed
                    && let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                        cfg.vcpus = vcpus;
                        Ok(())
                    })
                {
                    cmds.extend(self.show_toast("Failed to update vCPUs".into(), Some(err), true));
                }
            }
            Msg::SetVmMemory { vm, memory_mib } => {
                let gib = (memory_mib / 1024).clamp(MIN_MEMORY_GIB, MAX_MEMORY_GIB);
                let clamped_mib = gib * 1024;
                if let Some(prefs) = self.prefs_dialog.as_mut()
                    && prefs.vm == vm
                {
                    prefs.memory_gib_input = TextInputState::new(gib.to_string());
                }
                if let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                    cfg.memory_mib = clamped_mib;
                    Ok(())
                }) {
                    cmds.extend(self.show_toast("Failed to update memory".into(), Some(err), true));
                }
            }
            Msg::PrefsMemoryInput(event) => {
                let parsed = self.prefs_dialog.as_mut().and_then(|prefs| {
                    apply_numeric_input(
                        &mut prefs.memory_gib_input,
                        &event,
                        MIN_MEMORY_GIB,
                        MAX_MEMORY_GIB,
                    )
                    .map(|gib| (prefs.vm.clone(), gib * 1024))
                });
                if let Some((vm, memory_mib)) = parsed
                    && let Err(err) = self.mutate_vm_config(&vm, |cfg| {
                        cfg.memory_mib = memory_mib;
                        Ok(())
                    })
                {
                    cmds.extend(self.show_toast("Failed to update memory".into(), Some(err), true));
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
                    let clamped = vcpus.clamp(MIN_VCPUS, MAX_VCPUS);
                    dialog.vcpus = clamped;
                    dialog.vcpus_input = TextInputState::new(clamped.to_string());
                }
            }
            Msg::CreateVcpusInput(event) => {
                if let Some(dialog) = self.create_dialog.as_mut()
                    && let Some(vcpus) =
                        apply_numeric_input(&mut dialog.vcpus_input, &event, MIN_VCPUS, MAX_VCPUS)
                {
                    dialog.vcpus = vcpus;
                    dialog.name_error = None;
                }
            }
            Msg::CreateSetMemory(memory_mib) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    let gib = (memory_mib / 1024).clamp(MIN_MEMORY_GIB, MAX_MEMORY_GIB);
                    dialog.memory_mib = gib * 1024;
                    dialog.memory_gib_input = TextInputState::new(gib.to_string());
                }
            }
            Msg::CreateMemoryInput(event) => {
                if let Some(dialog) = self.create_dialog.as_mut()
                    && let Some(gib) = apply_numeric_input(
                        &mut dialog.memory_gib_input,
                        &event,
                        MIN_MEMORY_GIB,
                        MAX_MEMORY_GIB,
                    )
                {
                    dialog.memory_mib = gib * 1024;
                    dialog.name_error = None;
                }
            }
            Msg::CreateSetDiskGib(disk_gib) => {
                if let Some(dialog) = self.create_dialog.as_mut() {
                    let clamped = disk_gib.clamp(MIN_DISK_GIB, MAX_DISK_GIB);
                    dialog.disk_gib = clamped;
                    dialog.disk_gib_input = TextInputState::new(clamped.to_string());
                }
            }
            Msg::CreateDiskInput(event) => {
                if let Some(dialog) = self.create_dialog.as_mut()
                    && let Some(disk_gib) = apply_numeric_input(
                        &mut dialog.disk_gib_input,
                        &event,
                        MIN_DISK_GIB,
                        MAX_DISK_GIB,
                    )
                {
                    dialog.disk_gib = disk_gib;
                    dialog.name_error = None;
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
                    if let Some(vm) = self.prefs_dialog.as_ref().map(|p| p.vm.clone()) {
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
                cmds.extend(self.show_toast("Copied serial console log".into(), None, false));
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
                self.fullscreen_bar_revealed = false;
                self.fullscreen_bar_hovered = false;
                self.fullscreen_bar_anim.snap(false, now);
                cmds.push(AppCommand::CancelTimer(GuiTimer::FullscreenBarReveal));
                cmds.push(AppCommand::CancelTimer(GuiTimer::FullscreenBarHide));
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
            Msg::SetFullscreenBarRevealed(entered) => {
                self.fullscreen_bar_hovered = entered;
                if !self.fullscreen {
                    return cmds;
                }
                if entered {
                    cmds.push(AppCommand::CancelTimer(GuiTimer::FullscreenBarHide));
                    if self.fullscreen_bar_revealed {
                        self.fullscreen_bar_anim.set_visible(true, now);
                    } else {
                        cmds.push(AppCommand::ScheduleTimer {
                            tag: GuiTimer::FullscreenBarReveal,
                            delay: FULLSCREEN_BAR_REVEAL_DELAY,
                        });
                    }
                } else {
                    cmds.push(AppCommand::CancelTimer(GuiTimer::FullscreenBarReveal));
                    self.reconcile_fullscreen_bar_hide(&mut cmds);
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
                    cmds.extend(self.show_toast(format!("Sent {}", preset.label()), None, false));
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
                self.toast = None;
                cmds.push(AppCommand::CancelTimer(GuiTimer::ToastDismiss));
            }
        }
        cmds
    }

    fn on_timer(
        &mut self,
        tag: Self::Timer,
        now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        match tag {
            GuiTimer::ToastDismiss => {
                self.toast = None;
                vec![AppCommand::Redraw(DesktopWindow)]
            }
            GuiTimer::FullscreenBarReveal => {
                if self.fullscreen {
                    self.fullscreen_bar_revealed = true;
                    self.fullscreen_bar_anim.set_visible(true, now);
                }
                vec![AppCommand::Redraw(DesktopWindow)]
            }
            GuiTimer::FullscreenBarHide => {
                if self.fullscreen && self.active_menu.is_none() && self.prefs_dialog.is_none() {
                    self.fullscreen_bar_revealed = false;
                    self.fullscreen_bar_anim.set_visible(false, now);
                }
                vec![AppCommand::Redraw(DesktopWindow)]
            }
        }
    }

    fn is_animating(&self, now: Instant) -> bool {
        self.fullscreen && !self.fullscreen_bar_anim.is_settled(now)
    }

    fn on_raw_input(
        &mut self,
        event: RawInputEvent,
        _now: Instant,
    ) -> Vec<AppCommand<DesktopWindow, Self::Timer>> {
        let active_vm = match &self.page {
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
        if frame.content_size.0 > 0.0 && frame.content_size.1 > 0.0 {
            self.window_size = frame.content_size;
        }

        // Cache trigger rectangles so anchored popover menus align cleanly.
        self.menu_trigger_rects.clear();
        for key in [
            view::display_menu_trigger_key(),
            view::send_keys_trigger_key(),
            view::power_menu_trigger_key(),
        ] {
            if let Some(rect) = frame.rect_of(key) {
                self.menu_trigger_rects.insert(key, rect);
            }
        }
        for vm in &self.vms {
            let key = view::card_menu_trigger_key(&vm.config.name);
            if let Some(rect) = frame.rect_of(key) {
                self.menu_trigger_rects.insert(key, rect);
            }
        }

        if let Some(vm_name) = self.active_vm_name().map(str::to_owned)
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

        let Ok(vcpus) = dialog.vcpus_input.value.parse::<u32>() else {
            dialog.name_error = Some(format!("CPUs must be between {MIN_VCPUS} and {MAX_VCPUS}."));
            return Vec::new();
        };
        if !(MIN_VCPUS..=MAX_VCPUS).contains(&vcpus) {
            dialog.name_error = Some(format!("CPUs must be between {MIN_VCPUS} and {MAX_VCPUS}."));
            return Vec::new();
        }
        let Ok(mem_gib) = dialog.memory_gib_input.value.parse::<u64>() else {
            dialog.name_error = Some(format!(
                "Memory must be between {MIN_MEMORY_GIB} and {MAX_MEMORY_GIB} GiB."
            ));
            return Vec::new();
        };
        if !(MIN_MEMORY_GIB..=MAX_MEMORY_GIB).contains(&mem_gib) {
            dialog.name_error = Some(format!(
                "Memory must be between {MIN_MEMORY_GIB} and {MAX_MEMORY_GIB} GiB."
            ));
            return Vec::new();
        }
        let disk_gib = if dialog.mode == CreationMode::InstallFromIso {
            let Ok(d) = dialog.disk_gib_input.value.parse::<u64>() else {
                dialog.name_error = Some(format!(
                    "Disk must be between {MIN_DISK_GIB} and {MAX_DISK_GIB} GiB."
                ));
                return Vec::new();
            };
            if !(MIN_DISK_GIB..=MAX_DISK_GIB).contains(&d) {
                dialog.name_error = Some(format!(
                    "Disk must be between {MIN_DISK_GIB} and {MAX_DISK_GIB} GiB."
                ));
                return Vec::new();
            }
            d
        } else {
            dialog.disk_gib
        };
        dialog.vcpus = vcpus;
        dialog.memory_mib = mem_gib * 1024;
        dialog.disk_gib = disk_gib;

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

/// Apply a key event to a digit-only numeric stepper field, normalizing
/// values above `max` (or overflowing) immediately and values below `min`
/// (or empty) on `Submit` so displayed text never diverges from stored values.
fn apply_numeric_input<T>(
    input: &mut TextInputState,
    event: &InputEvent,
    min: T,
    max: T,
) -> Option<T>
where
    T: Copy + Ord + std::str::FromStr + ToString,
{
    let act = input.apply_key(event);
    input.value.retain(|c| c.is_ascii_digit());
    input.cursor = input.cursor.min(input.value.len());
    let is_submit = matches!(act, Some(TextInputAction::Submit));
    if !matches!(
        act,
        Some(TextInputAction::Changed | TextInputAction::Submit)
    ) {
        return None;
    }
    if input.value.is_empty() {
        if is_submit {
            let s = min.to_string();
            input.cursor = s.len();
            input.value = s;
            return Some(min);
        }
        return None;
    }
    match input.value.parse::<T>() {
        Ok(n) if n > max => {
            let s = max.to_string();
            input.cursor = s.len();
            input.value = s;
            Some(max)
        }
        Ok(n) if n < min => {
            if is_submit {
                let s = min.to_string();
                input.cursor = s.len();
                input.value = s;
                Some(min)
            } else {
                None
            }
        }
        Ok(n) => Some(n),
        Err(_) => {
            // Digit-only string failed to parse => integer overflow: clamp to max.
            let s = max.to_string();
            input.cursor = s.len();
            input.value = s;
            Some(max)
        }
    }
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
