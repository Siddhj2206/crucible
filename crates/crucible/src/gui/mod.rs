//! Wayland-native Crucible GUI built with `triton-engine`, `triton-kit`, and
//! `triton-design` (following Triton's Material 3 Futura HIG and live theme).

pub mod state;
pub mod theme;
pub mod view;
pub mod watcher;

use crucible_core::{Error, StorageLayout};
use triton_engine::{event_channel, run_desktop_with_events};

use self::state::CrucibleApp;
use self::watcher::LiveWatcher;

/// Launch the Crucible Wayland desktop manager.
pub fn run_gui() -> crucible_core::Result<()> {
    let layout = StorageLayout::from_env()?;
    let (tx, rx) = event_channel();

    // Keep the event-driven inotify watcher alive for the lifetime of the GUI.
    let _live_watcher = LiveWatcher::start(layout.clone(), tx.clone());

    let app = CrucibleApp::new(layout, Some(tx));
    run_desktop_with_events(app, rx, |app, ev, now| app.on_background_event(ev, now)).map_err(
        |err| Error::CommandFailed {
            program: "crucible".into(),
            message: format!("Wayland GUI error: {err}"),
        },
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use crucible_core::{CreationMode, PortProtocol, StorageLayout, VmConfig};
    use triton_engine::anim::Animator;
    use triton_engine::{
        AppCommand, DesktopApp, DesktopWindow, FileDropEvent, ImageStore, InteractionState,
        LayoutTree, TextEngine, ViewContext,
    };
    use triton_kit::{ConsoleLine, ConsoleView, Theme};

    use super::state::{CrucibleApp, Msg};
    use super::view;
    use super::watcher::{FileDialogPurpose, GuiEvent, scan_vms};

    fn render_tree_json(app: &CrucibleApp) -> String {
        let mut anim = Animator::new();
        let interaction = InteractionState::default();
        let mut text_engine = TextEngine::embedded_only();
        let images = ImageStore::new();
        let mut ctx = ViewContext {
            now: Instant::now(),
            logical_size: (1120, 740),
            scale: 1.0,
            interaction: &interaction,
            text: &mut text_engine,
            anim: &mut anim,
            images: &images,
        };
        let root = app.view(&mut ctx);
        let mut layout = LayoutTree::new();
        let frame = layout.layout_and_paint(
            root,
            (Some(1120.0), Some(740.0)),
            &mut ctx,
            &mut triton_engine::draw::DrawList::default(),
        );
        frame.tree_json()
    }

    fn temp_layout() -> (tempfile::TempDir, StorageLayout) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        (tmp, layout)
    }

    #[test]
    fn empty_state_renders_three_instant_creation_flows() {
        let (_tmp, layout) = temp_layout();
        let app = CrucibleApp::new(layout, None);
        let json = render_tree_json(&app);
        assert!(json.contains("No virtual machines yet"));
        assert!(json.contains("Install from ISO"));
        assert!(json.contains("Live ISO"));
        assert!(json.contains("Boot Disk Image"));
        assert!(json.contains("\"role\": \"button\""));
    }

    #[test]
    fn drag_and_drop_opens_creation_dialog_for_iso_and_disk_image() {
        let (_tmp, layout) = temp_layout();
        let mut app = CrucibleApp::new(layout, None);
        let now = Instant::now();

        let _ = app.on_file_drop(
            FileDropEvent::Entered {
                pos: (100.0, 100.0),
            },
            now,
        );
        assert!(app.drop_hover);
        let hover_json = render_tree_json(&app);
        assert!(hover_json.contains("Drop ISO or Disk Image"));

        let _ = app.on_file_drop(
            FileDropEvent::Dropped {
                pos: (100.0, 100.0),
                paths: vec![PathBuf::from("/tmp/mercury-dev.img")],
            },
            now,
        );
        assert!(!app.drop_hover);
        let dialog = app.create_dialog.as_ref().expect("dialog opened");
        assert_eq!(dialog.mode, CreationMode::BootDiskImage);
        assert!(dialog.ephemeral_overlay);
        assert_eq!(dialog.name.value, "mercury-dev");

        let dialog_json = render_tree_json(&app);
        assert!(dialog_json.contains("New Virtual Machine"));
        assert!(dialog_json.contains("Ephemeral overlay"));

        let _ = app.on_file_drop(
            FileDropEvent::Dropped {
                pos: (100.0, 100.0),
                paths: vec![PathBuf::from("/tmp/Fedora-Workstation-42.iso")],
            },
            now,
        );
        let iso_dialog = app.create_dialog.as_ref().expect("iso dialog opened");
        assert_eq!(iso_dialog.mode, CreationMode::InstallFromIso);
        assert_eq!(iso_dialog.name.value, "fedora-workstation-42");
    }

    #[test]
    fn vm_detail_shared_folders_networking_serial_drawer_and_live_theme() {
        let (_tmp, layout) = temp_layout();
        let vm_paths = layout.ensure_vm_dir("mercury").expect("vm dir");
        let mut cfg = VmConfig::new("mercury", CreationMode::BootDiskImage);
        cfg.disk = Some(PathBuf::from("/tmp/mercury.img"));
        cfg.save(&vm_paths.config_file()).expect("save vm.toml");

        let mut app = CrucibleApp::new(layout.clone(), None);
        let now = Instant::now();
        assert_eq!(app.selected_vm.as_deref(), Some("mercury"));

        // Toggle Auto SSH and add a custom port forward -> persists to vm.toml.
        let _ = app.update(Msg::ToggleAutoSsh("mercury".into()), now);
        app.port_input.insert_str("8080:80");
        let _ = app.update(Msg::AddPortForward("mercury".into()), now);
        let saved = VmConfig::load(&vm_paths.config_file()).expect("reload");
        assert_eq!(saved.network.port_forwards.len(), 2);
        assert_eq!(saved.network.port_forwards[0].guest_port, 22);
        assert_eq!(saved.network.port_forwards[1].host_port, 8080);

        // Remove the custom port forward.
        let _ = app.update(
            Msg::RemovePortForward {
                vm: "mercury".into(),
                host_port: 8080,
                protocol: PortProtocol::Tcp,
            },
            now,
        );
        let saved = VmConfig::load(&vm_paths.config_file()).expect("reload");
        assert_eq!(saved.network.port_forwards.len(), 1);

        // Add shared folder via FileDialogResult and toggle RO.
        let _ = app.on_background_event(
            GuiEvent::FileDialogResult {
                purpose: FileDialogPurpose::AddSharedFolder {
                    vm: "mercury".into(),
                },
                result: Ok(vec![PathBuf::from("/tmp/Projects")]),
            },
            now,
        );
        let _ = app.update(
            Msg::ToggleSharedFolderRo {
                vm: "mercury".into(),
                tag: "projects".into(),
            },
            now,
        );
        let saved = VmConfig::load(&vm_paths.config_file()).expect("reload");
        assert_eq!(saved.shared_folders.len(), 1);
        assert!(saved.shared_folders[0].readonly);

        // Open serial console drawer and stream a batch of lines.
        let _ = app.update(Msg::ToggleSerialDrawer, now);
        let cmds = app.on_background_event(
            GuiEvent::SerialBatch {
                vm: "mercury".into(),
                lines: vec![
                    ConsoleLine::normal("[0.000] Booting Mercury Linux"),
                    ConsoleLine::warning("virtiofs: waiting for mount"),
                ],
                reset: true,
            },
            now,
        );
        assert!(cmds.contains(&AppCommand::ScrollIntoView(
            DesktopWindow,
            ConsoleView::tail_key(view::serial_console_key()),
        )));

        // Live Triton theme update switches to Light cleanly.
        let _ = app.on_background_event(GuiEvent::ThemeChanged(Box::new(Theme::light())), now);
        assert_eq!(app.theme.variant, triton_design::color::Variant::Light);

        // Live VM list reload keeps selection and renders full detail + console view.
        let reloaded = scan_vms(&layout);
        let _ = app.on_background_event(GuiEvent::VmsReloaded(reloaded), now);
        let json = render_tree_json(&app);
        assert!(json.contains("mercury"));
        assert!(json.contains("Shared Folders"));
        assert!(json.contains("Networking"));
        assert!(json.contains("Booting Mercury Linux"));
        assert!(json.contains("\"role\": \"log\""));
        assert!(json.contains("\"role\": \"switch\""));
    }
}
