//! Modals, anchored popover menus, preferences sheet, creation assistant,
//! confirmations, drag-and-drop overlay, and toasts.

use crucible_core::{CreationMode, GraphicsMode, PortProtocol};
use triton_design::icon::Icon;
use triton_design::shape::{CORNER_SMOOTHING, RADII, SPACE};
use triton_design::typography::TypeStyle;
use triton_engine::{Edges, Element, InputEvent, NodeKey, Rect, ViewContext, box_, col, row, text};
use triton_kit::{
    Button, ButtonSize, ButtonTone, ConfirmDialog, DialogCard, IconButton, ListFill, ListRow, Menu,
    MenuEntry, MenuItem, PillStatus, ScrollArea, ScrollAreaOptions, ScrollExtent, SegmentedItem,
    SegmentedStyle, Switch, TagSize, TextInput, TextInputState, Theme, ToastCard, ToastIdentity,
    ToastVariant, button, confirm_dialog, dialog_card, icon_button, list_group, list_row,
    list_row_text, menu, scrim, scroll_area, segmented_animated, switch, tag, text_input,
    toast_card,
};

use super::{
    card_menu_trigger_key, create_name_key, display_menu_trigger_key, power_menu_trigger_key,
    send_keys_trigger_key, short_path,
};
use crate::gui::state::{
    ActiveMenu, CreateDialogState, CrucibleApp, KeyChordPreset, MAX_DISK_GIB, MAX_MEMORY_GIB,
    MAX_VCPUS, MIN_DISK_GIB, MIN_MEMORY_GIB, MIN_VCPUS, Msg, PendingConfirm, PrefsDialogState,
    PrefsTab, ToastNotice,
};
use crate::gui::viewport::DisplayScaleMode;
use crate::gui::watcher::VmSnapshot;

// ── Anchored Popover Menus ───────────────────────────────────────────────────

pub(super) fn build_active_menu_overlay(
    app: &CrucibleApp,
    active: &ActiveMenu,
    theme: &Theme,
) -> Element<Msg> {
    let (menu_key, trigger_key, width, entries) = match active {
        ActiveMenu::Display => {
            let Some(vm) = app.active_vm() else {
                return box_();
            };
            (
                NodeKey::named("menu-display"),
                display_menu_trigger_key(),
                252.0,
                build_display_menu_entries(app, vm),
            )
        }
        ActiveMenu::SendKeys => (
            NodeKey::named("menu-send-keys"),
            send_keys_trigger_key(),
            232.0,
            build_send_keys_menu_entries(),
        ),
        ActiveMenu::Power => {
            let Some(vm) = app.active_vm() else {
                return box_();
            };
            (
                NodeKey::named("menu-power"),
                power_menu_trigger_key(),
                232.0,
                build_power_menu_entries(vm),
            )
        }
        ActiveMenu::CardActions(vm_name) => {
            let Some(vm) = app.vm_by_name(vm_name) else {
                return box_();
            };
            (
                NodeKey::named("menu-card-actions").child(vm_name.as_str()),
                card_menu_trigger_key(vm_name),
                216.0,
                build_card_menu_entries(vm),
            )
        }
    };

    // Estimate menu height for viewport clamping via `Rect::popover`.
    let est_height: f32 = entries
        .iter()
        .map(|e| match e {
            MenuEntry::Item(_) => 38.0,
            MenuEntry::Separator => 13.0,
        })
        .sum::<f32>()
        + 16.0;

    let viewport = Rect::new(0.0, 0.0, app.window_size.0, app.window_size.1);
    let pos = app
        .menu_trigger_rects
        .get(&trigger_key)
        .map(|trigger| trigger.popover((width, est_height), viewport))
        .unwrap_or_else(|| {
            Rect::new(
                (app.window_size.0 - width - SPACE[3]).max(SPACE[2]),
                56.0,
                width,
                est_height,
            )
        });

    let panel = menu(
        theme,
        Menu {
            key: menu_key,
            width,
            entries,
        },
    );

    box_()
        .id(NodeKey::named("active-menu-backdrop"))
        .overlay()
        .w_full()
        .h_full()
        .on_click(|| Msg::CloseMenu)
        .child(box_().absolute().inset_xy(pos.x, pos.y).child(panel))
}

fn build_display_menu_entries(app: &CrucibleApp, vm: &VmSnapshot) -> Vec<MenuEntry<Msg>> {
    let vm_lock = vm.config.name.clone();
    let cur_res = app.viewports.resolution(&vm.config.name);

    vec![
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-auto-resize"),
            icon: Some(Icon::SelectWindow),
            label: "Auto-resize".into(),
            checked: Some(app.viewports.auto_resize),
            on_click: Some((|| Msg::ToggleAutoResize).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-fullscreen"),
            icon: Some(Icon::OpenInFull),
            label: "Fullscreen".into(),
            checked: Some(app.fullscreen),
            on_click: Some((|| Msg::ToggleFullscreen).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Separator,
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-scale-fit"),
            icon: Some(Icon::Crop),
            label: "Fit".into(),
            checked: Some(app.viewports.scale_mode == DisplayScaleMode::Fit),
            on_click: Some((|| Msg::SetScaleMode(DisplayScaleMode::Fit)).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-scale-fill"),
            icon: Some(Icon::Monitor),
            label: "Fill".into(),
            checked: Some(app.viewports.scale_mode == DisplayScaleMode::Fill),
            on_click: Some((|| Msg::SetScaleMode(DisplayScaleMode::Fill)).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Separator,
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-res-1080p"),
            icon: Some(Icon::DesktopWindows),
            label: "1920 × 1080".into(),
            checked: Some(!app.viewports.auto_resize && cur_res == Some((1920, 1080))),
            on_click: Some((|| Msg::SetFixedResolution(1920, 1080)).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-res-900p"),
            icon: Some(Icon::DesktopWindows),
            label: "1600 × 900".into(),
            checked: Some(!app.viewports.auto_resize && cur_res == Some((1600, 900))),
            on_click: Some((|| Msg::SetFixedResolution(1600, 900)).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-res-720p"),
            icon: Some(Icon::DesktopWindows),
            label: "1280 × 720".into(),
            checked: Some(!app.viewports.auto_resize && cur_res == Some((1280, 720))),
            on_click: Some((|| Msg::SetFixedResolution(1280, 720)).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Separator,
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-pointer-lock"),
            icon: Some(Icon::Mouse),
            label: "Lock Pointer".into(),
            checked: None,
            on_click: Some(
                (move || Msg::GrabViewport {
                    vm: vm_lock.clone(),
                    lock_pointer: true,
                })
                .into(),
            ),
            ..MenuItem::default()
        }),
    ]
}

fn build_send_keys_menu_entries() -> Vec<MenuEntry<Msg>> {
    let item = |key: &'static str, preset: KeyChordPreset| {
        MenuEntry::Item(MenuItem {
            key: NodeKey::named(key),
            label: preset.label().into(),
            on_click: Some((move || Msg::SendKeyChord(preset)).into()),
            ..MenuItem::default()
        })
    };

    vec![
        item("mi-key-cad", KeyChordPreset::CtrlAltDel),
        item("mi-key-cab", KeyChordPreset::CtrlAltBackspace),
        MenuEntry::Separator,
        item("mi-key-f1", KeyChordPreset::CtrlAltF1),
        item("mi-key-f2", KeyChordPreset::CtrlAltF2),
        item("mi-key-f3", KeyChordPreset::CtrlAltF3),
        item("mi-key-f7", KeyChordPreset::CtrlAltF7),
        MenuEntry::Separator,
        item("mi-key-super", KeyChordPreset::Super),
        item("mi-key-print", KeyChordPreset::PrintScreen),
    ]
}

fn build_power_menu_entries(vm: &VmSnapshot) -> Vec<MenuEntry<Msg>> {
    let is_running = vm.status.state == "running" || vm.status.state == "paused";
    let is_paused = vm.status.state == "paused";
    let is_ephemeral = vm.status.ephemeral;

    if !is_running {
        let vm_start = vm.config.name.clone();
        let vm_2d = vm.config.name.clone();
        return vec![
            MenuEntry::Item(MenuItem {
                key: NodeKey::named("mi-power-start"),
                icon: Some(Icon::PlayArrow),
                label: "Start".into(),
                on_click: Some(
                    (move || Msg::StartVm {
                        vm: vm_start.clone(),
                        safe_2d: false,
                    })
                    .into(),
                ),
                ..MenuItem::default()
            }),
            MenuEntry::Item(MenuItem {
                key: NodeKey::named("mi-power-start-2d"),
                icon: Some(Icon::Monitor),
                label: "Start in Safe 2D".into(),
                on_click: Some(
                    (move || Msg::StartVm {
                        vm: vm_2d.clone(),
                        safe_2d: true,
                    })
                    .into(),
                ),
                ..MenuItem::default()
            }),
        ];
    }

    let vm_pause = vm.config.name.clone();
    let vm_stop = vm.config.name.clone();
    let vm_reset = vm.config.name.clone();
    let vm_fresh = vm.config.name.clone();
    let vm_2d = vm.config.name.clone();

    let mut entries = vec![
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-power-pause"),
            icon: Some(if is_paused {
                Icon::PlayArrow
            } else {
                Icon::Pause
            }),
            label: if is_paused { "Resume" } else { "Pause" }.into(),
            on_click: Some((move || Msg::TogglePauseVm(vm_pause.clone())).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-power-shutdown"),
            icon: Some(Icon::PowerSettingsNew),
            label: "Shut Down".into(),
            on_click: Some((move || Msg::ShutdownVm(vm_stop.clone())).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Separator,
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-power-reset"),
            icon: Some(Icon::RestartAlt),
            label: "Force Reset".into(),
            danger: true,
            on_click: Some(
                (move || Msg::ResetVm {
                    vm: vm_reset.clone(),
                    recreate_ephemeral: false,
                    safe_2d: false,
                })
                .into(),
            ),
            ..MenuItem::default()
        }),
    ];

    if is_ephemeral {
        entries.push(MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-power-fresh"),
            icon: Some(Icon::Sync),
            label: "Restart Fresh".into(),
            danger: true,
            on_click: Some(
                (move || Msg::RequestDiscardEphemeral {
                    vm: vm_fresh.clone(),
                    safe_2d: false,
                })
                .into(),
            ),
            ..MenuItem::default()
        }));
    }

    entries.push(MenuEntry::Item(MenuItem {
        key: NodeKey::named("mi-power-safe-2d"),
        icon: Some(Icon::Monitor),
        label: "Reboot in Safe 2D".into(),
        danger: true,
        on_click: Some(
            (move || {
                if is_ephemeral {
                    Msg::RequestDiscardEphemeral {
                        vm: vm_2d.clone(),
                        safe_2d: true,
                    }
                } else {
                    Msg::ResetVm {
                        vm: vm_2d.clone(),
                        recreate_ephemeral: false,
                        safe_2d: true,
                    }
                }
            })
            .into(),
        ),
        ..MenuItem::default()
    }));

    entries
}

fn build_card_menu_entries(vm: &VmSnapshot) -> Vec<MenuEntry<Msg>> {
    let is_active = vm.status.state == "running" || vm.status.state == "paused";
    let vm_open = vm.config.name.clone();
    let vm_2d = vm.config.name.clone();
    let vm_stop = vm.config.name.clone();
    let vm_prefs = vm.config.name.clone();
    let vm_del = vm.config.name.clone();

    let mut entries = Vec::new();
    if is_active {
        entries.push(MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-card-open"),
            icon: Some(Icon::Monitor),
            label: "Open Display".into(),
            on_click: Some(
                (move || Msg::OpenVm {
                    vm: vm_open.clone(),
                    auto_start: false,
                })
                .into(),
            ),
            ..MenuItem::default()
        }));
        entries.push(MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-card-stop"),
            icon: Some(Icon::PowerSettingsNew),
            label: "Shut Down".into(),
            on_click: Some((move || Msg::ShutdownVm(vm_stop.clone())).into()),
            ..MenuItem::default()
        }));
    } else {
        entries.push(MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-card-start"),
            icon: Some(Icon::PlayArrow),
            label: "Start".into(),
            on_click: Some(
                (move || Msg::StartVm {
                    vm: vm_open.clone(),
                    safe_2d: false,
                })
                .into(),
            ),
            ..MenuItem::default()
        }));
        entries.push(MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-card-start-2d"),
            icon: Some(Icon::Monitor),
            label: "Start in Safe 2D".into(),
            on_click: Some(
                (move || Msg::StartVm {
                    vm: vm_2d.clone(),
                    safe_2d: true,
                })
                .into(),
            ),
            ..MenuItem::default()
        }));
    }

    entries.push(MenuEntry::Item(MenuItem {
        key: NodeKey::named("mi-card-prefs"),
        icon: Some(Icon::Settings),
        label: "Preferences…".into(),
        on_click: Some(
            (move || Msg::OpenPrefs {
                vm: vm_prefs.clone(),
                tab: PrefsTab::Resources,
            })
            .into(),
        ),
        ..MenuItem::default()
    }));
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::Item(MenuItem {
        key: NodeKey::named("mi-card-delete"),
        icon: Some(Icon::Delete),
        label: "Delete…".into(),
        danger: true,
        on_click: Some((move || Msg::RequestDeleteVm(vm_del.clone())).into()),
        ..MenuItem::default()
    }));

    entries
}

// ── Numeric Stepper (`−` [input] unit `+`) ───────────────────────────────────

#[allow(
    clippy::too_many_arguments,
    reason = "declarative stepper builder helper"
)]
fn numeric_stepper<FDec, FInc, FIn>(
    key: NodeKey,
    input_state: &TextInputState,
    unit: Option<&str>,
    can_dec: bool,
    can_inc: bool,
    on_dec: FDec,
    on_inc: FInc,
    on_input: FIn,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg>
where
    FDec: Fn() -> Msg + 'static,
    FInc: Fn() -> Msg + 'static,
    FIn: Fn(&InputEvent) -> Option<Msg> + 'static,
{
    let s = &theme.scheme;
    let mut r = row()
        .items_center()
        .gap(SPACE[1])
        .child(button(
            theme,
            ctx.widgets(),
            Button::new(key.child("dec"), "−")
                .tone(ButtonTone::Tonal)
                .size(ButtonSize::S)
                .disabled(!can_dec)
                .on_click(on_dec),
        ))
        .child(box_().w(68.0).child(text_input(
            theme,
            ctx.interaction,
            input_state,
            TextInput {
                key: key.child("input"),
                placeholder: String::new(),
                lead_icon: None,
                radius: RADII.md,
                error: None,
                on_event: Some(Box::new(on_input)),
            },
        )));

    if let Some(u) = unit {
        r = r.child(text(u, TypeStyle::LABEL_S, s.on_surface_variant));
    }

    r.child(button(
        theme,
        ctx.widgets(),
        Button::new(key.child("inc"), "+")
            .tone(ButtonTone::Tonal)
            .size(ButtonSize::S)
            .disabled(!can_inc)
            .on_click(on_inc),
    ))
}

// ── Libadwaita-style VM Preferences Modal ────────────────────────────────────

pub(super) fn build_prefs_dialog(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    prefs: &PrefsDialogState,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let is_running = vm.status.state == "running" || vm.status.state == "paused";
    let tab_idx = match prefs.tab {
        PrefsTab::Resources => Some(0),
        PrefsTab::Devices => Some(1),
        PrefsTab::Network => Some(2),
    };

    let tab_bar = segmented_animated(
        NodeKey::named("prefs-tab-seg"),
        SegmentedStyle::Veil,
        tab_idx,
        theme,
        ctx.anim,
        vec![
            SegmentedItem::new()
                .label("Hardware")
                .on_click(|| Msg::SetPrefsTab(PrefsTab::Resources)),
            SegmentedItem::new()
                .label("Devices")
                .on_click(|| Msg::SetPrefsTab(PrefsTab::Devices)),
            SegmentedItem::new()
                .label("Network")
                .on_click(|| Msg::SetPrefsTab(PrefsTab::Network)),
        ],
    );

    let tab_body = match prefs.tab {
        PrefsTab::Resources => build_prefs_resources(app, vm, prefs, is_running, theme, ctx),
        PrefsTab::Devices => build_prefs_devices(vm, theme, ctx),
        PrefsTab::Network => build_prefs_network(app, vm, theme, ctx),
    };

    let scrolled_body = scroll_area(
        ScrollArea {
            key: NodeKey::named("prefs-dialog-scroll"),
            extent: ScrollExtent::AtMost(420.0),
            options: ScrollAreaOptions {
                gap: SPACE[3],
                ..ScrollAreaOptions::default()
            },
        },
        theme,
        ctx.widgets(),
        vec![tab_body],
    );

    let subtitle = if is_running {
        Some("Applies on next boot".into())
    } else {
        None
    };

    let card = dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("vm-prefs-dialog"),
            icon: Some(Icon::Tune),
            title: vm.config.name.clone(),
            subtitle,
            body: None,
            width: Some(600.0),
            content: vec![tab_bar, scrolled_body],
            actions: vec![button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("prefs-done"), "Done")
                    .tone(ButtonTone::Filled)
                    .on_click(|| Msg::ClosePrefs),
            )],
        },
    );

    scrim()
        .id(NodeKey::named("vm-prefs-scrim"))
        .overlay()
        .items_center()
        .justify_center()
        .on_click(|| Msg::ClosePrefs)
        .child(card)
}

fn build_prefs_resources(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    prefs: &PrefsDialogState,
    is_running: bool,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mut rows = Vec::new();

    let cur_vcpus = vm.config.vcpus;
    let vm_dec_cpu = vm.config.name.clone();
    let vm_inc_cpu = vm.config.name.clone();
    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("prefs-row-vcpus")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("CPUs", None, false, theme),
            numeric_stepper(
                NodeKey::named("prefs-vcpu-stepper"),
                &prefs.vcpus_input,
                None,
                cur_vcpus > MIN_VCPUS,
                cur_vcpus < MAX_VCPUS,
                move || Msg::SetVmVcpus {
                    vm: vm_dec_cpu.clone(),
                    vcpus: cur_vcpus.saturating_sub(1),
                },
                move || Msg::SetVmVcpus {
                    vm: vm_inc_cpu.clone(),
                    vcpus: cur_vcpus.saturating_add(1),
                },
                |ev| Some(Msg::PrefsVcpusInput(ev.clone())),
                theme,
                ctx,
            ),
        ],
    ));

    let cur_mem_gib = (vm.config.memory_mib / 1024).max(MIN_MEMORY_GIB);
    let vm_dec_ram = vm.config.name.clone();
    let vm_inc_ram = vm.config.name.clone();
    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("prefs-row-ram")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Memory", None, false, theme),
            numeric_stepper(
                NodeKey::named("prefs-ram-stepper"),
                &prefs.memory_gib_input,
                Some("GiB"),
                cur_mem_gib > MIN_MEMORY_GIB,
                cur_mem_gib < MAX_MEMORY_GIB,
                move || Msg::SetVmMemory {
                    vm: vm_dec_ram.clone(),
                    memory_mib: cur_mem_gib.saturating_sub(1) * 1024,
                },
                move || Msg::SetVmMemory {
                    vm: vm_inc_ram.clone(),
                    memory_mib: cur_mem_gib.saturating_add(1) * 1024,
                },
                |ev| Some(Msg::PrefsMemoryInput(ev.clone())),
                theme,
                ctx,
            ),
        ],
    ));

    // Graphics mode
    let gfx_selected = match vm.config.graphics {
        GraphicsMode::Safe2d => Some(1),
        GraphicsMode::Auto
        | GraphicsMode::Venus
        | GraphicsMode::NativeContext
        | GraphicsMode::Virgl => Some(0),
    };
    let vm_gfx_auto = vm.config.name.clone();
    let vm_gfx_2d = vm.config.name.clone();
    let gfx_sub = match (is_running, vm.status.graphics_backend) {
        (true, Some(backend)) => Some(format!("{backend:?}")),
        _ => None,
    };
    rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("prefs-row-graphics")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Graphics", gfx_sub.as_deref(), false, theme),
            box_().w(188.0).child(segmented_animated(
                NodeKey::named("prefs-graphics-seg"),
                SegmentedStyle::Veil,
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

    // Disk & Ephemeral overlay
    if let Some(disk_path) = &vm.config.disk {
        let disk_label = short_path(disk_path);
        if vm.config.mode == CreationMode::BootDiskImage {
            let eph_on = if is_running {
                vm.status.ephemeral
            } else {
                app.ephemeral_enabled(vm)
            };
            let vm_eph = vm.config.name.clone();
            rows.push(list_row(
                ListRow {
                    key: Some(NodeKey::named("prefs-row-ephemeral")),
                    selected: false,
                    on_click: None,
                    below: None,
                },
                theme,
                vec![
                    list_row_text("Ephemeral", Some(&disk_label), false, theme),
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
                                key: NodeKey::named("prefs-switch-ephemeral"),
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
                    key: Some(NodeKey::named("prefs-row-disk")),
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

    // Danger Zone (clean single row separated by space)
    let delete_vm = vm.config.name.clone();
    let danger = list_group(
        ListFill::Veil,
        theme,
        vec![list_row(
            ListRow {
                key: Some(NodeKey::named("prefs-row-delete")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("Delete VM", None, false, theme),
                button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("prefs-btn-delete"), "Delete")
                        .lead_icon(Icon::Delete)
                        .tone(ButtonTone::Destructive)
                        .size(ButtonSize::S)
                        .on_click(move || Msg::RequestDeleteVm(delete_vm.clone())),
                ),
            ],
        )],
    );

    col()
        .w_full()
        .gap(SPACE[3])
        .child(list_group(ListFill::Veil, theme, rows))
        .child(danger)
}

fn build_prefs_devices(vm: &VmSnapshot, theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    // CD-ROM / ISO row
    let iso_sub = vm.config.iso.as_deref().map(short_path);
    let vm_insert = vm.config.name.clone();
    let vm_eject = vm.config.name.clone();
    let has_iso = vm.config.iso.is_some();

    let media_group = list_group(
        ListFill::Veil,
        theme,
        vec![list_row(
            ListRow {
                key: Some(NodeKey::named("prefs-row-iso")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("ISO", iso_sub.as_deref(), false, theme),
                row()
                    .gap(SPACE[1])
                    .items_center()
                    .child(button(
                        theme,
                        ctx.widgets(),
                        Button::new(NodeKey::named("prefs-insert-iso"), "Insert…")
                            .tone(ButtonTone::Tonal)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::PickInsertIso(vm_insert.clone())),
                    ))
                    .child_opt(has_iso.then(|| {
                        button(
                            theme,
                            ctx.widgets(),
                            Button::new(NodeKey::named("prefs-eject-iso"), "Eject")
                                .tone(ButtonTone::Text)
                                .size(ButtonSize::S)
                                .on_click(move || Msg::EjectIso(vm_eject.clone())),
                        )
                    })),
            ],
        )],
    );

    // Shared Folders group
    let qga_ready = vm.status.guest_agent;
    let mut folder_rows = Vec::new();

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

        let sub = folder.host_path.display().to_string();
        let share_active = qga_ready && vm.active_shares.contains(&folder.tag);
        let row_key = NodeKey::named("prefs-share-row").child(folder.tag.as_str());

        folder_rows.push(list_row(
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
                    .child_opt(share_active.then(|| {
                        button(
                            theme,
                            ctx.widgets(),
                            Button::new(row_key.child("mount"), "Mount")
                                .tone(ButtonTone::Tonal)
                                .size(ButtonSize::S)
                                .on_click(move || Msg::MountSharedFolderQga {
                                    vm: vm_mount.clone(),
                                    tag: tag_mount.clone(),
                                    readonly: ro_mount,
                                }),
                        )
                    }))
                    .child(icon_button(
                        theme,
                        ctx.widgets(),
                        IconButton::new(row_key.child("copy"), Icon::ContentCopy)
                            .tone(ButtonTone::Text)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::CopyMountCommand {
                                tag: tag_copy.clone(),
                                readonly: ro_copy,
                            }),
                    ))
                    .child(icon_button(
                        theme,
                        ctx.widgets(),
                        IconButton::new(row_key.child("rm"), Icon::Delete)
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
    folder_rows.push(list_row(
        ListRow {
            key: Some(NodeKey::named("prefs-add-folder-row")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Shared folders", None, false, theme),
            button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("prefs-btn-add-folder"), "Add…")
                    .lead_icon(Icon::Folder)
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::PickAddSharedFolder(vm_add.clone())),
            ),
        ],
    ));

    col()
        .w_full()
        .gap(SPACE[3])
        .child(media_group)
        .child(list_group(ListFill::Veil, theme, folder_rows))
}

fn build_prefs_network(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let online = vm.config.network.online;
    let vm_net = vm.config.name.clone();

    let mut rows = vec![list_row(
        ListRow {
            key: Some(NodeKey::named("prefs-row-net-online")),
            selected: false,
            on_click: None,
            below: None,
        },
        theme,
        vec![
            list_row_text("Network", None, false, theme),
            switch(
                Switch {
                    key: NodeKey::named("prefs-switch-net"),
                    checked: online,
                    disabled: false,
                },
                theme,
                ctx.widgets(),
                move || Msg::ToggleNetworkOnline(vm_net.clone()),
            ),
        ],
    )];

    if online {
        let ssh_port = vm
            .config
            .network
            .port_forwards
            .iter()
            .find(|p| p.protocol == PortProtocol::Tcp && p.guest_port == 22)
            .map(|p| p.host_port);
        let vm_ssh = vm.config.name.clone();
        let ssh_sub = ssh_port.map(|port| format!("localhost:{port}"));

        rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("prefs-row-ssh")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("SSH", ssh_sub.as_deref(), false, theme),
                row()
                    .gap(SPACE[1])
                    .items_center()
                    .child_opt(ssh_port.map(|port| {
                        icon_button(
                            theme,
                            ctx.widgets(),
                            IconButton::new(NodeKey::named("prefs-copy-ssh"), Icon::ContentCopy)
                                .tone(ButtonTone::Text)
                                .size(ButtonSize::S)
                                .on_click(move || Msg::CopySshCommand(port)),
                        )
                    }))
                    .child(switch(
                        Switch {
                            key: NodeKey::named("prefs-switch-ssh"),
                            checked: ssh_port.is_some(),
                            disabled: false,
                        },
                        theme,
                        ctx.widgets(),
                        move || Msg::ToggleAutoSsh(vm_ssh.clone()),
                    )),
            ],
        ));
    }

    let mut content = col()
        .w_full()
        .gap(SPACE[3])
        .child(list_group(ListFill::Veil, theme, rows));

    if online {
        let mut pf_rows = Vec::new();
        for pf in &vm.config.network.port_forwards {
            let proto = match pf.protocol {
                PortProtocol::Tcp => "TCP",
                PortProtocol::Udp => "UDP",
            };
            let title = format!("localhost:{} → guest:{}", pf.host_port, pf.guest_port);
            let vm_rm = vm.config.name.clone();
            let host_port = pf.host_port;
            let protocol = pf.protocol;
            let key = NodeKey::named("prefs-pf-row")
                .child(proto)
                .child(host_port.to_string());

            pf_rows.push(list_row(
                ListRow {
                    key: Some(key),
                    selected: false,
                    on_click: None,
                    below: None,
                },
                theme,
                vec![
                    list_row_text(&title, Some(proto), false, theme),
                    icon_button(
                        theme,
                        ctx.widgets(),
                        IconButton::new(key.child("rm"), Icon::Close)
                            .tone(ButtonTone::Text)
                            .size(ButtonSize::S)
                            .on_click(move || Msg::RemovePortForward {
                                vm: vm_rm.clone(),
                                host_port,
                                protocol,
                            }),
                    ),
                ],
            ));
        }

        let vm_add_pf = vm.config.name.clone();
        let add_bar = row()
            .w_full()
            .gap(SPACE[1])
            .items_center()
            .child(box_().flex_1().min_w(0.0).child(text_input(
                theme,
                ctx.interaction,
                &app.port_input,
                TextInput {
                    key: NodeKey::named("prefs-port-input"),
                    placeholder: "8080:80 or 8080:80/udp".into(),
                    lead_icon: Some(Icon::Lan),
                    radius: RADII.md,
                    error: app.port_input_error.clone(),
                    on_event: Some(Box::new(|ev| Some(Msg::PortInputEvent(ev.clone())))),
                },
            )))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(NodeKey::named("prefs-btn-add-port"), "Add")
                    .lead_icon(Icon::Add)
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::AddPortForward(vm_add_pf.clone())),
            ));

        pf_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("prefs-pf-add-row")),
                selected: false,
                on_click: None,
                below: Some(add_bar),
            },
            theme,
            vec![list_row_text("Port forwards", None, false, theme)],
        ));

        content = content.child(list_group(ListFill::Veil, theme, pf_rows));
    }

    content
}

// ── New VM Creation Dialog (3 instant flows) ─────────────────────────────────

pub(super) fn build_create_dialog(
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

    let media_label = dialog.media_path.as_deref().map(short_path);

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
                media_label.as_deref(),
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
        let cur_vcpus = dialog.vcpus;
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-vcpus-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("CPUs", None, false, theme),
                numeric_stepper(
                    NodeKey::named("create-vcpu-stepper"),
                    &dialog.vcpus_input,
                    None,
                    cur_vcpus > MIN_VCPUS,
                    cur_vcpus < MAX_VCPUS,
                    move || Msg::CreateSetVcpus(cur_vcpus.saturating_sub(1)),
                    move || Msg::CreateSetVcpus(cur_vcpus.saturating_add(1)),
                    |ev| Some(Msg::CreateVcpusInput(ev.clone())),
                    theme,
                    ctx,
                ),
            ],
        ));

        let cur_mem_gib = (dialog.memory_mib / 1024).max(MIN_MEMORY_GIB);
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
                numeric_stepper(
                    NodeKey::named("create-ram-stepper"),
                    &dialog.memory_gib_input,
                    Some("GiB"),
                    cur_mem_gib > MIN_MEMORY_GIB,
                    cur_mem_gib < MAX_MEMORY_GIB,
                    move || Msg::CreateSetMemory(cur_mem_gib.saturating_sub(1) * 1024),
                    move || Msg::CreateSetMemory(cur_mem_gib.saturating_add(1) * 1024),
                    |ev| Some(Msg::CreateMemoryInput(ev.clone())),
                    theme,
                    ctx,
                ),
            ],
        ));
    }

    if dialog.mode == CreationMode::InstallFromIso {
        let cur_disk_gib = dialog.disk_gib;
        form_rows.push(list_row(
            ListRow {
                key: Some(NodeKey::named("create-disk-row")),
                selected: false,
                on_click: None,
                below: None,
            },
            theme,
            vec![
                list_row_text("Disk", None, false, theme),
                numeric_stepper(
                    NodeKey::named("create-disk-stepper"),
                    &dialog.disk_gib_input,
                    Some("GiB"),
                    cur_disk_gib > MIN_DISK_GIB,
                    cur_disk_gib < MAX_DISK_GIB,
                    move || Msg::CreateSetDiskGib(cur_disk_gib.saturating_sub(4)),
                    move || Msg::CreateSetDiskGib(cur_disk_gib.saturating_add(4)),
                    |ev| Some(Msg::CreateDiskInput(ev.clone())),
                    theme,
                    ctx,
                ),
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
                list_row_text("Ephemeral", None, false, theme),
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
                list_row_text("Start now", None, false, theme),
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
                placeholder: "Name".into(),
                lead_icon: Some(Icon::DesktopWindows),
                radius: RADII.md,
                error: dialog.name_error.clone(),
                on_event: Some(Box::new(|ev| Some(Msg::CreateNameInput(ev.clone())))),
            },
        ));
    }
    content.push(list_group(ListFill::Veil, theme, form_rows));

    let submit_label = match (dialog.mode, dialog.boot_now) {
        (CreationMode::LiveIso, _) => "Start",
        (_, true) => "Create & Start",
        (_, false) => "Create",
    };

    let card = dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("create-vm-dialog"),
            icon: Some(Icon::Add),
            title: "New VM".into(),
            subtitle: None,
            body: None,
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

// ── Destructive Confirm, Drag-and-Drop, & Toast Overlays ─────────────────────

pub(super) fn build_pending_confirm(
    pending: &PendingConfirm,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let (key, icon_glyph, title, body, confirm_label) = match pending {
        PendingConfirm::DeleteVm(vm) => (
            NodeKey::named("delete-vm-confirm"),
            Icon::Delete,
            format!("Delete '{vm}'?"),
            "Deletes all configuration and disks.".to_owned(),
            "Delete".to_owned(),
        ),
        PendingConfirm::DiscardEphemeral { vm, safe_2d } => (
            NodeKey::named("discard-ephemeral-confirm"),
            Icon::RestartAlt,
            if *safe_2d {
                format!("Reboot '{vm}' in Safe 2D?")
            } else {
                format!("Restart '{vm}' fresh?")
            },
            "Unsaved changes in this session will be discarded.".to_owned(),
            if *safe_2d {
                "Reboot 2D".to_owned()
            } else {
                "Restart".to_owned()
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

pub(super) fn build_drop_overlay(theme: &Theme) -> Element<Msg> {
    let card = dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("drop-target-card"),
            icon: Some(Icon::Download),
            title: "Drop image to create VM".into(),
            subtitle: None,
            body: None,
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

pub(super) fn build_toast_overlay(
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
