//! Declarative Triton HIG (Material 3 Futura — Calm Utility) view layer for Crucible.
//!
//! Built on Triton's Libadwaita-class desktop primitives:
//! - [`triton_kit::ApplicationWindow`]: native CSD corners, resize handles,
//!   standard desktop shortcuts, managed [`triton_kit::ToastQueue`], and
//!   [`triton_kit::AlertDialog`] modal portal.
//! - [`library`]: VM collection overview (`NavigationView` + `CardGrid` /
//!   `CollectionCard` with concentric previews, progressive-disclosure hover
//!   actions, and `.tabular()` metadata, or `Clamp` + `PreferencesGroup` list).
//! - [`display`]: Edge-to-edge VM display workspace (`NavigationView` +
//!   `ToolbarStyle::FloatingHud` in fullscreen + engine-anchored popover menus
//!   and `Tooltip`s).
//! - [`dialogs`]: Tabbed VM Preferences sheet (`PreferencesGroup`, `SpinRow`,
//!   `SwitchRow`, `ComboRow`, `ActionRow`, `EntryRow`), New VM assistant,
//!   confirmations, and popover menu entry builders.

mod dialogs;
mod display;
mod library;

use std::path::Path;

use crucible_core::CreationMode;
use triton_design::icon::Icon;
use triton_engine::{Element, Key, NodeKey, Shortcut, ViewContext};
use triton_kit::{
    ApplicationWindow, PillStatus, WindowShortcuts, application_window, with_alert_dialog,
    with_dialog,
};

use super::state::{CrucibleApp, Msg, PrefsTab, ViewPage};

// ── Shared NodeKeys ──────────────────────────────────────────────────────────

pub fn root_key() -> NodeKey {
    NodeKey::named("crucible-window-root")
}

pub fn create_name_key() -> NodeKey {
    NodeKey::named("create-name-row").child("input")
}

pub fn library_search_key() -> NodeKey {
    NodeKey::named("crucible-library-search")
}

pub fn serial_console_key() -> NodeKey {
    NodeKey::named("crucible-serial-console")
}

pub fn viewport_surface_key(vm: &str) -> NodeKey {
    NodeKey::named("crucible-viewport-surface").child(vm)
}

pub fn display_menu_trigger_key() -> NodeKey {
    NodeKey::named("display-menu-trigger")
}

pub fn send_keys_trigger_key() -> NodeKey {
    NodeKey::named("send-keys-trigger")
}

pub fn checkpoints_menu_trigger_key() -> NodeKey {
    NodeKey::named("checkpoints-menu-trigger")
}

pub fn power_menu_trigger_key() -> NodeKey {
    NodeKey::named("power-menu-trigger")
}

pub fn card_menu_trigger_key(vm: &str) -> NodeKey {
    NodeKey::named("card-menu-trigger").child(vm)
}

// ── Root view ────────────────────────────────────────────────────────────────

/// Build the full Crucible window element tree.
pub fn build_view(app: &CrucibleApp, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let theme = &app.theme;

    let body = match app.page() {
        ViewPage::Library => library::build_library_page(app, theme, ctx),
        ViewPage::Vm(name) => match app.vm_by_name(name) {
            Some(vm) => display::build_vm_display_page(app, vm, theme, ctx),
            None => library::build_library_page(app, theme, ctx),
        },
    };

    let on_vm_page = app.active_vm_name().is_some();
    let mut win = ApplicationWindow::new(root_key(), body)
        .shortcuts(WindowShortcuts {
            // Keep F11 under Crucible's control so VM fullscreen also engages
            // input grab cleanly and doesn't fight captured guest keys.
            fullscreen_f11: false,
            quit_ctrl_q: !on_vm_page,
            close_ctrl_w: !on_vm_page,
        })
        .toasts(&app.toasts)
        .on_toast_dismiss(|| Msg::DismissToast);

    if app.nav.can_pop() {
        win = win.on_back(|| Msg::GoLibrary);
    }
    if let Some(vm_name) = app.active_vm_name().map(str::to_owned) {
        win = win.on_preferences(move || Msg::OpenPrefs {
            vm: vm_name.clone(),
            tab: PrefsTab::Resources,
        });
    }

    let mut root = application_window(theme, ctx, win);

    // Bind F11 to Crucible's VM fullscreen toggle when on a Display page (and
    // input is not grabbed by the guest).
    if on_vm_page && app.viewports.grabbed_vm.is_none() {
        root = root.shortcut(Shortcut::plain(Key::F11), || Msg::ToggleFullscreen);
    }

    // Modal: Libadwaita-style VM Preferences sheet (engine modal portal).
    if let Some(prefs) = &app.prefs_dialog
        && let Some(vm) = app.vm_by_name(&prefs.vm)
    {
        let card = dialogs::build_prefs_dialog(app, vm, prefs, theme, ctx);
        root = with_dialog(root, true, card, Some((|| Msg::ClosePrefs).into()));
    }

    // Modal: New VM creation dialog (3 instant flows).
    if let Some(dialog) = &app.create_dialog {
        let card = dialogs::build_create_dialog(dialog, theme, ctx);
        root = with_dialog(root, true, card, Some((|| Msg::CloseCreateDialog).into()));
    }

    // Modal: Destructive confirmation — mounted AFTER Preferences/Create dialogs
    // so requesting Delete from inside Preferences always paints on top and owns
    // the active focus trap.
    if let Some(pending) = &app.pending_confirm {
        root = with_alert_dialog(
            root,
            true,
            dialogs::build_pending_confirm(pending),
            theme,
            ctx,
        );
    }

    // Drag-and-drop overlay when dragging .iso / .img files over the window.
    if app.drop_hover {
        let card = dialogs::build_drop_overlay(theme);
        root = with_dialog(root, true, card, None);
    }

    root
}

// ── Shared helpers ───────────────────────────────────────────────────────────

pub(super) fn vm_mode_icon(mode: CreationMode) -> Icon {
    match mode {
        CreationMode::InstallFromIso => Icon::DesktopWindows,
        CreationMode::BootDiskImage => Icon::HardDrive,
        CreationMode::LiveIso => Icon::RocketLaunch,
    }
}

pub(super) fn vm_mode_label(mode: CreationMode) -> &'static str {
    match mode {
        CreationMode::InstallFromIso => "Install ISO",
        CreationMode::BootDiskImage => "Disk Image",
        CreationMode::LiveIso => "Live ISO",
    }
}

pub(super) fn vm_status_badge(state: &str) -> (&'static str, PillStatus) {
    match state {
        "running" => ("Running", PillStatus::Primary),
        "paused" => ("Paused", PillStatus::Attention),
        "starting" => ("Starting", PillStatus::Attention),
        _ => ("Stopped", PillStatus::Neutral),
    }
}

pub(super) fn format_gib(memory_mib: u64) -> String {
    let gib = memory_mib as f32 / 1024.0;
    if (gib - gib.round()).abs() < 0.05 {
        format!("{} GiB", gib.round() as u64)
    } else {
        format!("{gib:.1} GiB")
    }
}

pub(super) fn short_path(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}
