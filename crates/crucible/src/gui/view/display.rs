//! Edge-to-edge VM Display workspace (Libadwaita GNOME Boxes `libmks` / UTM style).
//!
//! The VM display fills the entire window beneath a minimal 48px header bar:
//! - Left: `←` Back to Library, VM name, quiet active state indicator.
//! - Center: Input-capture release hint (shown ONLY while input is captured).
//! - Right: Compact icon buttons for Display/Resize menu, Send Keys menu,
//!   Serial Console toggle, Power menu, and VM Preferences modal.

use triton_design::color::Scheme;
use triton_design::icon::{Icon, IconStyle};
use triton_design::material::Material;
use triton_design::shape::{SIZE, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{
    Edges, Element, ImageFit, ImageStyle, NodeKey, SubtreeTransform, ViewContext, box_, col, icon,
    image, row, text,
};
use triton_kit::{
    Button, ButtonSize, ButtonTone, ConsoleView, IconButton, Orientation, PillStatus, TagSize,
    Theme, button, console_view, divider, icon_button, keycap, loading_state, panel, tag,
};

use super::{
    display_menu_trigger_key, format_gib, power_menu_trigger_key, send_keys_trigger_key,
    serial_console_key, viewport_surface_key, vm_mode_icon, vm_mode_label, vm_status_badge,
};
use crate::gui::state::{ActiveMenu, CrucibleApp, Msg, PrefsTab};
use crate::gui::viewport::DisplayScaleMode;
use crate::gui::watcher::VmSnapshot;

/// Minimal header bar height in logical px.
const DISPLAY_HEADER_HEIGHT: f32 = 48.0;
/// Collapsible serial console drawer height in logical px.
const SERIAL_DRAWER_HEIGHT: f32 = 220.0;

pub(super) fn build_vm_display_page(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let canvas = build_display_canvas(app, vm, theme, ctx);

    if app.fullscreen {
        let mut base = col().w_full().h_full().child(canvas);
        if app.serial_open {
            base = base
                .child(divider(Orientation::Horizontal, theme))
                .child(build_serial_drawer(app, vm, theme, ctx));
        }

        let bar_pinned = app.active_menu.is_some() || app.prefs_dialog.is_some();
        let progress = if bar_pinned {
            1.0
        } else {
            app.fullscreen_bar_anim.sample(ctx.now).value
        };
        let show_bar = bar_pinned || app.fullscreen_bar_revealed || progress > 0.001;

        // 2 px top-edge reveal strip (matches Triton's `BAR_REVEAL_EDGE_HEIGHT`).
        let reveal_edge = box_()
            .id(NodeKey::named("fullscreen-bar-hotzone"))
            .overlay()
            .w_full()
            .h(2.0)
            .on_hover(Msg::SetFullscreenBarRevealed);

        let mut root = box_().w_full().h_full().child(base).child(reveal_edge);

        if show_bar {
            let header = build_display_header(app, vm, theme, ctx);
            let slide = SubtreeTransform {
                translate_y: -DISPLAY_HEADER_HEIGHT * (1.0 - progress),
                opacity: progress.clamp(0.0, 1.0),
                ..SubtreeTransform::IDENTITY
            };
            let floating_bar = box_()
                .id(NodeKey::named("fullscreen-bar-overlay"))
                .overlay()
                .w_full()
                .h(DISPLAY_HEADER_HEIGHT)
                .transform(slide)
                .on_hover(Msg::SetFullscreenBarRevealed)
                .child(
                    panel(Material::Glass, 0.0, theme)
                        .w_full()
                        .h(DISPLAY_HEADER_HEIGHT)
                        .child(header),
                );
            root = root.child(floating_bar);
        }

        return root;
    }

    let header = build_display_header(app, vm, theme, ctx);
    let mut page = col().w_full().h_full().child(header).child(canvas);

    if app.serial_open {
        page = page
            .child(divider(Orientation::Horizontal, theme))
            .child(build_serial_drawer(app, vm, theme, ctx));
    }

    page
}

fn build_display_header(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;
    let is_active = vm.status.state == "running" || vm.status.state == "paused";
    let has_display = is_active && !vm.status.headless && vm.status.embedded_display;
    let grabbed = app.viewports.grabbed_vm.as_deref() == Some(vm.config.name.as_str());
    let (status_label, status_tone) = vm_status_badge(&vm.status.state);

    // Left: Back to Library + VM Name (only show status badge when not running normally)
    let mut left = row()
        .items_center()
        .gap(SPACE[1])
        .child(icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(NodeKey::named("display-back"), Icon::ArrowBack)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::GoLibrary),
        ))
        .child(text(&vm.config.name, TypeStyle::TITLE_M, s.on_surface).truncate());

    if vm.status.state != "running" {
        let (label, tone) = if vm.status.state == "starting"
            || (vm.status.state == "stopped" && app.launching_vms.contains(&vm.config.name))
        {
            ("Starting", PillStatus::Neutral)
        } else {
            (status_label, status_tone)
        };
        left = left.child(tag(label, None, tone, TagSize::S, theme));
    }

    if is_active && vm.status.ephemeral {
        left = left.child(tag(
            "Ephemeral",
            None,
            PillStatus::Neutral,
            TagSize::S,
            theme,
        ));
    }

    if grabbed {
        left = left
            .child(keycap("Right Ctrl", theme))
            .child(keycap("Alt", theme))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("header-release-grab"), "Release")
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ReleaseViewportGrab),
            ));
    }

    // Right: Compact icon toolbar (Display/Resize, Send Keys, Serial, Power, Preferences)
    let prefs_vm = vm.config.name.clone();
    let right = row()
        .items_center()
        .gap(SPACE[0])
        .child_opt(has_display.then(|| {
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(
                    NodeKey::named("display-fullscreen-toggle"),
                    Icon::OpenInFull,
                )
                .toggled(app.fullscreen)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleFullscreen),
            )
        }))
        .child_opt(has_display.then(|| {
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(display_menu_trigger_key(), Icon::Monitor)
                    .toggled(app.active_menu == Some(ActiveMenu::Display))
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ToggleMenu(ActiveMenu::Display)),
            )
        }))
        .child_opt(has_display.then(|| {
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(send_keys_trigger_key(), Icon::Keyboard)
                    .toggled(app.active_menu == Some(ActiveMenu::SendKeys))
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ToggleMenu(ActiveMenu::SendKeys)),
            )
        }))
        .child(icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(NodeKey::named("display-serial-toggle"), Icon::Terminal)
                .toggled(app.serial_open)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleSerialDrawer),
        ))
        .child(icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(power_menu_trigger_key(), Icon::PowerSettingsNew)
                .toggled(app.active_menu == Some(ActiveMenu::Power))
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleMenu(ActiveMenu::Power)),
        ))
        .child(icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(NodeKey::named("display-prefs-open"), Icon::Settings)
                .toggled(app.prefs_dialog.is_some())
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::OpenPrefs {
                    vm: prefs_vm.clone(),
                    tab: PrefsTab::Resources,
                }),
        ));

    row()
        .w_full()
        .h(DISPLAY_HEADER_HEIGHT)
        .flex_shrink(0.0)
        .px(SPACE[3])
        .items_center()
        .justify_between()
        .gap(SPACE[2])
        .child(left)
        .child(right)
}

fn build_display_canvas(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;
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

    // Running headless: calm centered state with Serial shortcut.
    if is_active && vm.status.headless {
        return col()
            .flex_1()
            .w_full()
            .min_h(0.0)
            .bg(s.surface)
            .items_center()
            .justify_center()
            .gap(SPACE[3])
            .child(icon(
                Icon::Terminal,
                IconStyle::Outlined,
                SIZE.icon_xl,
                s.primary,
            ))
            .child(text("Headless", TypeStyle::HEADLINE_M, s.on_surface))
            .child(button(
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
            ));
    }

    // Starting: show a calm loading canvas instead of the Stopped CTA so
    // clicking a VM card or observing `state == "starting"` never flashes a
    // redundant Start button.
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

    // Stopped state: clean, calm launcher canvas (never a wall of settings forms).
    let vm_start = vm.config.name.clone();
    let vm_2d = vm.config.name.clone();
    let vm_prefs = vm.config.name.clone();
    let summary = format!(
        "{}  ·  {} vCPU  ·  {}",
        vm_mode_label(vm.config.mode),
        vm.config.vcpus,
        format_gib(vm.config.memory_mib),
    );

    col()
        .flex_1()
        .w_full()
        .min_h(0.0)
        .bg(s.surface)
        .items_center()
        .justify_center()
        .gap(SPACE[3])
        .child(icon(
            vm_mode_icon(vm.config.mode),
            IconStyle::Outlined,
            SIZE.icon_xl,
            s.on_surface_variant,
        ))
        .child(
            col()
                .items_center()
                .gap(SPACE[0])
                .child(text(&vm.config.name, TypeStyle::HEADLINE_M, s.on_surface))
                .child(text(summary, TypeStyle::BODY_M, s.on_surface_variant)),
        )
        .child(
            row()
                .items_center()
                .gap(SPACE[1])
                .child(button(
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
                .child(button(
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
                .child(button(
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
