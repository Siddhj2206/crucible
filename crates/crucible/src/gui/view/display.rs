//! Guest viewport, serial output and a single anchored machine menu.
use triton_design::color::Scheme;
use triton_design::icon::{Icon, IconStyle};
use triton_design::shape::{Density, SIZE, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{
    Edges, Element, ImageFit, ImageStyle, NodeKey, OverlayPlacement, ViewContext, box_, col, icon,
    image, row, text,
};
use triton_kit::{
    Button, ButtonSize, ButtonTone, ConsoleView, FullscreenChrome, IconButton, Menu, MenuEntry,
    MenuItem, NavigationView, Orientation, PillStatus, StatusPage, StatusTone, TagSize, Theme,
    ToolbarStyle, Tooltip, button, console_view, divider, icon_button, keycap, loading_state,
    navigation_view, status_page, tag, with_popover_menu, with_tooltip,
};

use super::dialogs::{
    build_display_menu_entries, build_power_menu_entries, build_send_keys_menu_entries,
};
use super::{
    format_gib, serial_console_key, viewport_surface_key, vm_mode_icon, vm_mode_label,
    vm_status_badge,
};
use crate::gui::state::{ActiveMenu, CrucibleApp, Msg, PrefsTab};
use crate::gui::viewport::DisplayScaleMode;
use crate::gui::watcher::VmSnapshot;

fn serial_height(height: f32, window: u32) -> f32 {
    height.clamp(120., (window as f32 - 140.).max(120.))
}

pub(super) fn build_vm_display_page(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let is_active = vm.status.state == "running" || vm.status.state == "paused";
    let has_display = is_active && !vm.status.headless && vm.status.embedded_display;
    let grabbed = app.viewports.grabbed_vm.as_deref() == Some(vm.config.name.as_str());
    let (status_label, status_tone) = vm_status_badge(&vm.status.state);

    let mut content = col()
        .w_full()
        .h_full()
        .flex_1()
        .min_h(0.0)
        .child(build_display_canvas(app, vm, theme, ctx));

    if app.serial_open {
        let height = ctx.logical_size.1;
        let handle = box_()
            .id(NodeKey::named("serial-resize"))
            .w_full()
            .h(24.)
            .flex_shrink(0.)
            .cursor(triton_engine::ui::CursorShape::NsResize)
            .items_center()
            .justify_center()
            .bg(theme.scheme.surface_container_low)
            .child(
                box_()
                    .w(44.)
                    .h(4.)
                    .rounded(2.)
                    .bg(theme.scheme.on_surface_variant),
            )
            .on_drag_gesture(move |event| {
                Some(Msg::ResizeSerial(serial_height(
                    height as f32 - event.pos.1 - 12.,
                    height,
                )))
            });
        content = content
            .child(divider(Orientation::Horizontal, theme))
            .child(handle)
            .child(build_serial_drawer(app, vm, theme, ctx));
    }

    let mut nav = NavigationView::new(
        NodeKey::named("crucible-nav-view"),
        &vm.config.name,
        app.nav.depth(),
        content,
        || Msg::GoLibrary,
    )
    .density(Density::Compact)
    .pop_on_escape(false)
    .show_window_controls(true)
    .toolbar_style(ToolbarStyle::Flat)
    .fullscreen_chrome(FullscreenChrome::AlwaysShow);

    // Leading status & input-grab indicators (after NavigationView's automatic Back button).
    if vm.status.state != "running" {
        let (label, tone) = if vm.status.state == "starting"
            || (vm.status.state == "stopped" && app.launching_vms.contains(&vm.config.name))
        {
            ("Starting", PillStatus::Neutral)
        } else {
            (status_label, status_tone)
        };
        nav = nav.header_start(tag(label, None, tone, TagSize::S, theme));
    }
    if is_active && vm.status.ephemeral && !grabbed && !vm.graphics_error {
        nav = nav.header_start(tag(
            "Ephemeral",
            None,
            PillStatus::Neutral,
            TagSize::S,
            theme,
        ));
    }
    if vm.graphics_error && !grabbed {
        let name = vm.config.name.clone();
        nav = nav.header_start(button(
            theme,
            ctx.widgets(),
            Button::new("graphics-warning", "Graphics error")
                .tone(ButtonTone::Tonal)
                .size(ButtonSize::S)
                .on_click(move || Msg::OpenPrefs {
                    vm: name.clone(),
                    tab: PrefsTab::Session,
                }),
        ));
    }
    if grabbed {
        nav = nav.header_start(
            row()
                .items_center()
                .gap(SPACE[0])
                .child(keycap("Right Ctrl", theme))
                .child(keycap("Alt", theme))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("header-release-grab"), "Release")
                        .tone(ButtonTone::Tonal)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ReleaseViewportGrab),
                )),
        );
    }

    let key = NodeKey::named("machine-menu-trigger");
    let open = app.active_menu.is_some();
    let trigger = icon_button(
        theme,
        ctx.widgets(),
        IconButton::new(key, Icon::MoreHoriz)
            .toggled(open)
            .tone(ButtonTone::Text)
            .size(ButtonSize::S)
            .on_click(|| Msg::ToggleMenu(ActiveMenu::Machine)),
    );
    let trigger = with_tooltip(
        trigger,
        key,
        Tooltip::new("Machine controls").placement(OverlayPlacement::BottomEnd),
        theme,
        ctx,
    );
    let menu = Menu {
        key: NodeKey::named("machine-menu"),
        width: 248.,
        entries: if open {
            machine_menu(app, vm, has_display)
        } else {
            Vec::new()
        },
    };
    nav = nav.header_end(with_popover_menu(
        trigger,
        open,
        OverlayPlacement::BottomEnd,
        menu,
        || Msg::CloseMenu,
        theme,
    ));
    navigation_view(theme, ctx, nav)
}

fn machine_menu(app: &CrucibleApp, vm: &VmSnapshot, has_display: bool) -> Vec<MenuEntry<Msg>> {
    let item = |label: &'static str, glyph: Icon, msg: Msg| {
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("guest-command").child(label),
            label: label.into(),
            icon: Some(glyph),
            leads_on: matches!(msg, Msg::ToggleMenu(_)) && glyph != Icon::ArrowBack,
            on_click: Some((move || msg.clone()).into()),
            ..Default::default()
        })
    };
    let mut entries = Vec::new();
    let name = &vm.config.name;
    match app.active_menu {
        Some(ActiveMenu::Display | ActiveMenu::SendKeys | ActiveMenu::Power) => {
            entries.push(item(
                "Back",
                Icon::ArrowBack,
                Msg::ToggleMenu(ActiveMenu::Machine),
            ));
            entries.push(MenuEntry::Separator);
            entries.extend(match app.active_menu {
                Some(ActiveMenu::Display) => build_display_menu_entries(app, vm),
                Some(ActiveMenu::SendKeys) => build_send_keys_menu_entries(),
                _ => build_power_menu_entries(vm),
            });
        }
        _ => {
            if has_display {
                entries.push(item(
                    "Display",
                    Icon::Monitor,
                    Msg::ToggleMenu(ActiveMenu::Display),
                ));
                entries.push(item(
                    "Send keys",
                    Icon::Keyboard,
                    Msg::ToggleMenu(ActiveMenu::SendKeys),
                ));
            }
            entries.push(item(
                if app.serial_open {
                    "Hide serial console"
                } else {
                    "Serial console"
                },
                Icon::Terminal,
                Msg::ToggleSerialDrawer,
            ));
            if vm.cua_ready {
                entries.push(item(
                    "Take screenshot",
                    Icon::Crop,
                    Msg::TakeScreenshot(name.clone()),
                ));
            }
            entries.push(MenuEntry::Separator);
            entries.push(item(
                if vm.cua_ready {
                    "Session and checkpoints"
                } else {
                    "Properties"
                },
                Icon::Settings,
                Msg::OpenPrefs {
                    vm: name.clone(),
                    tab: PrefsTab::Session,
                },
            ));
            entries.push(item(
                "Power",
                Icon::PowerSettingsNew,
                Msg::ToggleMenu(ActiveMenu::Power),
            ));
        }
    }
    entries
}

fn build_display_canvas(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let is_active = vm.status.state == "running" || vm.status.state == "paused";

    // Running with embedded native display socket: edge-to-edge GPU surface.
    if is_active && !vm.status.headless && vm.status.embedded_display {
        let vm_drag = vm.config.name.clone();
        let fit = match app.viewports.scale_mode {
            DisplayScaleMode::Fit => ImageFit::Contain,
            DisplayScaleMode::Fill => ImageFit::Fill,
        };

        let mut frame = box_()
            .id(viewport_surface_key(&vm.config.name))
            .semantic_role("region")
            .semantic_label(format!("Live display for {}", vm.config.name))
            .flex_1()
            .w_full()
            .min_h(0.0)
            .clip()
            .bg(Scheme::DARK.surface_container_lowest)
            .on_drag_gesture(move |event| {
                Some(Msg::ViewportDrag {
                    vm: vm_drag.clone(),
                    event,
                })
            });

        if let Some(img_id) = app.viewports.image_id(&vm.config.name) {
            frame = frame.child(
                image(
                    img_id,
                    ImageStyle {
                        fit,
                        ..ImageStyle::default()
                    },
                )
                .w_full()
                .h_full(),
            );
            if let Some(cur) = app.viewports.cursor_overlay(&vm.config.name) {
                frame = frame.child(
                    image(
                        cur.image_id,
                        ImageStyle {
                            fit: ImageFit::Fill,
                            ..ImageStyle::default()
                        },
                    )
                    .absolute()
                    .inset_xy(cur.left, cur.top)
                    .w(cur.width)
                    .h(cur.height),
                );
            }
        } else {
            return status_page(
                theme,
                StatusPage::new(if vm.cua_ready {
                    "Waiting for guest display"
                } else {
                    "Waiting for the virtual machine"
                })
                .icon(Icon::Monitor)
                .description(if vm.cua_ready {
                    "The machine is running but has not sent a frame yet."
                } else {
                    "The display and session controls are not ready."
                })
                .action(button(
                    theme,
                    ctx.widgets(),
                    Button::new(
                        "wait-serial",
                        if app.serial_open {
                            "Hide serial log"
                        } else {
                            "Show serial log"
                        },
                    )
                    .tone(ButtonTone::Tonal)
                    .on_click(|| Msg::ToggleSerialDrawer),
                )),
            );
        }

        return frame;
    }

    // Running headless: calm centered StatusPage with Serial shortcut.
    if is_active && (vm.status.headless || !vm.status.embedded_display) {
        return status_page(
            theme,
            StatusPage::new("Headless")
                .icon(Icon::Terminal)
                .tone(StatusTone::Accent)
                .description("This VM is running without a graphical display.")
                .action(button(
                    theme,
                    ctx.widgets(),
                    Button::new(
                        NodeKey::named("headless-open-serial"),
                        if app.serial_open {
                            "Hide Serial"
                        } else {
                            "Open Serial"
                        },
                    )
                    .lead_icon(Icon::Terminal)
                    .tone(ButtonTone::Filled)
                    .on_click(|| Msg::ToggleSerialDrawer),
                )),
        );
    }

    // Show progress as soon as the launch worker starts.
    if !is_active && (vm.status.state == "starting" || app.launching_vms.contains(&vm.config.name))
    {
        let dark_screen = Theme::dark();
        return box_()
            .flex_1()
            .w_full()
            .min_h(0.0)
            .bg(Scheme::DARK.surface_container_lowest)
            .items_center()
            .justify_center()
            .child(loading_state("Starting…", &dark_screen, ctx.anim));
    }

    // Stopped state: clean StatusPage launcher canvas.
    let vm_start = vm.config.name.clone();
    let vm_2d = vm.config.name.clone();
    let vm_prefs = vm.config.name.clone();
    let summary = format!(
        "{}  ·  {} vCPU  ·  {}",
        vm_mode_label(vm.config.mode),
        vm.config.vcpus,
        format_gib(vm.config.memory_mib),
    );

    status_page(
        theme,
        StatusPage::new(&vm.config.name)
            .icon(vm_mode_icon(vm.config.mode))
            .description(summary)
            .action(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("stopped-start-vm"), "Start")
                    .lead_icon(Icon::PlayArrow)
                    .tone(ButtonTone::Filled)
                    .on_click(move || Msg::StartVm {
                        vm: vm_start.clone(),
                        safe_2d: false,
                    }),
            ))
            .action(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("stopped-start-2d"), "Safe 2D")
                    .lead_icon(Icon::Monitor)
                    .tone(ButtonTone::Tonal)
                    .on_click(move || Msg::StartVm {
                        vm: vm_2d.clone(),
                        safe_2d: true,
                    }),
            ))
            .action(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("stopped-prefs"), "Preferences")
                    .lead_icon(Icon::Settings)
                    .tone(ButtonTone::Text)
                    .on_click(move || Msg::OpenPrefs {
                        vm: vm_prefs.clone(),
                        tab: PrefsTab::Resources,
                    }),
            )),
    )
}

fn build_serial_drawer(
    app: &CrucibleApp,
    _vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;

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
                    if app.serial_connected {
                        "Serial · Live"
                    } else {
                        "Serial log"
                    },
                    TypeStyle::LABEL_L,
                    s.on_surface,
                )),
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
                .child(icon_button(
                    theme,
                    ctx.widgets(),
                    IconButton::new(NodeKey::named("serial-close"), Icon::Close)
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleSerialDrawer),
                )),
        );

    let view = console_view(
        ConsoleView {
            key: serial_console_key(),
            lines: &app.serial_lines,
            extent: triton_kit::ScrollExtent::Fill,
            line_numbers: false,
            empty_text: Some("No output"),
            max_lines: 1000,
        },
        theme,
        ctx.widgets(),
    );

    col()
        .w_full()
        .h(serial_height(app.serial_height, ctx.logical_size.1))
        .flex_shrink(0.0)
        .bg(s.surface_container_low)
        .p(Edges::all(SPACE[2]))
        .gap(SPACE[1])
        .child(header)
        .child(view)
}
