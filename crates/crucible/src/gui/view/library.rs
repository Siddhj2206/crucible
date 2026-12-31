//! The collection separates inspecting a machine from starting it.
use crucible_core::CreationMode;
use triton_design::{
    icon::Icon,
    shape::{RADII, SPACE},
};
use triton_engine::{
    Element, ImageFit, ImageStyle, InputEvent, Key, NodeKey, Shortcut, ViewContext, col, image, row,
};
use triton_kit::{
    ActionRow, Button, ButtonSize, ButtonTone, Clamp, NavigationView, PreferencesGroup,
    PreferencesPage, SearchField, StatusPage, TagSize, Theme, action_row, button, navigation_view,
    preferences_group, preferences_page, search_field, status_page, tag,
};

use super::{format_gib, library_search_key, short_path, vm_mode_icon, vm_status_badge};
use crate::gui::{
    state::{CrucibleApp, Msg, PrefsTab},
    watcher::VmSnapshot,
};

pub(super) fn build_library_page(
    app: &CrucibleApp,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let scroll = NodeKey::named("collection");
    let empty = app.vms.is_empty();
    let content = if empty {
        welcome(theme, ctx)
    } else {
        let filtered = app.filtered_vms();
        if filtered.is_empty() {
            status_page(
                theme,
                StatusPage::new("No matching machines")
                    .icon(Icon::Search)
                    .action(button(
                        theme,
                        ctx.widgets(),
                        Button::new("clear-search", "Clear search")
                            .tone(ButtonTone::Tonal)
                            .on_click(|| Msg::ClearSearch),
                    )),
            )
        } else {
            let mut page = PreferencesPage::new(scroll).max_width(680.);
            for (active, title) in [(true, "Active"), (false, "Powered off")] {
                let rows: Vec<_> = filtered
                    .iter()
                    .filter(|v| {
                        (v.status.state != "stopped" || app.launching_vms.contains(&v.config.name))
                            == active
                    })
                    .map(|v| machine(app, v, theme, ctx))
                    .collect();
                if !rows.is_empty() {
                    page = page.group(preferences_group(
                        theme,
                        PreferencesGroup::new().title(title).rows(rows),
                    ));
                }
            }
            preferences_page(theme, ctx, page)
        }
    };
    let mut nav = NavigationView::new("crucible-nav-view", "Crucible", 1, content, || {
        Msg::GoLibrary
    })
    .show_window_controls(true);
    if !empty {
        let search = search_field(
            theme,
            ctx.interaction,
            &app.search_input,
            SearchField {
                key: library_search_key(),
                placeholder: "Search machines".into(),
                keycap_hint: None,
                on_clear: Some((|| Msg::ClearSearch).into()),
                on_event: Some(Box::new(|ev| {
                    (!matches!(ev, InputEvent::KeyDown { key: Key::Tab, .. }))
                        .then(|| Msg::LibrarySearchInput(ev.clone()))
                })),
            },
        );
        nav = nav
            .scroll_key(scroll)
            .header_start(button(
                theme,
                ctx.widgets(),
                Button::new("new-vm", "New")
                    .size(ButtonSize::S)
                    .tone(ButtonTone::Tonal)
                    .lead_icon(Icon::Add)
                    .on_click(|| Msg::OpenCreateDialog(CreationMode::InstallFromIso)),
            ))
            .header_center(col().w(260.).child(search));
    }
    let mut view = navigation_view(theme, ctx, nav)
        .shortcut(Shortcut::ctrl(Key::Char('n')), || {
            Msg::OpenCreateDialog(CreationMode::InstallFromIso)
        });
    if !empty {
        view = view.shortcut(Shortcut::ctrl(Key::Char('f')), || Msg::FocusSearch);
    }
    view
}

fn welcome(theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let choices = [
        (
            CreationMode::InstallFromIso,
            "Install from an ISO",
            "Create a machine with a new virtual disk",
        ),
        (
            CreationMode::BootDiskImage,
            "Open a disk image",
            "Boot an existing .img or .raw file",
        ),
        (
            CreationMode::LiveIso,
            "Try a live ISO",
            "Run a temporary session without a disk",
        ),
    ];
    let rows = choices
        .into_iter()
        .map(|(mode, title, description)| {
            action_row(
                theme,
                ctx,
                ActionRow::new(NodeKey::named("source").child(title), title)
                    .subtitle(description)
                    .icon(vm_mode_icon(mode))
                    .activatable(true)
                    .on_click(move || Msg::OpenCreateDialog(mode)),
            )
        })
        .collect();
    col()
        .w_full()
        .flex_1()
        .items_center()
        .justify_center()
        .child(
            Clamp::new(
                col()
                    .w_full()
                    .gap(SPACE[4])
                    .child(status_page(
                        theme,
                        StatusPage::new("Create a virtual machine")
                            .icon(Icon::DesktopWindows)
                            .description("Drop an ISO or disk image here to get started."),
                    ))
                    .child(preferences_group(theme, PreferencesGroup::new().rows(rows))),
            )
            .max_width(460.)
            .build(),
        )
}

fn machine(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let cfg = &vm.config;
    let name = cfg.name.clone();
    let key = NodeKey::named("machine").child(&name);
    let starting = vm.status.state == "starting" || app.launching_vms.contains(&name);
    let active = matches!(vm.status.state.as_str(), "running" | "paused");
    let mut details = Vec::new();
    if vm.transient {
        details.push("Temporary session".into());
    } else {
        details.push(format!("{} vCPU", cfg.vcpus));
        details.push(format_gib(cfg.memory_mib));
    }
    if active {
        if vm.status.headless {
            details.push("Serial only".into());
        } else if let Some(gfx) = vm.status.graphics_backend {
            details.push(format!("{gfx:?}"));
        }
        if vm.status.ephemeral && !vm.transient {
            details.push("Ephemeral".into());
        }
    } else if let Some(path) = cfg.disk.as_ref().or(cfg.iso.as_ref()) {
        details.push(short_path(path));
    }
    if vm.graphics_error {
        details.push("Graphics error".into());
    }
    if vm.stale_overlay {
        details.push("Base image changed".into());
    }
    let (label, tone) = vm_status_badge(if starting {
        "starting"
    } else {
        &vm.status.state
    });
    let launch = name.clone();
    let delete = name.clone();
    let controls = row()
        .items_center()
        .gap(SPACE[2])
        .child_opt(app.viewports.image_id(&name).map(|id| {
            image(
                id,
                ImageStyle {
                    fit: ImageFit::Contain,
                    ..Default::default()
                },
            )
            .w(64.)
            .h(40.)
            .rounded(RADII.xs)
        }))
        .child_opt((active || starting).then(|| tag(label, None, tone, TagSize::S, theme)))
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(key.child("launch"), if active { "Open" } else { "Start" })
                .tone(ButtonTone::Tonal)
                .size(ButtonSize::S)
                .disabled(starting)
                .lead_icon(if active {
                    Icon::Monitor
                } else {
                    Icon::PlayArrow
                })
                .on_click(move || {
                    if active {
                        Msg::OpenVm(launch.clone())
                    } else {
                        Msg::StartVm {
                            vm: launch.clone(),
                            safe_2d: false,
                        }
                    }
                }),
        ))
        .child_opt((!active && !starting).then(|| {
            button(
                theme,
                ctx.widgets(),
                Button::new(key.child("delete"), "Delete")
                    .tone(ButtonTone::Text)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::RequestDeleteVm(delete.clone())),
            )
        }));
    let tab = if active {
        PrefsTab::Session
    } else {
        PrefsTab::Resources
    };
    action_row(
        theme,
        ctx,
        ActionRow::new(key, &cfg.name)
            .subtitle(details.join("  ·  "))
            .icon(vm_mode_icon(cfg.mode))
            .trailing(controls)
            .activatable(true)
            .on_click(move || Msg::OpenPrefs {
                vm: name.clone(),
                tab,
            }),
    )
}
