//! Wayland-native Crucible GUI built with `triton-engine`, `triton-kit`, and
//! `triton-design` (following Triton's Material 3 Futura HIG and live theme).

pub mod state;
pub mod view;
pub mod viewport;
pub mod watcher;

use crucible_core::{Error, StorageLayout};
use triton_engine::{event_channel, run_desktop_with_events};

use self::state::CrucibleApp;
use self::watcher::{LiveWatcher, ScanWorker};

/// Launch the Crucible Wayland desktop manager.
pub fn run_gui() -> crucible_core::Result<()> {
    let layout = StorageLayout::from_env()?;
    let (tx, rx) = event_channel();

    // Background coalesced scanner keeps QMP/QGA I/O off the GUI thread.
    let scanner = ScanWorker::start(layout.clone(), tx.clone());
    // Keep the event-driven inotify watcher alive for the lifetime of the GUI.
    let _live_watcher = LiveWatcher::start(layout.clone(), scanner.clone(), tx.clone());

    let app = CrucibleApp::new(layout, Some(tx), Some(scanner.clone()));
    let res = run_desktop_with_events(app, rx, |app, ev, now| app.on_background_event(ev, now))
        .map_err(|err| Error::CommandFailed {
            program: "crucible".into(),
            message: format!("Wayland GUI error: {err}"),
        });
    scanner.shutdown();
    res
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
        let app = CrucibleApp::new(layout, None, None);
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
        let mut app = CrucibleApp::new(layout, None, None);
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

        let mut app = CrucibleApp::new(layout.clone(), None, None);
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

    #[test]
    fn embedded_viewport_grab_release_and_theater_mode() {
        use crucible_core::{GraphicsBackend, VmStatus};
        use std::collections::HashSet;
        use triton_engine::{ImageId, InputGrab, RawInputEvent};

        let (_tmp, layout) = temp_layout();
        let mut app = CrucibleApp::new(layout, None, None);
        let now = Instant::now();

        let cfg = VmConfig::new("mercury-dev", CreationMode::BootDiskImage);
        let snap = super::watcher::VmSnapshot {
            config: cfg,
            status: VmStatus {
                name: "mercury-dev".into(),
                state: "running".into(),
                pid: Some(12345),
                display_size: Some((1920, 1080)),
                guest_agent: true,
                serial_ready: true,
                ephemeral: true,
                headless: false,
                embedded_display: true,
                graphics_backend: Some(GraphicsBackend::Venus),
            },
            stale_overlay: false,
            active_shares: HashSet::new(),
        };
        let _ = app.on_background_event(GuiEvent::VmsReloaded(vec![snap]), now);
        app.viewports
            .set_test_frame("mercury-dev", ImageId(42), (1920, 1080), true);

        let json = render_tree_json(&app);
        assert!(json.contains("DMA-BUF Zero-Copy"));
        assert!(json.contains("1920×1080"));
        assert!(json.contains("Live display for mercury-dev"));
        assert!(json.contains("Lock Pointer"));

        // Grab with pointer lock -> issues SetInputGrab(Some(...)); confirmed on PointerLockChanged.
        let cmds = app.update(
            Msg::GrabViewport {
                vm: "mercury-dev".into(),
                lock_pointer: true,
            },
            now,
        );
        assert!(cmds.contains(&AppCommand::SetInputGrab(Some((
            DesktopWindow,
            InputGrab {
                lock_pointer: true,
                inhibit_shortcuts: true,
            },
        )))));
        assert_eq!(app.viewports.grabbed_vm.as_deref(), Some("mercury-dev"));
        assert!(app.viewports.pointer_lock_requested);
        assert!(!app.viewports.pointer_locked);

        let _ = app.on_raw_input(RawInputEvent::PointerLockChanged { locked: true }, now);
        assert!(app.viewports.pointer_locked);

        // Right Ctrl + Left Alt chord releases grab cleanly.
        let _ = app.on_raw_input(
            RawInputEvent::KeyPress {
                raw_code: 97,
                repeat: false,
            },
            now,
        );
        let release_cmds = app.on_raw_input(
            RawInputEvent::KeyPress {
                raw_code: 56,
                repeat: false,
            },
            now,
        );
        assert!(release_cmds.contains(&AppCommand::SetInputGrab(None)));
        assert!(app.viewports.grabbed_vm.is_none());
        assert!(!app.viewports.pointer_locked);

        // Toggle Theater mode -> unified full-window viewport with Exit Expand bar.
        let _ = app.update(Msg::ToggleViewportTheater, now);
        let theater_json = render_tree_json(&app);
        assert!(theater_json.contains("Exit Expand"));
        assert!(theater_json.contains("Live display for mercury-dev"));
    }

    #[test]
    #[ignore = "offscreen GPU screenshot capture invoked manually"]
    fn capture_ui_screenshots() {
        use crucible_core::{GraphicsBackend, PortForward, SharedFolder, VmStatus};
        use std::collections::HashSet;
        use std::fs;
        use triton_engine::{DesktopShell, HeadlessRenderer, HeadlessSession, SurfaceSize};

        let out_dir = PathBuf::from(
            std::env::var("CRUCIBLE_SCREENSHOT_DIR")
                .unwrap_or_else(|_| "/tmp/crucible-shots".into()),
        );
        fs::create_dir_all(&out_dir).expect("create screenshot dir");

        let mut renderer = HeadlessRenderer::new().expect("headless GLES3 renderer");
        let mut session = HeadlessSession::new((1120.0, 740.0), 1.0);
        let now = Instant::now();

        let snap = |renderer: &mut HeadlessRenderer,
                    session: &mut HeadlessSession<Msg>,
                    shell: &mut DesktopShell<CrucibleApp>,
                    filename: &str| {
            session.render_surface(shell, DesktopWindow, SurfaceSize::Fixed(1120, 740));
            renderer
                .snap_png(session, out_dir.join(filename))
                .expect("write png");
        };

        // 1. Empty state welcome (Dark theme)
        let (_tmp, layout) = temp_layout();
        let mut shell = DesktopShell(CrucibleApp::new(layout.clone(), None, None));
        shell.inner_mut().theme = Theme::dark();
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "01-empty-welcome.png",
        );

        // 2. Drag-and-drop overlay
        let _ = shell.inner_mut().on_file_drop(
            FileDropEvent::Entered {
                pos: (560.0, 370.0),
            },
            now,
        );
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "02-drop-overlay.png",
        );

        // 3. New VM creation modal (dropped disk image -> Ephemeral Overlay ON)
        let _ = shell.inner_mut().on_file_drop(
            FileDropEvent::Dropped {
                pos: (560.0, 370.0),
                paths: vec![PathBuf::from("/home/user/images/mercury-os.img")],
            },
            now,
        );
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "03-create-dialog.png",
        );
        let _ = shell.inner_mut().update(Msg::CloseCreateDialog, now);

        // 4. Populate realistic VMs (running Mercury + stopped Fedora) + open Serial Drawer (Dark)
        let mut mercury = VmConfig::new("mercury-dev", CreationMode::BootDiskImage);
        mercury.vcpus = 6;
        mercury.memory_mib = 8192;
        mercury.disk = Some(PathBuf::from("/home/user/images/mercury-os.img"));
        mercury.shared_folders.push(SharedFolder {
            host_path: PathBuf::from("/home/user/Projects/mercury"),
            tag: "mercury".into(),
            readonly: false,
        });
        mercury.shared_folders.push(SharedFolder {
            host_path: PathBuf::from("/home/user/Downloads"),
            tag: "downloads".into(),
            readonly: true,
        });
        mercury.network.port_forwards.push(PortForward {
            host_port: 2222,
            guest_port: 22,
            protocol: PortProtocol::Tcp,
        });
        mercury.network.port_forwards.push(PortForward {
            host_port: 8080,
            guest_port: 80,
            protocol: PortProtocol::Tcp,
        });

        let mut fedora = VmConfig::new("fedora-42", CreationMode::InstallFromIso);
        fedora.disk = Some(PathBuf::from("disk.qcow2"));
        fedora.iso = Some(PathBuf::from(
            "/home/user/Downloads/Fedora-Workstation-42.iso",
        ));

        let mut active_shares = HashSet::new();
        active_shares.insert("mercury".to_owned());

        let snapshots = vec![
            super::watcher::VmSnapshot {
                config: mercury,
                status: VmStatus {
                    name: "mercury-dev".into(),
                    state: "running".into(),
                    pid: Some(42180),
                    display_size: Some((1920, 1080)),
                    guest_agent: true,
                    serial_ready: true,
                    ephemeral: true,
                    headless: false,
                    embedded_display: true,
                    graphics_backend: Some(GraphicsBackend::Venus),
                },
                stale_overlay: false,
                active_shares,
            },
            super::watcher::VmSnapshot {
                config: fedora,
                status: VmStatus {
                    name: "fedora-42".into(),
                    state: "stopped".into(),
                    pid: None,
                    display_size: None,
                    guest_agent: false,
                    serial_ready: false,
                    ephemeral: false,
                    headless: false,
                    embedded_display: false,
                    graphics_backend: None,
                },
                stale_overlay: false,
                active_shares: HashSet::new(),
            },
        ];

        let _ = shell
            .inner_mut()
            .on_background_event(GuiEvent::VmsReloaded(snapshots), now);
        shell.inner_mut().serial_open = true;
        shell.inner_mut().serial_connected = true;
        shell.inner_mut().serial_lines = vec![
            ConsoleLine::muted("[    0.000000] Linux version 6.13.4-mercury (gcc 14.2.1)"),
            ConsoleLine::normal("[    0.412891] virtio_gpu: Venus Vulkan 3D acceleration enabled"),
            ConsoleLine::normal("[    0.688104] systemd[1]: Reached target multi-user.target"),
            ConsoleLine::warning("[    0.720411] virtiofs: tag 'downloads' mounted read-only"),
            ConsoleLine::normal("mercury-dev login: user (ttyS0)"),
        ];
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "04-vm-detail-dark.png",
        );

        // 5. Same VM detail following Triton Light theme (settled after theme switch)
        let _ = shell
            .inner_mut()
            .on_background_event(GuiEvent::ThemeChanged(Box::new(Theme::light())), now);
        session.render_surface(&mut shell, DesktopWindow, SurfaceSize::Fixed(1120, 740));
        session.advance(std::time::Duration::from_secs(1));
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "05-vm-detail-light.png",
        );
    }
}
