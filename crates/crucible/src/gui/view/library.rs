//! Library collection overview (Libadwaita GNOME Boxes style).
//!
//! Features a calm top header bar (`+ New`, Search, Grid/List toggle) and a
//! spacious wrapping grid of 16:10 VM preview cards with live zero-copy GPU
//! thumbnails for running VMs.

use crucible_core::CreationMode;
use triton_design::color::Scheme;
use triton_design::icon::{Icon, IconStyle};
use triton_design::motion::PRESS_SCALE;
use triton_design::shape::{CORNER_SMOOTHING, RADII, SIZE, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{
    Edges, Element, ImageFit, ImageStyle, NodeKey, ViewContext, box_, col, icon, image, row, text,
};
use triton_kit::{
    Button, ButtonSize, ButtonTone, IconButton, ListFill, ListRow, PillStatus, ScrollArea,
    ScrollAreaOptions, ScrollExtent, SearchField, StateLayerExt, TagSize, Theme, button,
    empty_state, icon_button, list_group, list_row, list_row_text, loading_state, scroll_area,
    search_field, tag,
};

use super::{card_menu_trigger_key, format_gib, library_search_key, vm_mode_icon};
use crate::gui::state::{ActiveMenu, CrucibleApp, LibraryLayout, Msg};
use crate::gui::watcher::VmSnapshot;

/// Top header bar height in logical px (Libadwaita `AdwHeaderBar` rhythm).
const HEADER_HEIGHT: f32 = 52.0;
/// Card width in the Library Grid view.
const CARD_WIDTH: f32 = 280.0;
/// 16:10-ish preview canvas height inside each Library card.
const CARD_PREVIEW_HEIGHT: f32 = 164.0;
/// Reading comfort cap for the Library List view.
const LIST_MAX_WIDTH: f32 = 720.0;

pub(super) fn build_library_page(
    app: &CrucibleApp,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let header = build_library_header(app, theme, ctx);

    let content = if app.vms.is_empty() {
        build_empty_welcome(theme, ctx)
    } else {
        let filtered = app.filtered_vms();
        if filtered.is_empty() {
            build_search_empty_state(theme, ctx)
        } else {
            match app.library_layout {
                LibraryLayout::Grid => build_card_grid(app, &filtered, theme, ctx),
                LibraryLayout::List => build_compact_list(app, &filtered, theme, ctx),
            }
        }
    };

    col().w_full().h_full().child(header).child(content)
}

fn build_library_header(
    app: &CrucibleApp,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;

    let left = row()
        .items_center()
        .gap(SPACE[1])
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("header-new-vm"), "New")
                .lead_icon(Icon::Add)
                .tone(if app.vms.is_empty() {
                    ButtonTone::Filled
                } else {
                    ButtonTone::Tonal
                })
                .size(ButtonSize::S)
                .on_click(|| Msg::OpenCreateDialog(CreationMode::InstallFromIso)),
        ))
        .child_opt((!app.vms.is_empty()).then(|| {
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(NodeKey::named("header-search-toggle"), Icon::Search)
                    .toggled(app.search_open)
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ToggleLibrarySearch),
            )
        }));

    let center = if app.search_open && !app.vms.is_empty() {
        box_().w(300.0).child(search_field(
            theme,
            ctx.interaction,
            &app.search_input,
            SearchField {
                key: library_search_key(),
                placeholder: "Search…".into(),
                keycap_hint: None,
                on_clear: Some((|| Msg::ToggleLibrarySearch).into()),
                on_event: Some(Box::new(|ev| Some(Msg::LibrarySearchInput(ev.clone())))),
            },
        ))
    } else {
        text("Crucible", TypeStyle::TITLE_M, s.on_surface)
    };

    let right = row()
        .items_center()
        .gap(SPACE[1])
        .child_opt((!app.vms.is_empty()).then(|| {
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(
                    NodeKey::named("header-layout-toggle"),
                    match app.library_layout {
                        LibraryLayout::Grid => Icon::ViewList,
                        LibraryLayout::List => Icon::GridView,
                    },
                )
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(|| Msg::ToggleLibraryLayout),
            )
        }));

    row()
        .w_full()
        .h(HEADER_HEIGHT)
        .flex_shrink(0.0)
        .p(Edges::new(SPACE[2], SPACE[5], 0.0, SPACE[5]))
        .items_center()
        .justify_between()
        .child(left)
        .child(center)
        .child(right)
}

fn build_empty_welcome(theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let actions = row()
        .gap(SPACE[1])
        .items_center()
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(NodeKey::named("welcome-install-iso"), "Install ISO")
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
            Button::new(NodeKey::named("welcome-disk-image"), "Disk Image")
                .lead_icon(Icon::HardDrive)
                .tone(ButtonTone::Tonal)
                .on_click(|| Msg::OpenCreateDialog(CreationMode::BootDiskImage)),
        ));

    col()
        .flex_1()
        .w_full()
        .min_h(0.0)
        .items_center()
        .justify_center()
        .p(Edges::all(SPACE[5]))
        .child(
            col()
                .items_center()
                .gap(SPACE[4])
                .child(empty_state(
                    Some(Icon::DesktopWindows),
                    "No virtual machines",
                    Some("Drop an image here, or create one below."),
                    theme,
                ))
                .child(actions),
        )
}

fn build_search_empty_state(theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    col()
        .flex_1()
        .w_full()
        .min_h(0.0)
        .items_center()
        .justify_center()
        .p(Edges::all(SPACE[5]))
        .child(
            col()
                .items_center()
                .gap(SPACE[3])
                .child(empty_state(Some(Icon::Search), "No matches", None, theme))
                .child(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("clear-search"), "Clear")
                        .tone(ButtonTone::Tonal)
                        .size(ButtonSize::S)
                        .on_click(|| Msg::ToggleLibrarySearch),
                )),
        )
}

fn build_card_grid(
    app: &CrucibleApp,
    vms: &[&VmSnapshot],
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let cards: Vec<Element<Msg>> = vms
        .iter()
        .map(|vm| build_vm_card(app, vm, theme, ctx))
        .collect();

    let grid = row().w_full().wrap().gap(SPACE[4]).children(cards);

    scroll_area(
        ScrollArea {
            key: NodeKey::named("crucible-library-grid-scroll"),
            extent: ScrollExtent::Fill,
            options: ScrollAreaOptions {
                padding: Edges::all(SPACE[5]),
                gap: SPACE[4],
                ..ScrollAreaOptions::default()
            },
        },
        theme,
        ctx.widgets(),
        vec![grid],
    )
}

fn build_vm_card(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;
    let is_running = vm.status.state == "running";
    let is_paused = vm.status.state == "paused";
    let is_active = is_running || is_paused;

    // Top 16:10 preview canvas — zero-copy live GPU thumbnail when running.
    // Active displays always sit on a dark screen canvas so running VMs stay
    // legible and distinct in Light mode as well as Dark mode.
    let (preview_bg, preview_fg) = if is_active {
        (
            Scheme::DARK.surface_container_lowest,
            Scheme::DARK.on_surface_variant,
        )
    } else {
        (s.surface_container_high, s.on_surface_variant)
    };
    let mut preview = box_()
        .w_full()
        .h(CARD_PREVIEW_HEIGHT)
        .bg(preview_bg)
        .clip()
        .items_center()
        .justify_center();

    if let Some(img_id) = app.viewports.image_id(&vm.config.name) {
        preview = preview.child(
            image(
                img_id,
                ImageStyle {
                    fit: ImageFit::Cover,
                    ..ImageStyle::default()
                },
            )
            .w_full()
            .h_full(),
        );
    } else if is_active && !vm.status.headless {
        let dark_screen = Theme::dark();
        preview = preview.child(loading_state("Connecting…", &dark_screen, ctx.anim));
    } else if is_running && vm.status.headless {
        preview = preview.child(
            col()
                .items_center()
                .gap(SPACE[1])
                .child(icon(
                    Icon::Terminal,
                    IconStyle::Outlined,
                    SIZE.icon_xl,
                    s.primary,
                ))
                .child(text("Headless", TypeStyle::LABEL_S, preview_fg)),
        );
    } else {
        preview = preview.child(icon(
            vm_mode_icon(vm.config.mode),
            IconStyle::Outlined,
            SIZE.icon_xl,
            preview_fg,
        ));
    }

    // Quiet overlay badge on top-left ONLY for active/rebuilt states (stopped stays clean).
    // Active previews sit on a dark screen canvas, so render their badges with dark tokens.
    let dark_screen = Theme::dark();
    let badge_theme = if is_active { &dark_screen } else { theme };
    let mut overlay_badges = row().items_center().gap(SPACE[1]);
    let mut has_badge = false;
    if is_running {
        overlay_badges = overlay_badges.child(tag(
            "Running",
            None,
            PillStatus::Primary,
            TagSize::S,
            badge_theme,
        ));
        has_badge = true;
    } else if is_paused {
        overlay_badges = overlay_badges.child(tag(
            "Paused",
            None,
            PillStatus::Attention,
            TagSize::S,
            badge_theme,
        ));
        has_badge = true;
    }
    if is_active && vm.status.ephemeral {
        overlay_badges = overlay_badges.child(tag(
            "Ephemeral",
            None,
            PillStatus::Neutral,
            TagSize::S,
            badge_theme,
        ));
        has_badge = true;
    } else if vm.stale_overlay {
        overlay_badges = overlay_badges.child(tag(
            "Rebuilt",
            Some(Icon::Sync),
            PillStatus::Attention,
            TagSize::S,
            badge_theme,
        ));
        has_badge = true;
    }
    if has_badge {
        preview = preview.child(
            box_()
                .absolute()
                .inset_xy(SPACE[2], SPACE[2])
                .child(overlay_badges),
        );
    }

    let open_vm_name = vm.config.name.clone();
    let preview_click = box_()
        .id(NodeKey::named("vm-card-open").child(vm.config.name.as_str()))
        .semantic_role("button")
        .semantic_label(format!("Open {}", vm.config.name))
        .w_full()
        .on_click(move || Msg::OpenVm {
            vm: open_vm_name.clone(),
            auto_start: true,
        })
        .child(preview);

    // Card footer: VM name + hardware summary on left, overflow `⋯` menu on right.
    let meta = if let Some((w, h)) = app.viewports.resolution(&vm.config.name) {
        format!(
            "{w}×{h}  ·  {} vCPU  ·  {}",
            vm.config.vcpus,
            format_gib(vm.config.memory_mib)
        )
    } else {
        format!(
            "{} vCPU  ·  {}",
            vm.config.vcpus,
            format_gib(vm.config.memory_mib)
        )
    };

    let menu_vm = vm.config.name.clone();
    let menu_open = app.active_menu == Some(ActiveMenu::CardActions(vm.config.name.clone()));
    let footer = row()
        .w_full()
        .px(SPACE[3])
        .py(SPACE[2])
        .items_center()
        .justify_between()
        .gap(SPACE[1])
        .child(
            col()
                .flex_1()
                .min_w(0.0)
                .gap(2.0)
                .child(text(&vm.config.name, TypeStyle::TITLE_M, s.on_surface).truncate())
                .child(text(meta, TypeStyle::BODY_S, s.on_surface_variant).truncate()),
        )
        .child(icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(card_menu_trigger_key(&vm.config.name), Icon::MoreHoriz)
                .toggled(menu_open)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::ToggleMenu(ActiveMenu::CardActions(menu_vm.clone()))),
        ));

    col()
        .id(NodeKey::named("vm-card").child(vm.config.name.as_str()))
        .w(CARD_WIDTH)
        .flex_shrink(0.0)
        .bg(s.surface_container)
        .state_layers(s.surface_container, s.on_surface)
        .rounded(RADII.lg)
        .smoothing(CORNER_SMOOTHING)
        .border(
            1.0,
            if is_active {
                s.primary.with_alpha(0.45)
            } else {
                s.outline_variant
            },
        )
        .clip()
        .press_scale(PRESS_SCALE)
        .child(preview_click)
        .child(footer)
}

fn build_compact_list(
    app: &CrucibleApp,
    vms: &[&VmSnapshot],
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let s = &theme.scheme;
    let mut rows = Vec::with_capacity(vms.len());

    for vm in vms {
        let is_running = vm.status.state == "running";
        let is_paused = vm.status.state == "paused";
        let is_active = is_running || is_paused;

        let thumb = if let Some(img_id) = app.viewports.image_id(&vm.config.name) {
            image(
                img_id,
                ImageStyle {
                    fit: ImageFit::Cover,
                    ..ImageStyle::default()
                },
            )
            .w(56.0)
            .h(36.0)
            .rounded(RADII.xs)
            .border(1.0, s.outline_variant)
        } else {
            box_()
                .w(56.0)
                .h(36.0)
                .bg(s.surface_container_high)
                .rounded(RADII.xs)
                .items_center()
                .justify_center()
                .child(icon(
                    vm_mode_icon(vm.config.mode),
                    IconStyle::Outlined,
                    SIZE.icon_m,
                    if is_active {
                        s.primary
                    } else {
                        s.on_surface_variant
                    },
                ))
        };

        let sub = format!(
            "{} vCPU  ·  {}",
            vm.config.vcpus,
            format_gib(vm.config.memory_mib),
        );

        let open_vm = vm.config.name.clone();
        let menu_vm = vm.config.name.clone();
        let menu_open = app.active_menu == Some(ActiveMenu::CardActions(vm.config.name.clone()));

        rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("vm-list-row").child(vm.config.name.as_str())),
                selected: false,
                on_click: Some(
                    (move || Msg::OpenVm {
                        vm: open_vm.clone(),
                        auto_start: true,
                    })
                    .into(),
                ),
                below: None,
            },
            theme,
            vec![
                thumb,
                list_row_text(&vm.config.name, Some(&sub), false, theme),
                row()
                    .items_center()
                    .gap(SPACE[1])
                    .child_opt(
                        is_running
                            .then(|| tag("Running", None, PillStatus::Primary, TagSize::S, theme)),
                    )
                    .child_opt(
                        is_paused
                            .then(|| tag("Paused", None, PillStatus::Attention, TagSize::S, theme)),
                    )
                    .child(icon_button(
                        theme,
                        ctx.widgets(),
                        IconButton::new(card_menu_trigger_key(&vm.config.name), Icon::MoreHoriz)
                            .toggled(menu_open)
                            .tone(ButtonTone::Text)
                            .size(ButtonSize::S)
                            .on_click(move || {
                                Msg::ToggleMenu(ActiveMenu::CardActions(menu_vm.clone()))
                            }),
                    )),
            ],
        ));
    }

    let column =
        col()
            .w_full()
            .max_w(LIST_MAX_WIDTH)
            .child(list_group(ListFill::Container, theme, rows));

    scroll_area(
        ScrollArea {
            key: NodeKey::named("crucible-library-list-scroll"),
            extent: ScrollExtent::Fill,
            options: ScrollAreaOptions {
                padding: Edges::all(SPACE[5]),
                gap: SPACE[3],
                ..ScrollAreaOptions::default()
            },
        },
        theme,
        ctx.widgets(),
        vec![col().w_full().items_center().child(column)],
    )
}
