//! Declarative Triton HIG (Material 3 Futura — Calm Utility) view layer for Crucible.

use std::path::Path;

use crucible_core::{CreationMode, GraphicsMode, PortProtocol};
use triton_design::icon::{Icon, IconStyle};
use triton_design::shape::{CORNER_SMOOTHING, RADII, SIZE, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{
    Edges, Element, ImageFit, ImageStyle, NodeKey, Rgba, ViewContext, box_, col, icon, image, row,
    text,
};
use triton_kit::{
    Button, ButtonSize, ButtonTone, Chip, ChipKind, ConfirmDialog, ConsoleView, DialogCard,
    ListFill, ListRow, NavItem, Orientation, PillStatus, ScrollArea, ScrollAreaOptions,
    ScrollExtent, SectionStyle, SegmentedItem, SegmentedStyle, Switch, TagSize, TextInput, Theme,
    ToastCard, ToastIdentity, ToastVariant, WindowSidebar, button, chip, confirm_dialog,
    console_view, dialog_card, divider, empty_state, list_group, list_row, list_row_text, nav_item,
    page_heading, scrim, scroll_area, section, section_header, segmented_animated, switch, tag,
    text_input, toast_card, window_sidebar,
};

use super::state::{CreateDialogState, CrucibleApp, Msg, PendingConfirm, ToastNotice, vm_nav_key};
use super::watcher::VmSnapshot;

/// Sidebar width in logical px (matching Triton desktop utility windows).
const SIDEBAR_WIDTH: f32 = 264.0;
/// HIG reading comfort cap for dense form/detail columns (`<= 720px`).
const DETAIL_MAX_WIDTH: f32 = 720.0;
/// Serial console bottom drawer height in logical px.
const SERIAL_DRAWER_HEIGHT: f32 = 240.0;

pub fn create_name_key() -> NodeKey {
    NodeKey::named("create-vm-name")
}

pub fn serial_console_key() -> NodeKey {
    NodeKey::named("crucible-serial-console")
}

pub fn viewport_surface_key(vm: &str) -> NodeKey {
    NodeKey::named("crucible-viewport-surface").child(vm)
}

/// Build the full Crucible window element tree.
pub fn build_view(app: &CrucibleApp, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let theme = &app.theme;

    let body = if app.viewport_theater
        && let Some(vm) = app.current_vm()
        && (vm.status.state == "running" || vm.status.state == "paused")
        && !vm.status.headless
    {
        build_theater_view(app, vm, theme, ctx)
    } else {
        let sidebar = build_sidebar(app, theme, ctx);
        let main_pane = build_main_pane(app, theme, ctx);
        row().w_full().h_full().child(sidebar).child(main_pane)
    };

    let mut root = box_()
        .w_full()
        .h_full()
        .bg(theme.scheme.surface)
        .child(body);

    // Floating non-blocking toast (bottom-right).
    if let Some(toast) = &app.toast {
        root = root.child(build_toast_overlay(toast, theme, ctx));
    }

    // Modal: New VM creation dialog (3 instant flows).
    if let Some(dialog) = &app.create_dialog {
        root = root.child(build_create_dialog(dialog, theme, ctx));
    }

    // Modal: Destructive confirmation (Delete VM or Discard Ephemeral session).
    if let Some(pending) = &app.pending_confirm {
        root = root.child(build_pending_confirm(pending, theme, ctx));
    }

    // Drag-and-drop overlay when dragging .iso / .img files over the window.
    if app.drop_hover {
        root = root.child(build_drop_overlay(theme));
    }

    root
}

// ── Sidebar ──────────────────────────────────────────────────────────────────

fn build_sidebar(app: &CrucibleApp, theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let s = &theme.scheme;

    let header = col()
        .w_full()
        .gap(SPACE[2])
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(SPACE[1])
                .child(
                    row()
                        .items_center()
                        .gap(SPACE[1])
                        .child(icon(
                            Icon::DesktopWindows,
                            IconStyle::Filled,
                            SIZE.icon_m,
                            s.primary,
                        ))
                        .child(text("Crucible", TypeStyle::TITLE_M, s.on_surface)),
                )
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("sidebar-new-vm"), "New")
                        .lead_icon(Icon::Add)
                        .tone(if app.vms.is_empty() {
                            ButtonTone::Filled
                        } else {
                            ButtonTone::Tonal
                        })
                        .size(ButtonSize::S)
                        .on_click(|| Msg::OpenCreateDialog(CreationMode::InstallFromIso)),
                )),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .gap(SPACE[0])
                .child(icon(
                    Icon::GraphicsCard,
                    IconStyle::Outlined,
                    SIZE.icon_s,
                    s.on_surface_variant,
                ))
                .child(
                    text(
                        app.host_graphics_label(),
                        TypeStyle::LABEL_S,
                        s.on_surface_variant,
                    )
                    .truncate(),
                ),
        );

    let mut items: Vec<Element<Msg>> = Vec::new();
    if app.vms.is_empty() {
        items.push(section_header(
            "VIRTUAL MACHINES",
            SectionStyle::List,
            theme,
        ));
        items.push(
            col()
                .w_full()
                .p(Edges::all(SPACE[2]))
                .gap(SPACE[0])
                .child(text(
                    "No VMs configured",
                    TypeStyle::LABEL_M,
                    s.on_surface_variant,
                ))
                .child(
                    text(
                        "Drop an .iso or .img file here.",
                        TypeStyle::BODY_S,
                        s.on_surface_variant,
                    )
                    .text_wrap(),
                ),
        );
    } else {
        items.push(section_header(
            "VIRTUAL MACHINES",
            SectionStyle::List,
            theme,
        ));
        for vm in &app.vms {
            let selected = app.selected_vm.as_deref() == Some(vm.config.name.as_str());
            let name = vm.config.name.clone();
            let (status_label, status_tone) = vm_status_badge(&vm.status.state);
            let vm_icon = match vm.config.mode {
                CreationMode::InstallFromIso => Icon::DesktopWindows,
                CreationMode::BootDiskImage => Icon::HardDrive,
                CreationMode::LiveIso => Icon::RocketLaunch,
            };
            let trailing = if let Some(img_id) = app.viewports.image_id(&vm.config.name) {
                row()
                    .items_center()
                    .gap(SPACE[1])
                    .child(
                        image(
                            img_id,
                            ImageStyle {
                                fit: ImageFit::Cover,
                                ..ImageStyle::default()
                            },
                        )
                        .w(44.0)
                        .h(26.0)
                        .rounded(RADII.xs)
                        .border(1.0, s.outline_variant),
                    )
                    .child(tag(status_label, None, status_tone, TagSize::S, theme))
            } else {
                tag(status_label, None, status_tone, TagSize::S, theme)
            };
            items.push(nav_item(
                theme,
                NavItem {
                    key: vm_nav_key(&vm.config.name),
                    icon: vm_icon,
                    label: vm.config.name.clone(),
                    trailing: Some(trailing),
                    selected,
                    on_click: Some((move || Msg::SelectVm(name.clone())).into()),
                    ..NavItem::default()
                },
            ));
        }
    }

    window_sidebar(
        theme,
        ctx.interaction,
        ctx.anim,
        WindowSidebar {
            key: NodeKey::named("crucible-sidebar-scroll"),
            width: SIDEBAR_WIDTH,
            head: Some(header),
            items,
            item_gap: SPACE[0],
        },
    )
}

// ── Main detail pane ─────────────────────────────────────────────────────────

fn build_main_pane(app: &CrucibleApp, theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let Some(vm) = app.current_vm() else {
        return build_empty_welcome(theme, ctx);
    };

    let detail_col = build_vm_detail_column(app, vm, theme, ctx);
    let detail_scroll = scroll_area(
        ScrollArea {
            key: NodeKey::named("crucible-detail-scroll"),
            extent: ScrollExtent::Fill,
            options: ScrollAreaOptions {
                padding: Edges::all(SPACE[5]),
                gap: SPACE[3],
                ..ScrollAreaOptions::default()
            },
        },
        theme,
        ctx.widgets(),
        vec![detail_col],
    );

    let mut pane = col().flex_1().min_w(0.0).h_full().child(detail_scroll);

    if app.serial_open {
        pane = pane
            .child(divider(Orientation::Horizontal, theme))
            .child(build_serial_drawer(app, vm, theme, ctx));
    }

    pane
}

fn build_empty_welcome(theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let actions = row()
        .gap(SPACE[1])
        .items_center()
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("welcome-install-iso"), "Install from ISO")
                .lead_icon(Icon::Add)
                .tone(ButtonTone::Filled)
                .on_click(|| Msg::OpenCreateDialog(CreationMode::InstallFromIso)),
        ))
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("welcome-live-iso"), "Live ISO")
                .lead_icon(Icon::RocketLaunch)
                .tone(ButtonTone::Tonal)
                .on_click(|| Msg::OpenCreateDialog(CreationMode::LiveIso)),
        ))
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("welcome-disk-image"), "Boot Disk Image")
                .lead_icon(Icon::HardDrive)
                .tone(ButtonTone::Tonal)
                .on_click(|| Msg::OpenCreateDialog(CreationMode::BootDiskImage)),
        ));

    col()
        .flex_1()
        .min_w(0.0)
        .h_full()
        .items_center()
        .justify_center()
        .p(Edges::all(SPACE[5]))
        .child(
            col()
                .items_center()
                .gap(SPACE[4])
                .child(empty_state(
                    Some(Icon::DesktopWindows),
                    "No virtual machines yet",
                    Some("Drop an .iso, .img, or .qcow2 file onto this window, or choose a quick flow below."),
                    theme,
                ))
                .child(actions),
        )
}

fn build_vm_detail_column(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let is_running = vm.status.state == "running" || vm.status.state == "paused";
    let is_paused = vm.status.state == "paused";
    let vm_name = vm.config.name.clone();

    let mode_str = match vm.config.mode {
        CreationMode::InstallFromIso => "Install from ISO",
        CreationMode::BootDiskImage => "Disk Image",
        CreationMode::LiveIso => "Live ISO",
    };
    let subtitle = format!(
        "{mode_str}  •  {} vCPU  •  {} GiB RAM",
        vm.config.vcpus,
        (vm.config.memory_mib as f32 / 1024.0 * 10.0).round() / 10.0,
    );

    let (status_label, status_tone) = vm_status_badge(&vm.status.state);

    // Header row: page_heading + status tag + Console drawer toggle
    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(SPACE[2])
        .child(
            row()
                .flex_1()
                .min_w(0.0)
                .items_center()
                .gap(SPACE[2])
                .child(page_heading(&vm.config.name, Some(&subtitle), theme))
                .child(tag(status_label, None, status_tone, TagSize::M, theme)),
        )
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("toggle-serial-drawer"), "Console")
                .lead_icon(Icon::Terminal)
                .tone(if app.serial_open {
                    ButtonTone::Tonal
                } else {
                    ButtonTone::Outlined
                })
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleSerialDrawer),
        ));

    // Lifecycle toolbar — HIG: at most ONE Filled primary CTA per toolbar.
    let toolbar = build_lifecycle_toolbar(vm, is_running, is_paused, theme, ctx);

    // Hardware & Media section
    let hardware_section = build_hardware_section(app, vm, is_running, theme, ctx);

    // Shared Folders section (#11)
    let folders_section = build_shared_folders_section(vm, theme, ctx);

    // Networking section (#11)
    let network_section = build_networking_section(app, vm, is_running, theme, ctx);

    // Danger Zone (Delete VM)
    let delete_vm_name = vm_name.clone();
    let danger_section = section(
        "Danger Zone",
        SectionStyle::Group,
        list_group(
            ListFill::Container,
            theme,
            vec![list_row(
                ListRow {
                    key: Some(NodeKey::named("row-delete-vm")),
                    selected: false,
                    on_click: None,
                    below: None,
                },
                theme,
                vec![
                    list_row_text(
                        "Delete virtual machine",
                        Some("Permanently removes vm.toml, disk images, and runtime state."),
                        false,
                        theme,
                    ),
                    button(
                        theme,
                        ctx.widgets(),
                        Button::new(NodeKey::named("btn-delete-vm"), "Delete")
                            .lead_icon(Icon::Delete)
                            .tone(ButtonTone::Destructive)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::RequestDeleteVm(delete_vm_name.clone())),
                    ),
                ],
            )],
        ),
        theme,
    );

    let mut column = col()
        .w_full()
        .max_w(DETAIL_MAX_WIDTH)
        .gap(SPACE[5])
        .child(col().w_full().gap(SPACE[2]).child(header).child(toolbar));

    // Embedded zero-copy live VM viewport (#12) when running non-headless.
    if is_running && !vm.status.headless {
        column = column.child(build_embedded_viewport_card(app, vm, theme, ctx, false));
    }

    column
        .child(hardware_section)
        .child(folders_section)
        .child(network_section)
        .child(danger_section)
}

/// Full-window unified Theater mode for an active VM viewport.
fn build_theater_view(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;
    let vm_name = vm.config.name.clone();
    let is_paused = vm.status.state == "paused";
    let pause_vm = vm_name.clone();

    let bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .px(SPACE[3])
        .py(SPACE[1])
        .bg(s.surface_container_low)
        .child(
            row()
                .items_center()
                .gap(SPACE[2])
                .child(icon(
                    Icon::Monitor,
                    IconStyle::Filled,
                    SIZE.icon_s,
                    s.primary,
                ))
                .child(text(&vm.config.name, TypeStyle::TITLE_M, s.on_surface))
                .child(build_viewport_status_pills(app, &vm.config.name, theme)),
        )
        .child(
            row()
                .items_center()
                .gap(SPACE[1])
                .child(build_viewport_grab_button(app, &vm.config.name, theme, ctx))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(
                        NodeKey::named("theater-pause"),
                        if is_paused { "Resume" } else { "Pause" },
                    )
                    .lead_icon(if is_paused {
                        Icon::PlayArrow
                    } else {
                        Icon::Pause
                    })
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::TogglePauseVm(pause_vm.clone())),
                ))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("theater-console"), "Console")
                        .lead_icon(Icon::Terminal)
                        .tone(if app.serial_open {
                            ButtonTone::Tonal
                        } else {
                            ButtonTone::Outlined
                        })
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleSerialDrawer),
                ))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("theater-exit"), "Exit Expand")
                        .lead_icon(Icon::Close)
                        .tone(ButtonTone::Outlined)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleViewportTheater),
                )),
        );

    let mut root = col()
        .w_full()
        .h_full()
        .child(bar)
        .child(divider(Orientation::Horizontal, theme))
        .child(
            col()
                .flex_1()
                .w_full()
                .min_h(0.0)
                .p(Edges::all(SPACE[2]))
                .child(build_viewport_surface(app, vm, theme, true)),
        );

    if app.serial_open {
        root = root
            .child(divider(Orientation::Horizontal, theme))
            .child(build_serial_drawer(app, vm, theme, ctx));
    }

    root
}

/// Embedded live viewport card shown at the top of the VM detail view.
fn build_embedded_viewport_card(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
    theater: bool,
) -> Element<Msg> {
    let s = &theme.scheme;
    let grabbed = app.viewports.grabbed_vm.as_deref() == Some(vm.config.name.as_str());

    let hint = if grabbed {
        if app.viewports.pointer_locked {
            "Pointer locked • Right Ctrl + Alt to release"
        } else {
            "Input captured • Right Ctrl + Alt to release"
        }
    } else {
        "Click display to capture keyboard & mouse"
    };

    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(SPACE[2])
        .child(
            row()
                .items_center()
                .gap(SPACE[1])
                .child(build_viewport_status_pills(app, &vm.config.name, theme))
                .child(text(hint, TypeStyle::LABEL_S, s.on_surface_variant)),
        )
        .child(
            row()
                .items_center()
                .gap(SPACE[1])
                .child(build_viewport_grab_button(app, &vm.config.name, theme, ctx))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("viewport-expand"), "Expand")
                        .lead_icon(Icon::Monitor)
                        .tone(ButtonTone::Tonal)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleViewportTheater),
                )),
        );

    col()
        .w_full()
        .gap(SPACE[1])
        .p(Edges::all(SPACE[2]))
        .bg(s.surface_container)
        .rounded(RADII.lg)
        .smoothing(CORNER_SMOOTHING)
        .border(
            1.0,
            if grabbed {
                s.primary
            } else {
                s.outline_variant
            },
        )
        .child(header)
        .child(build_viewport_surface(app, vm, theme, theater))
}

fn build_viewport_status_pills(app: &CrucibleApp, vm_name: &str, theme: &Theme) -> Element<Msg> {
    let mut pills = row().items_center().gap(SPACE[1]);
    if app.viewports.is_connected(vm_name) {
        let (label, tone) = if app.viewports.is_dmabuf(vm_name) {
            ("DMA-BUF Zero-Copy", PillStatus::Primary)
        } else {
            ("2D Framebuffer", PillStatus::Neutral)
        };
        pills = pills.child(tag(label, None, tone, TagSize::S, theme));
    } else {
        pills = pills.child(tag(
            "Connecting display…",
            None,
            PillStatus::Attention,
            TagSize::S,
            theme,
        ));
    }
    if let Some((w, h)) = app.viewports.resolution(vm_name) {
        let res = format!("{w}×{h}");
        pills = pills.child(tag(&res, None, PillStatus::Neutral, TagSize::S, theme));
    }
    pills
}

fn build_viewport_grab_button(
    app: &CrucibleApp,
    vm_name: &str,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let grabbed = app.viewports.grabbed_vm.as_deref() == Some(vm_name);
    let locked = grabbed && app.viewports.pointer_locked;
    if locked {
        button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("viewport-release"), "Release")
                .tone(ButtonTone::Tonal)
                .size(ButtonSize::S)
                .on_click(|| Msg::ReleaseViewportGrab),
        )
    } else {
        let name = vm_name.to_owned();
        button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("viewport-lock-pointer"), "Lock Pointer")
                .tone(ButtonTone::Outlined)
                .size(ButtonSize::S)
                .on_click(move || Msg::GrabViewport {
                    vm: name.clone(),
                    lock_pointer: true,
                }),
        )
    }
}

/// Interactive zero-copy GPU texture surface rendering the live VM display.
fn build_viewport_surface(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    fill_height: bool,
) -> Element<Msg> {
    let s = &theme.scheme;
    let vm_name = vm.config.name.clone();
    let vm_drag = vm_name.clone();
    let vm_right = vm_name.clone();
    let vm_mid = vm_name.clone();
    let grabbed = app.viewports.grabbed_vm.as_deref() == Some(vm.config.name.as_str());

    let mut frame = box_()
        .id(viewport_surface_key(&vm.config.name))
        .semantic_role("region")
        .semantic_label(format!("Live display for {}", vm.config.name))
        .w_full()
        .bg(Rgba::from_rgb(0.04, 0.05, 0.06))
        .rounded(RADII.md)
        .smoothing(CORNER_SMOOTHING)
        .border(
            if grabbed { 2.0 } else { 1.0 },
            if grabbed {
                s.primary
            } else {
                s.outline_variant
            },
        )
        .on_drag_gesture(move |event| {
            Some(Msg::ViewportDrag {
                vm: vm_drag.clone(),
                event,
            })
        })
        .on_secondary_click(move || Msg::ViewportSecondaryClick {
            vm: vm_right.clone(),
        })
        .on_middle_click(move || Msg::ViewportMiddleClick { vm: vm_mid.clone() });

    frame = if fill_height {
        frame.flex_1().min_h(0.0)
    } else {
        frame.h(380.0)
    };

    if let Some(img_id) = app.viewports.image_id(&vm.config.name) {
        frame.child(
            image(
                img_id,
                ImageStyle {
                    fit: ImageFit::Contain,
                    ..ImageStyle::default()
                },
            )
            .w_full()
            .h_full()
            .rounded(RADII.md),
        )
    } else {
        frame.items_center().justify_center().child(
            col()
                .items_center()
                .gap(SPACE[1])
                .child(icon(
                    Icon::Monitor,
                    IconStyle::Outlined,
                    SIZE.icon_l,
                    s.on_surface_variant,
                ))
                .child(text(
                    "Waiting for guest framebuffer…",
                    TypeStyle::BODY_S,
                    s.on_surface_variant,
                )),
        )
    }
}

fn build_lifecycle_toolbar(
    vm: &VmSnapshot,
    is_running: bool,
    is_paused: bool,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mut bar = row().w_full().gap(SPACE[1]).items_center();

    if !is_running {
        let vm_start = vm.config.name.clone();
        let vm_2d = vm.config.name.clone();
        bar = bar
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("vm-start"), "Start")
                    .lead_icon(Icon::PlayArrow)
                    .tone(ButtonTone::Filled)
                    .on_click(move || Msg::StartVm {
                        vm: vm_start.clone(),
                        safe_2d: false,
                    }),
            ))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("vm-start-2d"), "Safe 2D")
                    .lead_icon(Icon::Monitor)
                    .tone(ButtonTone::Tonal)
                    .on_click(move || Msg::StartVm {
                        vm: vm_2d.clone(),
                        safe_2d: true,
                    }),
            ));
    } else {
        let vm_pause = vm.config.name.clone();
        let vm_stop = vm.config.name.clone();
        let vm_reset = vm.config.name.clone();
        let vm_fresh = vm.config.name.clone();
        let vm_safe_reboot = vm.config.name.clone();
        let is_ephemeral = vm.status.ephemeral;

        bar = bar
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(
                    NodeKey::named("vm-pause"),
                    if is_paused { "Resume" } else { "Pause" },
                )
                .lead_icon(if is_paused {
                    Icon::PlayArrow
                } else {
                    Icon::Pause
                })
                .tone(ButtonTone::Filled)
                .on_click(move || Msg::TogglePauseVm(vm_pause.clone())),
            ))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("vm-shutdown"), "Shut Down")
                    .lead_icon(Icon::PowerSettingsNew)
                    .tone(ButtonTone::Tonal)
                    .on_click(move || Msg::ShutdownVm(vm_stop.clone())),
            ))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("vm-reset"), "Force Reset")
                    .lead_icon(Icon::RestartAlt)
                    .tone(ButtonTone::Destructive)
                    .on_click(move || Msg::ResetVm {
                        vm: vm_reset.clone(),
                        recreate_ephemeral: false,
                        safe_2d: false,
                    }),
            ))
            .child_opt(is_ephemeral.then(|| {
                button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("vm-restart-fresh"), "Restart Fresh")
                        .lead_icon(Icon::Sync)
                        .tone(ButtonTone::Destructive)
                        .on_click(move || Msg::RequestDiscardEphemeral {
                            vm: vm_fresh.clone(),
                            safe_2d: false,
                        }),
                )
            }))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("vm-safe-2d-reboot"), "Safe 2D Reboot")
                    .tone(ButtonTone::Destructive)
                    .on_click(move || {
                        if is_ephemeral {
                            Msg::RequestDiscardEphemeral {
                                vm: vm_safe_reboot.clone(),
                                safe_2d: true,
                            }
                        } else {
                            Msg::ResetVm {
                                vm: vm_safe_reboot.clone(),
                                recreate_ephemeral: false,
                                safe_2d: true,
                            }
                        }
                    }),
            ));
    }

    bar
}

fn build_hardware_section(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    is_running: bool,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mut rows = Vec::new();

    // Graphics mode row (Auto 3D vs Safe 2D)
    let gfx_selected = match vm.config.graphics {
        GraphicsMode::Safe2d => Some(1),
        GraphicsMode::Auto | GraphicsMode::Venus | GraphicsMode::Virgl => Some(0),
    };
    let vm_gfx_auto = vm.config.name.clone();
    let vm_gfx_2d = vm.config.name.clone();
    let gfx_sub = match (is_running, vm.status.graphics_backend) {
        (true, Some(backend)) => format!("Active backend: {backend:?}"),
        _ => "3D acceleration (Venus / Virgl) enabled by default.".into(),
    };
    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("row-graphics")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Graphics acceleration", Some(&gfx_sub), false, theme),
            box_().w(188.0).child(segmented_animated(
                NodeKey::named("seg-graphics"),
                SegmentedStyle::Standard,
                gfx_selected,
                theme,
                ctx.anim,
                vec![
                    SegmentedItem::new()
                        .label("3D Auto")
                        .on_click(move || Msg::SetGraphicsMode {
                            vm: vm_gfx_auto.clone(),
                            mode: GraphicsMode::Auto,
                        }),
                    SegmentedItem::new()
                        .label("Safe 2D")
                        .on_click(move || Msg::SetGraphicsMode {
                            vm: vm_gfx_2d.clone(),
                            mode: GraphicsMode::Safe2d,
                        }),
                ],
            )),
        ],
    ));

    // Disk & Ephemeral Overlay row (for BootDiskImage VMs)
    if let Some(disk_path) = &vm.config.disk {
        let disk_label = short_path(disk_path);
        if vm.config.mode == CreationMode::BootDiskImage {
            let eph_on = if is_running {
                vm.status.ephemeral
            } else {
                app.ephemeral_enabled(vm)
            };
            let vm_eph = vm.config.name.clone();
            let sub = if vm.stale_overlay {
                format!(
                    "{disk_label}  •  Backing image rebuilt — boot ephemeral or recreate overlay"
                )
            } else if eph_on {
                format!("{disk_label}  •  Disposable qcow2 overlay (discarded on restart)")
            } else {
                format!("{disk_label}  •  Persistent qcow2 overlay (backing image stays read-only)")
            };
            rows.push(list_row(
                ListRow {
                    key: Some(NodeKey::named("row-ephemeral")),
                    selected: false,
                    on_click: None,
                    below: None,
                },
                theme,
                vec![
                    list_row_text("Ephemeral overlay", Some(&sub), false, theme),
                    row()
                        .gap(SPACE[1])
                        .items_center()
                        .child_opt(vm.stale_overlay.then(|| {
                            tag(
                                "Rebuilt",
                                Some(Icon::Sync),
                                PillStatus::Attention,
                                TagSize::S,
                                theme,
                            )
                        }))
                        .child(switch(
                            Switch {
                                key: NodeKey::named("switch-ephemeral"),
                                checked: eph_on,
                                disabled: false,
                            },
                            theme,
                            ctx.widgets(),
                            move || Msg::ToggleEphemeralPref(vm_eph.clone()),
                        )),
                ],
            ));
        } else {
            rows.push(list_row(
                ListRow {
                    key: Some(NodeKey::named("row-disk")),
                    selected: false,
                    on_click: None,
                    below: None,
                },
                theme,
                vec![list_row_text(
                    "Primary disk",
                    Some(&disk_label),
                    false,
                    theme,
                )],
            ));
        }
    }

    // ISO Media row (Insert / Eject ISO)
    let iso_sub = vm
        .config
        .iso
        .as_deref()
        .map(short_path)
        .unwrap_or_else(|| "No ISO attached".into());
    let vm_insert = vm.config.name.clone();
    let vm_eject = vm.config.name.clone();
    let has_iso = vm.config.iso.is_some();
    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("row-iso-media")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("CD-ROM / ISO media", Some(&iso_sub), false, theme),
            row()
                .gap(SPACE[0])
                .items_center()
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("btn-insert-iso"), "Insert ISO")
                        .tone(ButtonTone::Tonal)
                        .size(ButtonSize::S)
                        .on_click(move || Msg::PickInsertIso(vm_insert.clone())),
                ))
                .child_opt(has_iso.then(|| {
                    button(
                        theme,
                        ctx.widgets(),
                        Button::new(NodeKey::named("btn-eject-iso"), "Eject")
                            .tone(ButtonTone::Text)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::EjectIso(vm_eject.clone())),
                    )
                })),
        ],
    ));

    section(
        "Hardware & Media",
        SectionStyle::Group,
        list_group(ListFill::Container, theme, rows),
        theme,
    )
}

// ── Shared Folders (#11) ─────────────────────────────────────────────────────

fn build_shared_folders_section(
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mut rows = Vec::new();
    let qga_ready = vm.status.guest_agent;

    for folder in &vm.config.shared_folders {
        let vm_ro = vm.config.name.clone();
        let tag_ro = folder.tag.clone();
        let tag_copy = folder.tag.clone();
        let ro_copy = folder.readonly;
        let vm_mount = vm.config.name.clone();
        let tag_mount = folder.tag.clone();
        let ro_mount = folder.readonly;
        let vm_rm = vm.config.name.clone();
        let tag_rm = folder.tag.clone();

        let sub = format!(
            "{}  •  {}",
            folder.host_path.display(),
            if folder.readonly {
                "Read-only"
            } else {
                "Read-write"
            }
        );

        let share_active = qga_ready && vm.active_shares.contains(&folder.tag);
        let row_key = NodeKey::named("share-row").child(folder.tag.as_str());
        rows.push(list_row(
            ListRow {
                key: Some(row_key),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text(&folder.tag, Some(&sub), false, theme),
                row()
                    .gap(SPACE[0])
                    .items_center()
                    .child(button(
                        theme,
                        ctx.widgets(),
                        Button::new(
                            row_key.child("ro"),
                            if folder.readonly { "RO" } else { "RW" },
                        )
                        .tone(ButtonTone::Outlined)
                        .size(ButtonSize::S)
                        .on_click(move || Msg::ToggleSharedFolderRo {
                            vm: vm_ro.clone(),
                            tag: tag_ro.clone(),
                        }),
                    ))
                    .child(button(
                        theme,
                        ctx.widgets(),
                        Button::new(row_key.child("copy"), "Copy mount")
                            .lead_icon(Icon::ContentCopy)
                            .tone(ButtonTone::Tonal)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::CopyMountCommand {
                                tag: tag_copy.clone(),
                                readonly: ro_copy,
                            }),
                    ))
                    .child_opt(share_active.then(|| {
                        button(
                            theme,
                            ctx.widgets(),
                            Button::new(row_key.child("mount"), "Mount")
                                .lead_icon(Icon::FolderOpen)
                                .tone(ButtonTone::Tonal)
                                .size(ButtonSize::S)
                                .on_click(move || Msg::MountSharedFolderQga {
                                    vm: vm_mount.clone(),
                                    tag: tag_mount.clone(),
                                    readonly: ro_mount,
                                }),
                        )
                    }))
                    .child(button(
                        theme,
                        ctx.widgets(),
                        Button::new(row_key.child("rm"), "Remove")
                            .tone(ButtonTone::Text)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::RemoveSharedFolder {
                                vm: vm_rm.clone(),
                                tag: tag_rm.clone(),
                            }),
                    )),
            ],
        ));
    }

    let vm_add = vm.config.name.clone();
    let add_sub = if vm.config.shared_folders.is_empty() {
        "Share host directories at native speed via virtiofsd."
    } else {
        "Changes apply on next VM boot."
    };
    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("row-add-folder")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Add shared folder", Some(add_sub), false, theme),
            button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("btn-add-folder"), "Add Folder")
                    .lead_icon(Icon::Folder)
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::PickAddSharedFolder(vm_add.clone())),
            ),
        ],
    ));

    section(
        "Shared Folders",
        SectionStyle::Group,
        list_group(ListFill::Container, theme, rows),
        theme,
    )
}

// ── Networking (#11) ─────────────────────────────────────────────────────────

fn build_networking_section(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    is_running: bool,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mut rows = Vec::new();
    let online = vm.config.network.online;
    let vm_net = vm.config.name.clone();

    let net_sub = match (online, is_running) {
        (true, true) => "Online (passt) — changes apply on next VM boot.",
        (true, false) => "Online — rootless user-mode networking enabled.",
        (false, true) => "Configured offline — applies on next VM boot.",
        (false, false) => "Offline — virtual NIC disabled.",
    };

    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("row-net-online")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Networking (passt)", Some(net_sub), false, theme),
            switch(
                Switch {
                    key: NodeKey::named("switch-net-online"),
                    checked: online,
                    disabled: false,
                },
                theme,
                ctx.widgets(),
                move || Msg::ToggleNetworkOnline(vm_net.clone()),
            ),
        ],
    ));

    if online {
        // Auto SSH forward row
        let ssh_port = vm
            .config
            .network
            .port_forwards
            .iter()
            .find(|p| p.protocol == PortProtocol::Tcp && p.guest_port == 22)
            .map(|p| p.host_port);
        let vm_ssh = vm.config.name.clone();
        let ssh_sub = match ssh_port {
            Some(port) => format!("Forwarded on localhost:{port} → guest:22"),
            None => "Automatically forward host TCP port to guest SSH (port 22).".into(),
        };
        rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("row-auto-ssh")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("SSH forwarding", Some(&ssh_sub), false, theme),
                row()
                    .gap(SPACE[1])
                    .items_center()
                    .child_opt(ssh_port.map(|port| {
                        button(
                            theme,
                            ctx.widgets(),
                            Button::new(NodeKey::named("btn-copy-ssh"), "Copy SSH")
                                .lead_icon(Icon::ContentCopy)
                                .tone(ButtonTone::Tonal)
                                .size(ButtonSize::S)
                                .on_click(move || Msg::CopySshCommand(port)),
                        )
                    }))
                    .child(switch(
                        Switch {
                            key: NodeKey::named("switch-auto-ssh"),
                            checked: ssh_port.is_some(),
                            disabled: false,
                        },
                        theme,
                        ctx.widgets(),
                        move || Msg::ToggleAutoSsh(vm_ssh.clone()),
                    )),
            ],
        ));

        // Port forward chips + inline host:guest input
        let mut chip_row = row().w_full().gap(SPACE[0]).items_center();
        for pf in &vm.config.network.port_forwards {
            let proto = match pf.protocol {
                PortProtocol::Tcp => "tcp",
                PortProtocol::Udp => "udp",
            };
            let label = format!("{}:{}/{proto}", pf.host_port, pf.guest_port);
            let vm_rm = vm.config.name.clone();
            let host_port = pf.host_port;
            let protocol = pf.protocol;
            chip_row = chip_row.child(chip(
                theme,
                Chip {
                    key: NodeKey::named("pf-chip")
                        .child(proto)
                        .child(host_port.to_string()),
                    label,
                    icon: Some(Icon::Close),
                    kind: ChipKind::Tag,
                    selected: true,
                    on_click: Some(
                        (move || Msg::RemovePortForward {
                            vm: vm_rm.clone(),
                            host_port,
                            protocol,
                        })
                        .into(),
                    ),
                },
            ));
        }

        let vm_add_pf = vm.config.name.clone();
        let add_row = row()
            .w_full()
            .gap(SPACE[1])
            .items_center()
            .child(box_().flex_1().min_w(0.0).child(text_input(
                theme,
                ctx.interaction,
                &app.port_input,
                TextInput {
                    key: NodeKey::named("input-port-forward"),
                    placeholder: "host:guest or host:guest/udp (e.g. 8080:80)".into(),
                    lead_icon: Some(Icon::Lan),
                    radius: RADII.md,
                    error: app.port_input_error.clone(),
                    on_event: Some(Box::new(|ev| Some(Msg::PortInputEvent(ev.clone())))),
                },
            )))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("btn-add-port"), "Add")
                    .lead_icon(Icon::Add)
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::AddPortForward(vm_add_pf.clone())),
            ));

        let below_content = if vm.config.network.port_forwards.is_empty() {
            add_row
        } else {
            col().w_full().gap(SPACE[1]).child(chip_row).child(add_row)
        };

        rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("row-port-forwards")),
                selected: false,
                on_click: None,
                below: Some(below_content),
            },
            theme,
            vec![list_row_text(
                "Port forwards",
                Some("Click a chip to remove a rule."),
                false,
                theme,
            )],
        ));
    }

    section(
        "Networking",
        SectionStyle::Group,
        list_group(ListFill::Container, theme, rows),
        theme,
    )
}

// ── Serial Console Drawer (#11) ──────────────────────────────────────────────

fn build_serial_drawer(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;
    let status_pill = if app.serial_connected {
        tag("Live", None, PillStatus::Primary, TagSize::S, theme)
    } else if vm.status.serial_ready {
        tag("Ready", None, PillStatus::Neutral, TagSize::S, theme)
    } else {
        tag("Offline", None, PillStatus::Neutral, TagSize::S, theme)
    };

    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(SPACE[1])
        .child(
            row()
                .items_center()
                .gap(SPACE[1])
                .child(icon(
                    Icon::Terminal,
                    IconStyle::Outlined,
                    SIZE.icon_s,
                    s.on_surface_variant,
                ))
                .child(text(
                    format!("Serial Console — {}", vm.config.name),
                    TypeStyle::LABEL_L,
                    s.on_surface,
                ))
                .child(status_pill),
        )
        .child(
            row()
                .gap(SPACE[0])
                .items_center()
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("serial-copy"), "Copy")
                        .lead_icon(Icon::ContentCopy)
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .disabled(app.serial_lines.is_empty())
                        .on_click(|| Msg::CopySerialLog),
                ))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("serial-clear"), "Clear")
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .disabled(app.serial_lines.is_empty())
                        .on_click(|| Msg::ClearSerialLog),
                ))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("serial-close"), "Hide")
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleSerialDrawer),
                )),
        );

    let view = console_view(
        ConsoleView {
            key: serial_console_key(),
            lines: &app.serial_lines,
            extent: ScrollExtent::Fill,
            line_numbers: false,
            empty_text: Some("No serial output yet. Start the VM to stream serial.sock."),
            max_lines: 1000,
        },
        theme,
        ctx.widgets(),
    );

    col()
        .w_full()
        .h(SERIAL_DRAWER_HEIGHT)
        .flex_shrink(0.0)
        .bg(s.surface_container_low)
        .p(Edges::all(SPACE[2]))
        .gap(SPACE[1])
        .child(header)
        .child(view)
}

// ── New VM Creation Dialog (#10: 3 instant flows) ────────────────────────────

fn build_create_dialog(
    dialog: &CreateDialogState,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mode_idx = match dialog.mode {
        CreationMode::InstallFromIso => Some(0),
        CreationMode::LiveIso => Some(1),
        CreationMode::BootDiskImage => Some(2),
    };

    let mode_seg = segmented_animated(
        NodeKey::named("create-mode-seg"),
        SegmentedStyle::Veil,
        mode_idx,
        theme,
        ctx.anim,
        vec![
            SegmentedItem::new()
                .label("Install ISO")
                .on_click(|| Msg::CreateSetMode(CreationMode::InstallFromIso)),
            SegmentedItem::new()
                .label("Live ISO")
                .on_click(|| Msg::CreateSetMode(CreationMode::LiveIso)),
            SegmentedItem::new()
                .label("Disk Image")
                .on_click(|| Msg::CreateSetMode(CreationMode::BootDiskImage)),
        ],
    );

    let mode_hint = match dialog.mode {
        CreationMode::InstallFromIso => {
            "Creates a sparse qcow2 disk with 3D acceleration ON before first boot."
        }
        CreationMode::LiveIso => {
            "Throwaway session: no disk created, vanishes cleanly when closed."
        }
        CreationMode::BootDiskImage => {
            "Boot an existing .img or .qcow2 image (e.g. BuildStream / Mercury)."
        }
    };

    let media_label = dialog
        .media_path
        .as_deref()
        .map(short_path)
        .unwrap_or_else(|| match dialog.mode {
            CreationMode::BootDiskImage => "No disk image selected".into(),
            CreationMode::InstallFromIso | CreationMode::LiveIso => "No ISO selected".into(),
        });

    let mut form_rows = vec![list_row(
        ListRow {
            key: Some(NodeKey::named("create-media-row")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text(
                match dialog.mode {
                    CreationMode::BootDiskImage => "Disk image",
                    CreationMode::InstallFromIso | CreationMode::LiveIso => "ISO image",
                },
                Some(&media_label),
                false,
                theme,
            ),
            button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("create-pick-media"), "Browse…")
                    .lead_icon(Icon::FolderOpen)
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::CreatePickMedia),
            ),
        ],
    )];

    if dialog.mode != CreationMode::LiveIso {
        // vCPUs & RAM presets
        let vcpu_idx = match dialog.vcpus {
            2 => Some(0),
            4 => Some(1),
            8 => Some(2),
            _ => None,
        };
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-vcpus-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("vCPUs", None, false, theme),
                box_().w(180.0).child(segmented_animated(
                    NodeKey::named("create-vcpu-seg"),
                    SegmentedStyle::Veil,
                    vcpu_idx,
                    theme,
                    ctx.anim,
                    vec![
                        SegmentedItem::new()
                            .label("2")
                            .on_click(|| Msg::CreateSetVcpus(2)),
                        SegmentedItem::new()
                            .label("4")
                            .on_click(|| Msg::CreateSetVcpus(4)),
                        SegmentedItem::new()
                            .label("8")
                            .on_click(|| Msg::CreateSetVcpus(8)),
                    ],
                )),
            ],
        ));

        let ram_idx = match dialog.memory_mib {
            2048 => Some(0),
            4096 => Some(1),
            8192 => Some(2),
            _ => None,
        };
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-ram-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("Memory", None, false, theme),
                box_().w(210.0).child(segmented_animated(
                    NodeKey::named("create-ram-seg"),
                    SegmentedStyle::Veil,
                    ram_idx,
                    theme,
                    ctx.anim,
                    vec![
                        SegmentedItem::new()
                            .label("2 GiB")
                            .on_click(|| Msg::CreateSetMemory(2048)),
                        SegmentedItem::new()
                            .label("4 GiB")
                            .on_click(|| Msg::CreateSetMemory(4096)),
                        SegmentedItem::new()
                            .label("8 GiB")
                            .on_click(|| Msg::CreateSetMemory(8192)),
                    ],
                )),
            ],
        ));
    }

    if dialog.mode == CreationMode::InstallFromIso {
        let disk_idx = match dialog.disk_gib {
            20 => Some(0),
            32 => Some(1),
            64 => Some(2),
            _ => None,
        };
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-disk-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("Sparse qcow2 disk", None, false, theme),
                box_().w(210.0).child(segmented_animated(
                    NodeKey::named("create-disk-seg"),
                    SegmentedStyle::Veil,
                    disk_idx,
                    theme,
                    ctx.anim,
                    vec![
                        SegmentedItem::new()
                            .label("20 GiB")
                            .on_click(|| Msg::CreateSetDiskGib(20)),
                        SegmentedItem::new()
                            .label("32 GiB")
                            .on_click(|| Msg::CreateSetDiskGib(32)),
                        SegmentedItem::new()
                            .label("64 GiB")
                            .on_click(|| Msg::CreateSetDiskGib(64)),
                    ],
                )),
            ],
        ));
    }

    if dialog.mode == CreationMode::BootDiskImage {
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-ephemeral-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text(
                    "Ephemeral overlay",
                    Some("Temporary qcow2 backing overlay; Restart discards cleanly."),
                    false,
                    theme,
                ),
                switch(
                    Switch {
                        key: NodeKey::named("create-ephemeral-switch"),
                        checked: dialog.ephemeral_overlay,
                        disabled: false,
                    },
                    theme,
                    ctx.widgets(),
                    || Msg::CreateToggleEphemeral,
                ),
            ],
        ));
    }

    if dialog.mode != CreationMode::LiveIso {
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-boot-now-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("Boot immediately", None, false, theme),
                switch(
                    Switch {
                        key: NodeKey::named("create-boot-now-switch"),
                        checked: dialog.boot_now,
                        disabled: false,
                    },
                    theme,
                    ctx.widgets(),
                    || Msg::CreateToggleBootNow,
                ),
            ],
        ));
    }

    let mut content: Vec<Element<Msg>> = vec![mode_seg];
    if dialog.mode != CreationMode::LiveIso {
        content.push(text_input(
            theme,
            ctx.interaction,
            &dialog.name,
            TextInput {
                key: create_name_key(),
                placeholder: "VM name (e.g. fedora-42 or mercury)".into(),
                lead_icon: Some(Icon::DesktopWindows),
                radius: RADII.md,
                error: dialog.name_error.clone(),
                on_event: Some(Box::new(|ev| Some(Msg::CreateNameInput(ev.clone())))),
            },
        ));
    }
    content.push(list_group(ListFill::Veil, theme, form_rows));

    let submit_label = match (dialog.mode, dialog.boot_now) {
        (CreationMode::LiveIso, _) => "Boot Live ISO",
        (_, true) => "Create & Boot",
        (_, false) => "Create VM",
    };

    let card = dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("create-vm-dialog"),
            icon: Some(Icon::Add),
            title: "New Virtual Machine".into(),
            subtitle: None,
            body: Some(mode_hint.into()),
            width: Some(520.0),
            content,
            actions: vec![
                button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("create-cancel"), "Cancel")
                        .tone(ButtonTone::Tonal)
                        .on_click(|| Msg::CloseCreateDialog),
                ),
                button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("create-submit"), submit_label)
                        .tone(ButtonTone::Filled)
                        .disabled(dialog.media_path.is_none())
                        .on_click(|| Msg::CreateSubmit),
                ),
            ],
        },
    );

    scrim()
        .id(NodeKey::named("create-vm-scrim"))
        .overlay()
        .items_center()
        .justify_center()
        .on_click(|| Msg::CloseCreateDialog)
        .child(card)
}

// ── Delete Confirmation & Overlays ───────────────────────────────────────────

fn build_pending_confirm(
    pending: &PendingConfirm,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let (key, icon_glyph, title, body, confirm_label) = match pending {
        PendingConfirm::DeleteVm(vm) => (
            NodeKey::named("delete-vm-confirm"),
            Icon::Delete,
            format!("Delete '{vm}'?"),
            "This stops the VM if running and permanently deletes its configuration and disk images."
                .to_owned(),
            "Delete VM".to_owned(),
        ),
        PendingConfirm::DiscardEphemeral { vm, safe_2d } => (
            NodeKey::named("discard-ephemeral-confirm"),
            Icon::RestartAlt,
            if *safe_2d {
                format!("Reboot '{vm}' in Safe 2D?")
            } else {
                format!("Restart '{vm}' fresh?")
            },
            "This VM is running with a disposable ephemeral overlay. Restarting will stop the guest and discard all uncommitted session state."
                .to_owned(),
            if *safe_2d {
                "Discard & Reboot 2D".to_owned()
            } else {
                "Discard & Restart".to_owned()
            },
        ),
    };

    confirm_dialog(
        theme,
        ctx.widgets(),
        ConfirmDialog {
            key,
            icon: Some(icon_glyph),
            title,
            body,
            cancel_label: "Cancel".into(),
            confirm_label,
            destructive: true,
            on_cancel: (|| Msg::CancelConfirm).into(),
            on_dismiss: Some((|| Msg::CancelConfirm).into()),
            on_confirm: (|| Msg::ConfirmPending).into(),
        },
    )
}

fn build_drop_overlay(theme: &Theme) -> Element<Msg> {
    let card = dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("drop-target-card"),
            icon: Some(Icon::Download),
            title: "Drop ISO or Disk Image".into(),
            subtitle: None,
            body: Some(
                "Release to create an Install ISO, Live ISO, or Ephemeral Disk Image VM.".into(),
            ),
            width: Some(420.0),
            content: Vec::new(),
            actions: Vec::new(),
        },
    );
    scrim()
        .id(NodeKey::named("drop-target-scrim"))
        .overlay()
        .items_center()
        .justify_center()
        .child(card)
}

fn build_toast_overlay(
    toast: &ToastNotice,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let card = toast_card(
        theme,
        ctx.interaction,
        ctx.anim,
        ToastCard {
            key: NodeKey::named("crucible-toast"),
            variant: if toast.is_error {
                ToastVariant::Critical
            } else {
                ToastVariant::Standard
            },
            identity: Some(ToastIdentity::AppIcon(if toast.is_error {
                Icon::Error
            } else {
                Icon::CheckCircle
            })),
            title: Some(toast.title.clone()),
            body: toast.body.clone(),
            on_dismiss: Some((|| Msg::DismissToast).into()),
            ..ToastCard::default()
        },
    );

    box_()
        .overlay()
        .w_full()
        .h_full()
        .p(Edges::all(SPACE[3]))
        .items_end()
        .justify_end()
        .child(
            box_()
                .rounded(RADII.lg)
                .smoothing(CORNER_SMOOTHING)
                .child(card),
        )
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn vm_status_badge(state: &str) -> (&'static str, PillStatus) {
    match state {
        "running" => ("Running", PillStatus::Primary),
        "paused" => ("Paused", PillStatus::Attention),
        "starting" => ("Starting", PillStatus::Attention),
        _ => ("Stopped", PillStatus::Neutral),
    }
}

fn short_path(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}
