//! Edge-to-edge VM Display workspace (Libadwaita GNOME Boxes `libmks` / UTM style).
//!
//! Composes [`triton_kit::NavigationView`] (automatic Back button, `Alt+Left` /
//! mouse-back navigation, directional spring transition, true-centered
//! `HeaderBar`, and `ToolbarStyle::FloatingHud` + `FullscreenChrome::AutoHide`
//! in fullscreen) with engine-anchored popover menus and `Material::Glass`
//! [`triton_kit::Tooltip`]s.

use triton_design::color::Scheme;
use triton_design::icon::{Icon, IconStyle};
use triton_design::shape::{Density, SIZE, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{
    Edges, Element, ImageFit, ImageStyle, NodeKey, OverlayPlacement, ViewContext, box_, col, icon,
    image, row, text,
};
use triton_kit::{
    Button, ButtonSize, ButtonTone, ConsoleView, FullscreenChrome, IconButton, Menu,
    NavigationView, Orientation, PillStatus, StatusPage, StatusTone, TagSize, Theme, ToolbarStyle,
    Tooltip, button, console_view, divider, icon_button, keycap, loading_state, navigation_view,
    status_page, tag, with_popover_menu, with_tooltip,
};

use super::dialogs::{
    build_checkpoints_menu_entries, build_display_menu_entries, build_power_menu_entries,
    build_send_keys_menu_entries,
};
use super::{
    checkpoints_menu_trigger_key, display_menu_trigger_key, format_gib, power_menu_trigger_key,
    send_keys_trigger_key, serial_console_key, viewport_surface_key, vm_mode_icon, vm_mode_label,
    vm_status_badge,
};
use crate::gui::state::{ActiveMenu, CrucibleApp, Msg, PrefsTab};
use crate::gui::viewport::DisplayScaleMode;
use crate::gui::watcher::VmSnapshot;

/// Collapsible serial console drawer height in logical px.
const SERIAL_DRAWER_HEIGHT: f32 = 220.0;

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
        content = content
            .child(divider(Orientation::Horizontal, theme))
            .child(build_serial_drawer(app, vm, theme, ctx));
    }

    let is_fullscreen = app.fullscreen || ctx.window_fullscreen;
    let bar_pinned = app.active_menu.is_some() || app.prefs_dialog.is_some();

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
    .toolbar_style(if is_fullscreen {
        ToolbarStyle::FloatingHud
    } else {
        ToolbarStyle::Flat
    })
    .fullscreen_chrome(if bar_pinned {
        FullscreenChrome::AlwaysShow
    } else {
        FullscreenChrome::AutoHide
    });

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
    if is_active && vm.status.ephemeral {
        nav = nav.header_start(tag(
            "Ephemeral",
            None,
            PillStatus::Neutral,
            TagSize::S,
            theme,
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

    // Trailing icon toolbar with engine-anchored popovers and Glass tooltips.
    if has_display {
        let fs_key = NodeKey::named("display-fullscreen-toggle");
        nav = nav.header_end(with_tooltip(
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(
                    fs_key,
                    if is_fullscreen {
                        Icon::CloseFullscreen
                    } else {
                        Icon::OpenInFull
                    },
                )
                .toggled(is_fullscreen)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleFullscreen),
            ),
            fs_key,
            Tooltip::new(if is_fullscreen {
                "Exit fullscreen"
            } else {
                "Fullscreen"
            })
            .placement(OverlayPlacement::BottomCenter),
            theme,
            ctx,
        ));

        let display_open = app.active_menu == Some(ActiveMenu::Display);
        let display_btn = with_popover_menu(
            with_tooltip(
                icon_button(
                    theme,
                    ctx.widgets(),
                    IconButton::new(display_menu_trigger_key(), Icon::Monitor)
                        .toggled(display_open)
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleMenu(ActiveMenu::Display)),
                ),
                display_menu_trigger_key(),
                Tooltip::new("Display & scaling").placement(OverlayPlacement::BottomCenter),
                theme,
                ctx,
            ),
            display_open,
            OverlayPlacement::BottomEnd,
            Menu {
                key: NodeKey::named("menu-display"),
                width: 252.0,
                entries: build_display_menu_entries(app, vm),
            },
            || Msg::CloseMenu,
            theme,
        );
        nav = nav.header_end(display_btn);

        let keys_open = app.active_menu == Some(ActiveMenu::SendKeys);
        let keys_btn = with_popover_menu(
            with_tooltip(
                icon_button(
                    theme,
                    ctx.widgets(),
                    IconButton::new(send_keys_trigger_key(), Icon::Keyboard)
                        .toggled(keys_open)
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleMenu(ActiveMenu::SendKeys)),
                ),
                send_keys_trigger_key(),
                Tooltip::new("Send key combination").placement(OverlayPlacement::BottomCenter),
                theme,
                ctx,
            ),
            keys_open,
            OverlayPlacement::BottomEnd,
            Menu {
                key: NodeKey::named("menu-send-keys"),
                width: 232.0,
                entries: build_send_keys_menu_entries(),
            },
            || Msg::CloseMenu,
            theme,
        );
        nav = nav.header_end(keys_btn);
    }

    if is_active && vm.cua_ready {
        let cp_open = app.active_menu == Some(ActiveMenu::Checkpoints);
        let cp_btn = with_popover_menu(
            with_tooltip(
                icon_button(
                    theme,
                    ctx.widgets(),
                    IconButton::new(checkpoints_menu_trigger_key(), Icon::Sync)
                        .toggled(cp_open)
                        .tone(ButtonTone::Text)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleMenu(ActiveMenu::Checkpoints)),
                ),
                checkpoints_menu_trigger_key(),
                Tooltip::new("Checkpoints & CUA").placement(OverlayPlacement::BottomCenter),
                theme,
                ctx,
            ),
            cp_open,
            OverlayPlacement::BottomEnd,
            Menu {
                key: NodeKey::named("menu-checkpoints"),
                width: 256.0,
                entries: build_checkpoints_menu_entries(vm),
            },
            || Msg::CloseMenu,
            theme,
        );
        nav = nav.header_end(cp_btn);
    }

    let serial_key = NodeKey::named("display-serial-toggle");
    nav = nav.header_end(with_tooltip(
        icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(serial_key, Icon::Terminal)
                .toggled(app.serial_open)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleSerialDrawer),
        ),
        serial_key,
        Tooltip::new("Serial console").placement(OverlayPlacement::BottomCenter),
        theme,
        ctx,
    ));

    let power_open = app.active_menu == Some(ActiveMenu::Power);
    let power_btn = with_popover_menu(
        with_tooltip(
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(power_menu_trigger_key(), Icon::PowerSettingsNew)
                    .toggled(power_open)
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ToggleMenu(ActiveMenu::Power)),
            ),
            power_menu_trigger_key(),
            Tooltip::new("Power & lifecycle").placement(OverlayPlacement::BottomCenter),
            theme,
            ctx,
        ),
        power_open,
        OverlayPlacement::BottomEnd,
        Menu {
            key: NodeKey::named("menu-power"),
            width: 232.0,
            entries: build_power_menu_entries(vm),
        },
        || Msg::CloseMenu,
        theme,
    );
    nav = nav.header_end(power_btn);

    let prefs_vm = vm.config.name.clone();
    let prefs_key = NodeKey::named("display-prefs-open");
    nav = nav.header_end(with_tooltip(
        icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(prefs_key, Icon::Settings)
                .toggled(app.prefs_dialog.is_some())
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::OpenPrefs {
                    vm: prefs_vm.clone(),
                    tab: PrefsTab::Resources,
                }),
        ),
        prefs_key,
        Tooltip::new("VM Preferences")
            .shortcut("Ctrl+,")
            .placement(OverlayPlacement::BottomCenter),
        theme,
        ctx,
    ));

    navigation_view(theme, ctx, nav)
}

fn build_display_canvas(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let is_active = vm.status.state == "running" || vm.status.state == "paused";

    // Running with embedded zero-copy D-Bus display: edge-to-edge GPU surface.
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
            let dark_screen = Theme::dark();
            frame = frame.items_center().justify_center().child(loading_state(
                "Connecting…",
                &dark_screen,
                ctx.anim,
            ));
        }

        return frame;
    }

    // Running headless: calm centered StatusPage with Serial shortcut.
    if is_active && vm.status.headless {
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

    // Starting: calm loading canvas so clicking a VM card never flashes a redundant Start CTA.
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
                .child(text("Serial", TypeStyle::LABEL_L, s.on_surface)),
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
        .h(SERIAL_DRAWER_HEIGHT)
        .flex_shrink(0.0)
        .bg(s.surface_container_low)
        .p(Edges::all(SPACE[2]))
        .gap(SPACE[1])
        .child(header)
        .child(view)
}
