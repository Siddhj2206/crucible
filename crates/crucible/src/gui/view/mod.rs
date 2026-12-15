//! Declarative Triton HIG (Material 3 Futura — Calm Utility) view layer for Crucible.
//!
//! Modeled after modern Libadwaita GNOME Boxes and UTM:
//! - [`library`]: VM collection overview (16:10 live-preview Card Grid / List)
//! - [`display`]: Edge-to-edge VM display workspace with minimal top header bar
//! - [`dialogs`]: Libadwaita-style tabbed VM Preferences sheet, New VM assistant,
//!   anchored popover menus, confirmations, drop target, and toasts.

mod dialogs;
mod display;
mod library;

use std::path::Path;

use crucible_core::CreationMode;
use triton_design::icon::Icon;
use triton_engine::{Element, NodeKey, ViewContext, box_};
use triton_kit::PillStatus;

use super::state::{CrucibleApp, Msg, ViewPage};

// ── Shared NodeKeys ──────────────────────────────────────────────────────────

pub fn root_key() -> NodeKey {
    NodeKey::named("crucible-window-root")
}

pub fn create_name_key() -> NodeKey {
    NodeKey::named("create-vm-name")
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

    let body = match &app.page {
        ViewPage::Library => library::build_library_page(app, theme, ctx),
        ViewPage::Vm(name) => match app.vm_by_name(name) {
            Some(vm) => display::build_vm_display_page(app, vm, theme, ctx),
            None => library::build_library_page(app, theme, ctx),
        },
    };

    let mut root = box_()
        .id(root_key())
        .w_full()
        .h_full()
        .bg(theme.scheme.surface)
        .child(body);

    // Anchored popover menu (Display/Resize, Send Keys, Power, or Library Card actions).
    if let Some(active_menu) = &app.active_menu {
        root = root.child(dialogs::build_active_menu_overlay(app, active_menu, theme));
    }

    // Floating non-blocking toast (bottom-right).
    if let Some(toast) = &app.toast {
        root = root.child(dialogs::build_toast_overlay(toast, theme, ctx));
    }

    // Modal: Libadwaita-style VM Preferences sheet.
    if let Some(prefs) = &app.prefs_dialog
        && let Some(vm) = app.vm_by_name(&prefs.vm)
    {
        root = root.child(dialogs::build_prefs_dialog(app, vm, prefs, theme, ctx));
    }

    // Modal: New VM creation dialog (3 instant flows).
    if let Some(dialog) = &app.create_dialog {
        root = root.child(dialogs::build_create_dialog(dialog, theme, ctx));
    }

    // Modal: Destructive confirmation (Delete VM or Discard Ephemeral session).
    if let Some(pending) = &app.pending_confirm {
        root = root.child(dialogs::build_pending_confirm(pending, theme, ctx));
    }

    // Drag-and-drop overlay when dragging .iso / .img files over the window.
    if app.drop_hover {
        root = root.child(dialogs::build_drop_overlay(theme));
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
