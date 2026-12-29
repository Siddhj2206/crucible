//! Library collection overview (Libadwaita GNOME Boxes + Material 3 Futura).
//!
//! Composes [`triton_kit::NavigationView`] (true-centered `HeaderBar` +
//! scroll-under frosted `ToolbarView`), [`triton_kit::CardGrid`] /
//! [`triton_kit::CollectionCard`] (concentric 16:10 live-preview cards with
//! progressive-disclosure `Glass` hover actions and `.tabular()` metadata),
//! [`triton_kit::Clamp`] + [`triton_kit::PreferencesGroup`] list mode, and
//! [`triton_kit::StatusPage`] empty states.

use crucible_core::CreationMode;
use triton_design::color::Scheme;
use triton_design::icon::{Icon, IconStyle};
use triton_design::shape::{RADII, SIZE, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{
    Edges, Element, ImageFit, ImageStyle, InputEvent, Key, NodeKey, OverlayPlacement, ViewContext,
    box_, col, icon, image, row, text,
};
use triton_kit::{
    ActionRow, Button, ButtonSize, ButtonTone, CardGrid, CollectionCard, IconButton, Menu,
    NavigationView, PillStatus, PreferencesGroup, ScrollArea, ScrollAreaOptions, ScrollExtent,
    SearchField, StatusPage, StatusTone, TagSize, Theme, Tooltip, action_row, button, card_grid,
    clamp, icon_button, loading_state, navigation_view, preferences_group, scroll_area,
    search_field, status_page, tag, with_popover_menu, with_tooltip,
};

use super::dialogs::build_card_menu_entries;
use super::{card_menu_trigger_key, format_gib, library_search_key, vm_mode_icon};
use crate::gui::state::{ActiveMenu, CrucibleApp, LibraryLayout, Msg, PrefsTab};
use crate::gui::watcher::VmSnapshot;

/// 16:10-ish preview canvas height inside each Library card.
const CARD_PREVIEW_HEIGHT: f32 = 160.0;

fn library_scroll_key(layout: LibraryLayout) -> NodeKey {
    match layout {
        LibraryLayout::Grid => NodeKey::named("crucible-library-grid-scroll"),
        LibraryLayout::List => NodeKey::named("crucible-library-list-scroll"),
    }
}

pub(super) fn build_library_page(
    app: &CrucibleApp,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let has_vms = !app.vms.is_empty();
    let content = if !has_vms {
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

    let new_btn = button(
        theme,
        ctx.widgets(),
        Button::new(NodeKey::named("header-new-vm"), "New")
            .lead_icon(Icon::Add)
            .tone(if !has_vms {
                ButtonTone::Filled
            } else {
                ButtonTone::Tonal
            })
            .size(ButtonSize::S)
            .on_click(|| Msg::OpenCreateDialog(CreationMode::InstallFromIso)),
    );

    let mut nav = NavigationView::new(
        NodeKey::named("crucible-nav-view"),
        "Crucible",
        app.nav.depth(),
        content,
        || Msg::GoLibrary,
    )
    .show_window_controls(true)
    .header_start(new_btn);

    if has_vms {
        nav = nav.scroll_key(library_scroll_key(app.library_layout));

        let search_btn = with_tooltip(
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(NodeKey::named("header-search-toggle"), Icon::Search)
                    .toggled(app.search_open)
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ToggleLibrarySearch),
            ),
            NodeKey::named("header-search-toggle"),
            Tooltip::new("Search VMs").placement(OverlayPlacement::BottomCenter),
            theme,
            ctx,
        );
        nav = nav.header_start(search_btn);

        if app.search_open {
            nav = nav.header_center(box_().w(300.0).child(search_field(
                theme,
                ctx.interaction,
                &app.search_input,
                SearchField {
                    key: library_search_key(),
                    placeholder: "Search…".into(),
                    keycap_hint: None,
                    on_clear: Some((|| Msg::ToggleLibrarySearch).into()),
                    on_event: Some(Box::new(|ev| {
                        (!matches!(ev, InputEvent::KeyDown { key: Key::Tab, .. }))
                            .then(|| Msg::LibrarySearchInput(ev.clone()))
                    })),
                },
            )));
        }

        let (layout_icon, layout_tip) = match app.library_layout {
            LibraryLayout::Grid => (Icon::ViewList, "Switch to list view"),
            LibraryLayout::List => (Icon::GridView, "Switch to grid view"),
        };
        let layout_btn = with_tooltip(
            icon_button(
                theme,
                ctx.widgets(),
                IconButton::new(NodeKey::named("header-layout-toggle"), layout_icon)
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(|| Msg::ToggleLibraryLayout),
            ),
            NodeKey::named("header-layout-toggle"),
            Tooltip::new(layout_tip).placement(OverlayPlacement::BottomCenter),
            theme,
            ctx,
        );
        nav = nav.header_end(layout_btn);
    }

    navigation_view(theme, ctx, nav)
}

fn build_empty_welcome(theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    status_page(
        theme,
        StatusPage::new("No virtual machines")
            .icon(Icon::DesktopWindows)
            .tone(StatusTone::Accent)
            .description("Drop an ISO or disk image here, or create one below.")
            .action(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("welcome-install-iso"), "Install ISO")
                    .lead_icon(Icon::Add)
                    .tone(ButtonTone::Filled)
                    .on_click(|| Msg::OpenCreateDialog(CreationMode::InstallFromIso)),
            ))
            .action(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("welcome-live-iso"), "Live ISO")
                    .lead_icon(Icon::RocketLaunch)
                    .tone(ButtonTone::Tonal)
                    .on_click(|| Msg::OpenCreateDialog(CreationMode::LiveIso)),
            ))
            .action(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("welcome-disk-image"), "Disk Image")
                    .lead_icon(Icon::HardDrive)
                    .tone(ButtonTone::Tonal)
                    .on_click(|| Msg::OpenCreateDialog(CreationMode::BootDiskImage)),
            )),
    )
}

fn build_search_empty_state(theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    status_page(
        theme,
        StatusPage::new("No matches")
            .icon(Icon::Search)
            .description("Try a different search term or clear the filter.")
            .action(button(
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
    let cards: Vec<CollectionCard<Msg>> = vms
        .iter()
        .map(|vm| build_vm_card(app, vm, theme, ctx))
        .collect();

    let grid = card_grid(
        theme,
        ctx,
        CardGrid::new(NodeKey::named("crucible-vm-card-grid"), cards).gap(SPACE[3]),
    );

    scroll_area(
        ScrollArea {
            key: library_scroll_key(LibraryLayout::Grid),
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

fn build_vm_overflow_menu(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let menu_vm = vm.config.name.clone();
    let menu_open = app.active_menu == Some(ActiveMenu::CardActions(vm.config.name.clone()));
    with_popover_menu(
        icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(card_menu_trigger_key(&vm.config.name), Icon::MoreHoriz)
                .toggled(menu_open)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::ToggleMenu(ActiveMenu::CardActions(menu_vm.clone()))),
        ),
        menu_open,
        OverlayPlacement::BottomEnd,
        Menu {
            key: NodeKey::named("menu-card-actions").child(vm.config.name.as_str()),
            width: 216.0,
            entries: build_card_menu_entries(vm),
        },
        || Msg::CloseMenu,
        theme,
    )
}

fn build_vm_card(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> CollectionCard<Msg> {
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
        .h_full()
        .bg(preview_bg)
        .clip()
        .items_center()
        .justify_center();

    if let Some(img_id) = app.viewports.image_id(&vm.config.name) {
        preview = preview.child(
            image(
                img_id,
                ImageStyle {
                    fit: ImageFit::Contain,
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

    // Quiet overlay badge on top-left ONLY for active/rebuilt states.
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
        // Dark scrim behind Neutral tag so it stays legible over bright guest frames
        // (e.g. white installer/welcome dialogs).
        overlay_badges = overlay_badges.child(
            box_()
                .bg(Scheme::DARK.surface_container_lowest.with_alpha(0.84))
                .rounded(RADII.full)
                .child(tag(
                    "Ephemeral",
                    None,
                    PillStatus::Neutral,
                    TagSize::S,
                    badge_theme,
                )),
        );
        has_badge = true;
    } else if vm.stale_overlay {
        overlay_badges = overlay_badges.child(
            box_()
                .bg(Scheme::DARK.surface_container_lowest.with_alpha(0.84))
                .rounded(RADII.full)
                .child(tag(
                    "Rebuilt",
                    Some(Icon::Sync),
                    PillStatus::Attention,
                    TagSize::S,
                    badge_theme,
                )),
        );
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

    // Tabular hardware metadata (rendered in Google Sans Flex .tabular() by CollectionCard).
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

    let card_key = NodeKey::named("vm-card").child(vm.config.name.as_str());
    let open_vm_name = vm.config.name.clone();
    let prefs_vm = vm.config.name.clone();
    let quick_vm = vm.config.name.clone();
    let menu_open = app.active_menu == Some(ActiveMenu::CardActions(vm.config.name.clone()));

    let quick_power = if is_active {
        icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(card_key.child("quick-stop"), Icon::PowerSettingsNew)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::ShutdownVm(quick_vm.clone())),
        )
    } else {
        icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(card_key.child("quick-start"), Icon::PlayArrow)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::StartVm {
                    vm: quick_vm.clone(),
                    safe_2d: false,
                }),
        )
    };

    let quick_prefs = icon_button(
        theme,
        ctx.widgets(),
        IconButton::new(card_key.child("quick-prefs"), Icon::Settings)
            .tone(ButtonTone::Text)
            .size(ButtonSize::S)
            .on_click(move || Msg::OpenPrefs {
                vm: prefs_vm.clone(),
                tab: PrefsTab::Resources,
            }),
    );

    let overflow_btn = build_vm_overflow_menu(app, vm, theme, ctx);

    CollectionCard::new(card_key, &vm.config.name)
        .meta(meta)
        .preview(preview)
        .preview_height(CARD_PREVIEW_HEIGHT)
        .selected(is_active)
        .hover_action(quick_power)
        .hover_action(quick_prefs)
        .keep_actions_visible(menu_open)
        .badge(overflow_btn)
        .on_click(move || Msg::OpenVm {
            vm: open_vm_name.clone(),
            auto_start: true,
        })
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

        let sub = format!(
            "{} vCPU  ·  {}",
            vm.config.vcpus,
            format_gib(vm.config.memory_mib),
        );

        let open_vm = vm.config.name.clone();
        let overflow_btn = build_vm_overflow_menu(app, vm, theme, ctx);

        let trailing = row()
            .items_center()
            .gap(SPACE[1])
            .child_opt(app.viewports.image_id(&vm.config.name).map(|img_id| {
                image(
                    img_id,
                    ImageStyle {
                        fit: ImageFit::Contain,
                        ..ImageStyle::default()
                    },
                )
                .w(56.0)
                .h(36.0)
                .rounded(RADII.xs)
                .border(1.0, s.outline_variant)
            }))
            .child_opt(
                is_running.then(|| tag("Running", None, PillStatus::Primary, TagSize::S, theme)),
            )
            .child_opt(
                is_paused.then(|| tag("Paused", None, PillStatus::Attention, TagSize::S, theme)),
            )
            .child(overflow_btn);

        rows.push(action_row(
            theme,
            ctx,
            ActionRow::new(
                NodeKey::named("vm-list-row").child(vm.config.name.as_str()),
                &vm.config.name,
            )
            .subtitle(sub)
            .icon(if is_active {
                Icon::Monitor
            } else {
                vm_mode_icon(vm.config.mode)
            })
            .trailing(trailing)
            .on_click(move || Msg::OpenVm {
                vm: open_vm.clone(),
                auto_start: true,
            }),
        ));
    }

    let clamped = clamp(preferences_group(theme, PreferencesGroup::new().rows(rows)));

    scroll_area(
        ScrollArea {
            key: library_scroll_key(LibraryLayout::List),
            extent: ScrollExtent::Fill,
            options: ScrollAreaOptions {
                padding: Edges::xy(0.0, SPACE[4]),
                gap: SPACE[3],
                ..ScrollAreaOptions::default()
            },
        },
        theme,
        ctx.widgets(),
        vec![clamped],
    )
}
