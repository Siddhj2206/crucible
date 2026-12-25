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

    use super::state::{
        ActiveMenu, CrucibleApp, KeyChordPreset, LibraryLayout, Msg, PrefsTab, ViewPage,
    };
    use super::view;
    use super::viewport::DisplayScaleMode;
    use super::watcher::{FileDialogPurpose, GuiEvent, scan_vms};

    fn render_tree_json(app: &CrucibleApp) -> String {
        let mut anim = Animator::new();
        let interaction = InteractionState::default();
        let mut text_engine = TextEngine::embedded_only();
        let images = ImageStore::new();
        let mut widget_state = triton_engine::WidgetStateStore::new();
        let mut ctx = ViewContext {
            now: Instant::now(),
            logical_size: (1160, 760),
            scale: 1.0,
            window_focused: true,
            window_maximized: false,
            window_fullscreen: app.fullscreen,
            window_tiled: false,
            interaction: &interaction,
            text: &mut text_engine,
            anim: &mut anim,
            images: &images,
            state: &mut widget_state,
            scope: None,
        };
        let root = app.view(&mut ctx);
        let mut layout = LayoutTree::new();
        let frame = layout.layout_and_paint(
            root,
            (Some(1160.0), Some(760.0)),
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
        assert_eq!(*app.page(), ViewPage::Library);
        let json = render_tree_json(&app);
        assert!(json.contains("No virtual machines"));
        assert!(json.contains("Install ISO"));
        assert!(json.contains("Live ISO"));
        assert!(json.contains("Disk Image"));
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
        assert!(hover_json.contains("Drop image to create VM"));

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
        assert!(dialog_json.contains("New VM"));
        assert!(dialog_json.contains("Ephemeral"));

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
    fn library_grid_list_preferences_serial_drawer_and_live_theme() {
        let (_tmp, layout) = temp_layout();
        let vm_paths = layout.ensure_vm_dir("mercury").expect("vm dir");
        let mut cfg = VmConfig::new("mercury", CreationMode::BootDiskImage);
        cfg.disk = Some(PathBuf::from("/tmp/mercury.img"));
        cfg.save(&vm_paths.config_file()).expect("save vm.toml");

        let mut app = CrucibleApp::new(layout.clone(), None, None);
        let now = Instant::now();
        assert_eq!(*app.page(), ViewPage::Library);
        assert_eq!(app.library_layout, LibraryLayout::Grid);

        // Library renders card grid and switches cleanly to List mode.
        let grid_json = render_tree_json(&app);
        assert!(grid_json.contains("mercury"));
        let _ = app.update(Msg::ToggleLibraryLayout, now);
        assert_eq!(app.library_layout, LibraryLayout::List);
        let list_json = render_tree_json(&app);
        assert!(list_json.contains("mercury"));

        // Open Preferences modal -> edit vCPUs, RAM, Shared Folders, Networking.
        let _ = app.update(
            Msg::OpenPrefs {
                vm: "mercury".into(),
                tab: PrefsTab::Resources,
            },
            now,
        );
        let _ = app.update(
            Msg::SetVmVcpus {
                vm: "mercury".into(),
                vcpus: 6,
            },
            now,
        );
        let _ = app.update(
            Msg::SetVmMemory {
                vm: "mercury".into(),
                memory_mib: 8192,
            },
            now,
        );
        let saved = VmConfig::load(&vm_paths.config_file()).expect("reload");
        assert_eq!(saved.vcpus, 6);
        assert_eq!(saved.memory_mib, 8192);

        // Network tab: Toggle Auto SSH and add/remove a custom port forward.
        let _ = app.update(Msg::SetPrefsTab(PrefsTab::Network), now);
        let _ = app.update(Msg::ToggleAutoSsh("mercury".into()), now);
        app.port_input.insert_str("8080:80");
        let _ = app.update(Msg::AddPortForward("mercury".into()), now);
        let saved = VmConfig::load(&vm_paths.config_file()).expect("reload");
        assert_eq!(saved.network.port_forwards.len(), 2);
        assert_eq!(saved.network.port_forwards[0].guest_port, 22);
        assert_eq!(saved.network.port_forwards[1].host_port, 8080);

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

        // Devices tab: Add shared folder via FileDialogResult and toggle RO.
        let _ = app.update(Msg::SetPrefsTab(PrefsTab::Devices), now);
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

        let prefs_json = render_tree_json(&app);
        assert!(prefs_json.contains("mercury"));
        assert!(prefs_json.contains("projects"));

        // Requesting Delete while Preferences is open must place the
        // destructive confirmation AFTER Preferences in overlay order so it
        // paints on top and owns the active focus trap.
        let _ = app.update(Msg::RequestDeleteVm("mercury".into()), now);
        let confirm_json = render_tree_json(&app);
        let prefs_pos = confirm_json.find("Shared Folders").expect("prefs visible");
        let confirm_pos = confirm_json
            .find("Delete 'mercury'?")
            .expect("delete confirm visible");
        assert!(
            confirm_pos > prefs_pos,
            "Delete confirmation must mount after Preferences so it paints on top"
        );
        let _ = app.update(Msg::CancelConfirm, now);
        let _ = app.update(Msg::ClosePrefs, now);

        // Open VM display page and stream serial console drawer.
        let _ = app.update(
            Msg::OpenVm {
                vm: "mercury".into(),
                auto_start: false,
            },
            now,
        );
        assert_eq!(*app.page(), ViewPage::Vm("mercury".into()));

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

        // Reload VM list preserves active VM page and renders serial drawer.
        let reloaded = scan_vms(&layout);
        let _ = app.on_background_event(GuiEvent::VmsReloaded(reloaded), now);
        let json = render_tree_json(&app);
        assert!(json.contains("mercury"));
        assert!(json.contains("Booting Mercury Linux"));
        assert!(json.contains("\"role\": \"log\""));
    }

    #[test]
    fn embedded_viewport_grab_display_menu_send_keys_and_back_nav() {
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
                secure_boot: true,
                tpm: true,
                graphics_backend: Some(GraphicsBackend::Venus),
            },
            stale_overlay: false,
            active_shares: HashSet::new(),
            cua_ready: true,
            checkpoints: Vec::new(),
            input_policy: None,
        };
        let _ = app.on_background_event(GuiEvent::VmsReloaded(vec![snap]), now);
        app.viewports
            .set_test_frame("mercury-dev", ImageId(42), (1920, 1080), true);

        // Open VM from Library -> enters edge-to-edge Display page.
        let _ = app.update(
            Msg::OpenVm {
                vm: "mercury-dev".into(),
                auto_start: false,
            },
            now,
        );
        let json = render_tree_json(&app);
        assert!(json.contains("Live display for mercury-dev"));

        // Open Display menu -> Resize Guest to Window, Fit/Fill, Fixed presets, Pointer Lock.
        let _ = app.update(Msg::ToggleMenu(ActiveMenu::Display), now);
        let menu_json = render_tree_json(&app);
        assert!(menu_json.contains("Auto-resize"));
        assert!(menu_json.contains("Fit"));
        assert!(menu_json.contains("Fill"));
        assert!(menu_json.contains("Lock Pointer"));

        // Toggle auto-resize off & switch to Fill mode.
        assert!(app.viewports.auto_resize);
        let _ = app.update(Msg::ToggleAutoResize, now);
        assert!(!app.viewports.auto_resize);
        let _ = app.update(Msg::SetScaleMode(DisplayScaleMode::Fill), now);
        assert_eq!(app.viewports.scale_mode, DisplayScaleMode::Fill);

        // Open Send Keys menu & send Ctrl+Alt+Del.
        let _ = app.update(Msg::ToggleMenu(ActiveMenu::SendKeys), now);
        let keys_json = render_tree_json(&app);
        assert!(keys_json.contains("Ctrl + Alt + Delete"));
        assert!(keys_json.contains("Ctrl + Alt + F2 (TTY 2)"));
        let _ = app.update(Msg::SendKeyChord(KeyChordPreset::CtrlAltDel), now);
        assert!(app.active_menu.is_none());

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

        // Navigate back to Library cleanly.
        let _ = app.update(Msg::GoLibrary, now);
        assert_eq!(*app.page(), ViewPage::Library);
    }

    #[test]
    fn crucible_empty_library_satisfies_triton_contracts() {
        use triton_kit::verify::{VerifyConfig, verify_desktop_app};

        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let report = verify_desktop_app(
                || {
                    let (_tmp, layout) = temp_layout();
                    let mut app = CrucibleApp::new(layout, None, None);
                    app.theme = theme;
                    app
                },
                VerifyConfig::fast(),
            );
            println!("[empty:{theme_name}]\n{}", report.format_summary());
            report.assert_passed();
        }
    }

    #[test]
    fn crucible_populated_library_satisfies_triton_contracts() {
        use crucible_core::{GraphicsBackend, PortForward, SharedFolder, VmStatus};
        use std::collections::HashSet;
        use triton_kit::verify::{VerifyConfig, verify_desktop_app};

        let tmp = tempfile::tempdir().expect("tempdir");
        let base_layout =
            StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));

        let mut mercury = VmConfig::new("mercury-dev", CreationMode::BootDiskImage);
        mercury.vcpus = 6;
        mercury.memory_mib = 8192;
        mercury.disk = Some(PathBuf::from("/tmp/mercury-os.img"));
        mercury.shared_folders.push(SharedFolder {
            host_path: PathBuf::from("/tmp/Projects"),
            tag: "projects".into(),
            readonly: false,
        });
        mercury.network.port_forwards.push(PortForward {
            host_port: 2222,
            guest_port: 22,
            protocol: PortProtocol::Tcp,
        });

        let mut fedora = VmConfig::new("fedora-42", CreationMode::InstallFromIso);
        fedora.vcpus = 4;
        fedora.memory_mib = 4096;
        fedora.disk = Some(PathBuf::from("disk.qcow2"));
        fedora.iso = Some(PathBuf::from("/tmp/Fedora-Workstation-42.iso"));

        let mut arch_live = VmConfig::new("arch-live", CreationMode::LiveIso);
        arch_live.vcpus = 4;
        arch_live.memory_mib = 4096;
        arch_live.iso = Some(PathBuf::from("/tmp/archlinux.iso"));

        for cfg in [&mercury, &fedora, &arch_live] {
            let vp = base_layout.ensure_vm_dir(&cfg.name).expect("vm dir");
            cfg.save(&vp.config_file()).expect("save vm.toml");
        }

        let make_app = |theme: Theme| {
            let mut app = CrucibleApp::new(base_layout.clone(), None, None);
            app.theme = theme;

            let mut active_shares = HashSet::new();
            active_shares.insert("projects".to_owned());

            let snapshots = vec![
                super::watcher::VmSnapshot {
                    config: mercury.clone(),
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
                        secure_boot: true,
                        tpm: true,
                        graphics_backend: Some(GraphicsBackend::Venus),
                    },
                    stale_overlay: false,
                    active_shares,
                    cua_ready: true,
                    checkpoints: Vec::new(),
                    input_policy: None,
                },
                super::watcher::VmSnapshot {
                    config: fedora.clone(),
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
                        secure_boot: false,
                        tpm: false,
                        graphics_backend: None,
                    },
                    stale_overlay: false,
                    active_shares: HashSet::new(),
                    cua_ready: false,
                    checkpoints: Vec::new(),
                    input_policy: None,
                },
                super::watcher::VmSnapshot {
                    config: arch_live.clone(),
                    status: VmStatus {
                        name: "arch-live".into(),
                        state: "stopped".into(),
                        pid: None,
                        display_size: None,
                        guest_agent: false,
                        serial_ready: false,
                        ephemeral: false,
                        headless: false,
                        embedded_display: false,
                        secure_boot: false,
                        tpm: false,
                        graphics_backend: None,
                    },
                    stale_overlay: false,
                    active_shares: HashSet::new(),
                    cua_ready: false,
                    checkpoints: Vec::new(),
                    input_policy: None,
                },
            ];

            let _ = app.on_background_event(GuiEvent::VmsReloaded(snapshots), Instant::now());
            app
        };

        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let report = verify_desktop_app(|| make_app(theme), VerifyConfig::fast());
            println!("[populated:{theme_name}]\n{}", report.format_summary());
            report.assert_passed();
        }

        // Also verify starting inside the VM Display workspace (sweeping
        // Display/SendKeys/Power popovers, serial drawer, and Preferences modal
        // with Secure Boot + TPM 2.0 controls).
        let report = verify_desktop_app(
            || {
                let mut app = make_app(Theme::dark());
                let _ = app.update(
                    Msg::OpenVm {
                        vm: "mercury-dev".into(),
                        auto_start: false,
                    },
                    Instant::now(),
                );
                app
            },
            VerifyConfig::fast(),
        );
        println!("[vm-display:dark]\n{}", report.format_summary());
        report.assert_passed();

        // Verify starting inside the New VM Create Dialog (with detected OS +
        // Secure Boot + TPM 2.0 controls).
        let report = verify_desktop_app(
            || {
                let mut app = make_app(Theme::dark());
                let _ = app.on_file_drop(
                    FileDropEvent::Dropped {
                        pos: (400.0, 300.0),
                        paths: vec![PathBuf::from("/tmp/Fedora-Workstation-42.iso")],
                    },
                    Instant::now(),
                );
                app
            },
            VerifyConfig::fast(),
        );
        println!("[create-dialog:dark]\n{}", report.format_summary());
        report.assert_passed();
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
        let mut session = HeadlessSession::new((1160.0, 760.0), 1.0);
        let now = Instant::now();

        let snap = |renderer: &mut HeadlessRenderer,
                    session: &mut HeadlessSession<Msg>,
                    shell: &mut DesktopShell<CrucibleApp>,
                    filename: &str| {
            session.render_surface(shell, DesktopWindow, SurfaceSize::Fixed(1160, 760));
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

        // 2. New VM creation modal (dropped disk image -> Ephemeral Overlay ON)
        let _ = shell.inner_mut().on_file_drop(
            FileDropEvent::Dropped {
                pos: (580.0, 380.0),
                paths: vec![PathBuf::from("/home/user/images/mercury-os.img")],
            },
            now,
        );
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "02-create-dialog.png",
        );
        let _ = shell.inner_mut().update(Msg::CloseCreateDialog, now);

        // Populate realistic VMs (running Mercury + stopped Fedora + stopped Ubuntu Live)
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
        fedora.vcpus = 4;
        fedora.memory_mib = 4096;
        fedora.disk = Some(PathBuf::from("disk.qcow2"));
        fedora.iso = Some(PathBuf::from(
            "/home/user/Downloads/Fedora-Workstation-42.iso",
        ));

        let mut arch_live = VmConfig::new("arch-live", CreationMode::LiveIso);
        arch_live.vcpus = 4;
        arch_live.memory_mib = 4096;
        arch_live.iso = Some(PathBuf::from("/home/user/Downloads/archlinux-2026.iso"));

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
                    secure_boot: true,
                    tpm: true,
                    graphics_backend: Some(GraphicsBackend::Venus),
                },
                stale_overlay: false,
                active_shares,
                cua_ready: true,
                checkpoints: Vec::new(),
                input_policy: None,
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
                    secure_boot: false,
                    tpm: false,
                    graphics_backend: None,
                },
                stale_overlay: false,
                active_shares: HashSet::new(),
                cua_ready: false,
                checkpoints: Vec::new(),
                input_policy: None,
            },
            super::watcher::VmSnapshot {
                config: arch_live,
                status: VmStatus {
                    name: "arch-live".into(),
                    state: "stopped".into(),
                    pid: None,
                    display_size: None,
                    guest_agent: false,
                    serial_ready: false,
                    ephemeral: false,
                    headless: false,
                    embedded_display: false,
                    secure_boot: false,
                    tpm: false,
                    graphics_backend: None,
                },
                stale_overlay: false,
                active_shares: HashSet::new(),
                cua_ready: false,
                checkpoints: Vec::new(),
                input_policy: None,
            },
        ];

        let _ = shell
            .inner_mut()
            .on_background_event(GuiEvent::VmsReloaded(snapshots), now);

        // 3. Library Grid view (Dark)
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "03-library-grid-dark.png",
        );

        // 4. Library List view (Dark)
        let _ = shell.inner_mut().update(Msg::ToggleLibraryLayout, now);
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "04-library-list-dark.png",
        );
        let _ = shell.inner_mut().update(Msg::ToggleLibraryLayout, now);

        // 5. Edge-to-edge VM Display view + Display/Resize menu open + Serial Drawer
        let _ = shell.inner_mut().update(
            Msg::OpenVm {
                vm: "mercury-dev".into(),
                auto_start: false,
            },
            now,
        );
        // First render populates trigger rects for anchored popover placement.
        session.render_surface(&mut shell, DesktopWindow, SurfaceSize::Fixed(1160, 760));
        let _ = shell
            .inner_mut()
            .update(Msg::ToggleMenu(ActiveMenu::Display), now);
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "05-vm-display-menu.png",
        );
        let _ = shell.inner_mut().update(Msg::CloseMenu, now);

        // 6. VM Display with Serial Console drawer open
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
            "06-vm-display-serial.png",
        );

        // 7. VM Preferences modal (Resources tab)
        let _ = shell.inner_mut().update(
            Msg::OpenPrefs {
                vm: "mercury-dev".into(),
                tab: PrefsTab::Resources,
            },
            now,
        );
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "07-vm-prefs-resources.png",
        );

        // 8. Library Grid in Light theme
        let _ = shell.inner_mut().update(Msg::ClosePrefs, now);
        let _ = shell.inner_mut().update(Msg::GoLibrary, now);
        let _ = shell
            .inner_mut()
            .on_background_event(GuiEvent::ThemeChanged(Box::new(Theme::light())), now);
        session.render_surface(&mut shell, DesktopWindow, SurfaceSize::Fixed(1160, 760));
        session.advance(std::time::Duration::from_secs(1));
        snap(
            &mut renderer,
            &mut session,
            &mut shell,
            "08-library-grid-light.png",
        );
    }
}
