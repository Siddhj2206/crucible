//! Modals, VM Preferences sheet, New VM assistant, confirmation alerts, and
//! popover menu entry builders — all built on Triton's Libadwaita-class
//! `PreferencesGroup`, typed form rows (`ActionRow`, `SwitchRow`, `ComboRow`,
//! `SpinRow`, `EntryRow`), and `AlertDialog`.

use crucible_core::{CreationMode, FeatureMode, GraphicsMode, PortProtocol};
use triton_design::icon::Icon;
use triton_design::shape::SPACE;
use triton_engine::{Element, InputEvent, Key, NodeKey, ViewContext, col, row};
use triton_kit::{
    ActionRow, AlertAction, AlertDialog, Button, ButtonSize, ButtonTone, ComboRow, DialogCard,
    EntryRow, IconButton, ListFill, MenuEntry, MenuItem, PillStatus, PreferencesGroup, ScrollArea,
    ScrollAreaOptions, ScrollExtent, SegmentedItem, SegmentedStyle, SpinRow, SwitchRow, TagSize,
    Theme, action_row, button, combo_row, dialog_card, entry_row, icon_button, preferences_group,
    scroll_area, segmented_animated, spin_row, switch_row, tag,
};

use super::short_path;
use crate::gui::state::{
    CreateDialogState, CrucibleApp, KeyChordPreset, MAX_DISK_GIB, MAX_MEMORY_GIB, MAX_VCPUS,
    MIN_DISK_GIB, MIN_MEMORY_GIB, MIN_VCPUS, Msg, PendingConfirm, PrefsDialogState, PrefsTab,
};
use crate::gui::viewport::DisplayScaleMode;
use crate::gui::watcher::VmSnapshot;

// ── Popover Menu Entry Builders (anchored by `with_popover_menu`) ────────────

pub(super) fn build_display_menu_entries(
    app: &CrucibleApp,
    vm: &VmSnapshot,
) -> Vec<MenuEntry<Msg>> {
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

pub(super) fn build_send_keys_menu_entries() -> Vec<MenuEntry<Msg>> {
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

pub(super) fn build_checkpoints_menu_entries(vm: &VmSnapshot) -> Vec<MenuEntry<Msg>> {
    use crucible_vmm::virtio::input::InputArbitrationPolicy;

    let vm_save = vm.config.name.clone();
    let vm_shot = vm.config.name.clone();
    let vm_rel = vm.config.name.clone();
    let cur_policy = vm.input_policy.unwrap_or(InputArbitrationPolicy::CoPilot);
    let vm_p1 = vm.config.name.clone();
    let vm_p2 = vm.config.name.clone();
    let vm_p3 = vm.config.name.clone();

    let mut entries = vec![
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-cp-save"),
            icon: Some(Icon::Add),
            label: "Save Checkpoint".into(),
            on_click: Some((move || Msg::SaveCheckpoint(vm_save.clone())).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-cp-screenshot"),
            icon: Some(Icon::Crop),
            label: "Take Screenshot".into(),
            on_click: Some((move || Msg::TakeScreenshot(vm_shot.clone())).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-cp-release-agent"),
            icon: Some(Icon::Keyboard),
            label: "Release Agent Input".into(),
            on_click: Some((move || Msg::ReleaseAgentInput(vm_rel.clone())).into()),
            ..MenuItem::default()
        }),
        MenuEntry::Separator,
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-policy-copilot"),
            label: "Input: Co-Pilot".into(),
            checked: Some(cur_policy == InputArbitrationPolicy::CoPilot),
            on_click: Some(
                (move || Msg::SetInputPolicy {
                    vm: vm_p1.clone(),
                    policy: InputArbitrationPolicy::CoPilot,
                })
                .into(),
            ),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-policy-human-priority"),
            label: "Input: Human Priority".into(),
            checked: Some(cur_policy == InputArbitrationPolicy::HumanPriority),
            on_click: Some(
                (move || Msg::SetInputPolicy {
                    vm: vm_p2.clone(),
                    policy: InputArbitrationPolicy::HumanPriority,
                })
                .into(),
            ),
            ..MenuItem::default()
        }),
        MenuEntry::Item(MenuItem {
            key: NodeKey::named("mi-policy-human-only"),
            label: "Input: Human Only".into(),
            checked: Some(cur_policy == InputArbitrationPolicy::HumanOnly),
            on_click: Some(
                (move || Msg::SetInputPolicy {
                    vm: vm_p3.clone(),
                    policy: InputArbitrationPolicy::HumanOnly,
                })
                .into(),
            ),
            ..MenuItem::default()
        }),
    ];

    if !vm.checkpoints.is_empty() {
        entries.push(MenuEntry::Separator);
        for cp in vm.checkpoints.iter().rev() {
            let vm_rw = vm.config.name.clone();
            let cp_name = cp.name.clone();
            let label = format!(
                "Rewind: {} ({:.1} ms)",
                cp.name,
                cp.elapsed_us as f64 / 1000.0
            );
            entries.push(MenuEntry::Item(MenuItem {
                key: NodeKey::named("mi-cp-rewind").child(&cp.name),
                icon: Some(Icon::RestartAlt),
                label,
                on_click: Some(
                    (move || Msg::RewindCheckpoint {
                        vm: vm_rw.clone(),
                        name: cp_name.clone(),
                    })
                    .into(),
                ),
                ..MenuItem::default()
            }));
        }
        if let Some(latest) = vm.checkpoints.last() {
            let vm_del = vm.config.name.clone();
            let del_name = latest.name.clone();
            entries.push(MenuEntry::Separator);
            entries.push(MenuEntry::Item(MenuItem {
                key: NodeKey::named("mi-cp-delete-latest"),
                icon: Some(Icon::Delete),
                label: format!("Delete '{}'", latest.name),
                danger: true,
                on_click: Some(
                    (move || Msg::DeleteCheckpoint {
                        vm: vm_del.clone(),
                        name: del_name.clone(),
                    })
                    .into(),
                ),
                ..MenuItem::default()
            }));
        }
    }

    entries
}

pub(super) fn build_power_menu_entries(vm: &VmSnapshot) -> Vec<MenuEntry<Msg>> {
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

pub(super) fn build_card_menu_entries(vm: &VmSnapshot) -> Vec<MenuEntry<Msg>> {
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
        PrefsTab::Resources => build_prefs_resources(app, vm, is_running, theme, ctx),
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

    let subtitle = is_running.then(|| "Changes apply on next boot".into());

    dialog_card(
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
    )
}

fn build_prefs_resources(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    is_running: bool,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let mut rows = Vec::new();

    let vm_cpu = vm.config.name.clone();
    rows.push(spin_row(
        theme,
        ctx,
        SpinRow::new(
            NodeKey::named("prefs-row-vcpus"),
            "CPUs",
            vm.config.vcpus as f64,
            MIN_VCPUS as f64,
            MAX_VCPUS as f64,
            move |val| Msg::SetVmVcpus {
                vm: vm_cpu.clone(),
                vcpus: val.round() as u32,
            },
        )
        .icon(Icon::Memory),
    ));

    let cur_mem_gib = (vm.config.memory_mib / 1024).max(MIN_MEMORY_GIB);
    let vm_ram = vm.config.name.clone();
    rows.push(spin_row(
        theme,
        ctx,
        SpinRow::new(
            NodeKey::named("prefs-row-ram"),
            "Memory",
            cur_mem_gib as f64,
            MIN_MEMORY_GIB as f64,
            MAX_MEMORY_GIB as f64,
            move |val| Msg::SetVmMemory {
                vm: vm_ram.clone(),
                memory_mib: (val.round() as u64) * 1024,
            },
        )
        .suffix(" GiB")
        .icon(Icon::Memory),
    ));

    const GRAPHICS_CHOICES: &[(GraphicsMode, &str)] = &[
        (GraphicsMode::Auto, "3D Auto"),
        (GraphicsMode::Safe2d, "Safe 2D"),
    ];
    let gfx_selected = GRAPHICS_CHOICES
        .iter()
        .position(|(m, _)| *m == vm.config.graphics)
        .unwrap_or(0);
    let vm_gfx = vm.config.name.clone();
    let mut gfx_row = ComboRow::new(
        NodeKey::named("prefs-row-graphics"),
        "Graphics",
        GRAPHICS_CHOICES
            .iter()
            .map(|(_, label)| (*label).to_owned())
            .collect(),
        gfx_selected,
        move |idx| {
            let mode = GRAPHICS_CHOICES
                .get(idx)
                .map(|(m, _)| *m)
                .unwrap_or(GraphicsMode::Auto);
            Msg::SetGraphicsMode {
                vm: vm_gfx.clone(),
                mode,
            }
        },
    )
    .icon(Icon::Monitor);
    if is_running && let Some(backend) = vm.status.graphics_backend {
        gfx_row = gfx_row.subtitle(format!("Active: {backend:?}"));
    } else if !GRAPHICS_CHOICES
        .iter()
        .any(|(m, _)| *m == vm.config.graphics)
    {
        gfx_row = gfx_row.subtitle(format!("Configured: {:?}", vm.config.graphics));
    }
    rows.push(combo_row(theme, ctx, gfx_row));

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
                format!("{disk_label} · Base image rebuilt")
            } else {
                disk_label
            };
            rows.push(switch_row(
                theme,
                ctx,
                SwitchRow::new(
                    NodeKey::named("prefs-row-ephemeral"),
                    "Ephemeral overlay",
                    eph_on,
                    move || Msg::ToggleEphemeralPref(vm_eph.clone()),
                )
                .subtitle(sub)
                .icon(Icon::HardDrive),
            ));
        } else {
            rows.push(action_row(
                theme,
                ctx,
                ActionRow::new(NodeKey::named("prefs-row-disk"), "Primary disk")
                    .subtitle(disk_label)
                    .icon(Icon::HardDrive),
            ));
        }
    }

    const FEATURE_CHOICES: &[(FeatureMode, &str)] = &[
        (FeatureMode::Auto, "Auto"),
        (FeatureMode::Enabled, "On"),
        (FeatureMode::Disabled, "Off"),
    ];
    let sb_selected = FEATURE_CHOICES
        .iter()
        .position(|(m, _)| *m == vm.config.secure_boot)
        .unwrap_or(0);
    let vm_sb = vm.config.name.clone();
    let mut sb_row = ComboRow::new(
        NodeKey::named("prefs-row-secure-boot"),
        "Secure Boot",
        FEATURE_CHOICES
            .iter()
            .map(|(_, l)| (*l).to_owned())
            .collect(),
        sb_selected,
        move |idx| {
            let mode = FEATURE_CHOICES
                .get(idx)
                .map(|(m, _)| *m)
                .unwrap_or(FeatureMode::Auto);
            Msg::SetSecureBoot {
                vm: vm_sb.clone(),
                mode,
            }
        },
    )
    .icon(Icon::VpnKey);
    if is_running {
        sb_row = sb_row.subtitle(if vm.status.secure_boot {
            "Active (UEFI SMM)"
        } else {
            "Inactive"
        });
    } else {
        sb_row = sb_row.subtitle("UEFI Secure Boot with SMM");
    }

    let tpm_selected = FEATURE_CHOICES
        .iter()
        .position(|(m, _)| *m == vm.config.tpm)
        .unwrap_or(0);
    let vm_tpm = vm.config.name.clone();
    let mut tpm_row = ComboRow::new(
        NodeKey::named("prefs-row-tpm"),
        "TPM 2.0",
        FEATURE_CHOICES
            .iter()
            .map(|(_, l)| (*l).to_owned())
            .collect(),
        tpm_selected,
        move |idx| {
            let mode = FEATURE_CHOICES
                .get(idx)
                .map(|(m, _)| *m)
                .unwrap_or(FeatureMode::Auto);
            Msg::SetTpm {
                vm: vm_tpm.clone(),
                mode,
            }
        },
    )
    .icon(Icon::Lock);
    if is_running {
        tpm_row = tpm_row.subtitle(if vm.status.tpm {
            "Active (swtpm CRB)"
        } else {
            "Inactive"
        });
    } else {
        tpm_row = tpm_row.subtitle("Emulated TPM 2.0 (swtpm)");
    }

    let security_group = preferences_group(
        theme,
        PreferencesGroup::new()
            .title("Firmware & Security")
            .fill(ListFill::Veil)
            .row(combo_row(theme, ctx, sb_row))
            .row(combo_row(theme, ctx, tpm_row)),
    );

    let delete_vm = vm.config.name.clone();
    let delete_btn = button(
        theme,
        ctx.widgets(),
        Button::new(NodeKey::named("prefs-btn-delete"), "Delete")
            .lead_icon(Icon::Delete)
            .tone(ButtonTone::Destructive)
            .size(ButtonSize::S)
            .on_click(move || Msg::RequestDeleteVm(delete_vm.clone())),
    );
    let danger = preferences_group(
        theme,
        PreferencesGroup::new().fill(ListFill::Veil).row(action_row(
            theme,
            ctx,
            ActionRow::new(NodeKey::named("prefs-row-delete"), "Delete VM")
                .subtitle("Permanently remove configuration and disk images")
                .icon(Icon::Delete)
                .trailing(delete_btn),
        )),
    );

    col()
        .w_full()
        .gap(SPACE[3])
        .child(preferences_group(
            theme,
            PreferencesGroup::new()
                .title("Compute & Storage")
                .fill(ListFill::Veil)
                .rows(rows),
        ))
        .child(security_group)
        .child(danger)
}

fn build_prefs_devices(vm: &VmSnapshot, theme: &Theme, ctx: &mut ViewContext<'_>) -> Element<Msg> {
    let iso_sub = vm
        .config
        .iso
        .as_deref()
        .map(short_path)
        .unwrap_or_else(|| "Empty".into());
    let vm_insert = vm.config.name.clone();
    let vm_eject = vm.config.name.clone();
    let has_iso = vm.config.iso.is_some();

    let iso_trailing = row()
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
        }));
    let media_group = preferences_group(
        theme,
        PreferencesGroup::new()
            .title("Optical Media")
            .fill(ListFill::Veil)
            .row(action_row(
                theme,
                ctx,
                ActionRow::new(NodeKey::named("prefs-row-iso"), "ISO image")
                    .subtitle(iso_sub)
                    .icon(Icon::HardDrive)
                    .trailing(iso_trailing),
            )),
    );

    let guest_agent_ready = vm.status.guest_agent;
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
        let share_active = guest_agent_ready && vm.active_shares.contains(&folder.tag);
        let row_key = NodeKey::named("prefs-share-row").child(folder.tag.as_str());

        let trailing = row()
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
                        .on_click(move || Msg::MountSharedFolderGuestd {
                            vm: vm_mount.clone(),
                            tag: tag_mount.clone(),
                            readonly: ro_mount,
                        }),
                )
            }));

        let copy_btn = icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(row_key.child("copy"), Icon::ContentCopy)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::CopyMountCommand {
                    tag: tag_copy.clone(),
                    readonly: ro_copy,
                }),
        );
        let rm_btn = icon_button(
            theme,
            ctx.widgets(),
            IconButton::new(row_key.child("rm"), Icon::Delete)
                .tone(ButtonTone::Text)
                .size(ButtonSize::S)
                .on_click(move || Msg::RemoveSharedFolder {
                    vm: vm_rm.clone(),
                    tag: tag_rm.clone(),
                }),
        );
        folder_rows.push(action_row(
            theme,
            ctx,
            ActionRow::new(row_key, &folder.tag)
                .subtitle(sub)
                .icon(Icon::Folder)
                .trailing(trailing)
                .hover_action(copy_btn)
                .hover_action(rm_btn),
        ));
    }

    let vm_add = vm.config.name.clone();
    let add_folder_btn = button(
        theme,
        ctx.widgets(),
        Button::new(NodeKey::named("prefs-btn-add-folder"), "Add…")
            .lead_icon(Icon::Add)
            .tone(ButtonTone::Tonal)
            .size(ButtonSize::S)
            .on_click(move || Msg::PickAddSharedFolder(vm_add.clone())),
    );
    folder_rows.push(action_row(
        theme,
        ctx,
        ActionRow::new(NodeKey::named("prefs-add-folder-row"), "Share host folder")
            .subtitle("Expose a directory via virtiofs")
            .icon(Icon::Folder)
            .trailing(add_folder_btn),
    ));

    col()
        .w_full()
        .gap(SPACE[3])
        .child(media_group)
        .child(preferences_group(
            theme,
            PreferencesGroup::new()
                .title("Shared Folders")
                .fill(ListFill::Veil)
                .rows(folder_rows),
        ))
}

fn build_prefs_network(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    theme: &Theme,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let online = vm.config.network.online;
    let vm_net = vm.config.name.clone();

    let mut conn_rows = vec![switch_row(
        theme,
        ctx,
        SwitchRow::new(
            NodeKey::named("prefs-row-net-online"),
            "Network",
            online,
            move || Msg::ToggleNetworkOnline(vm_net.clone()),
        )
        .subtitle("User-mode networking via passt")
        .icon(Icon::Lan),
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

        let mut ssh_row = SwitchRow::new(
            NodeKey::named("prefs-row-ssh"),
            "SSH forwarding",
            ssh_port.is_some(),
            move || Msg::ToggleAutoSsh(vm_ssh.clone()),
        )
        .icon(Icon::Terminal);
        if let Some(port) = ssh_port {
            ssh_row = ssh_row.subtitle(format!("localhost:{port} → guest:22"));
        }
        conn_rows.push(switch_row(theme, ctx, ssh_row));

        if let Some(port) = ssh_port {
            conn_rows.push(action_row(
                theme,
                ctx,
                ActionRow::new(NodeKey::named("prefs-row-ssh-copy"), "Copy SSH command")
                    .subtitle(format!("ssh -p {port} localhost"))
                    .icon(Icon::ContentCopy)
                    .on_click(move || Msg::CopySshCommand(port)),
            ));
        }
    }

    let mut content = col().w_full().gap(SPACE[3]).child(preferences_group(
        theme,
        PreferencesGroup::new()
            .title("Connectivity")
            .fill(ListFill::Veil)
            .rows(conn_rows),
    ));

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

            let trailing = row()
                .items_center()
                .gap(SPACE[1])
                .child(tag(proto, None, PillStatus::Neutral, TagSize::S, theme))
                .child(icon_button(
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
                ));
            pf_rows.push(action_row(
                theme,
                ctx,
                ActionRow::new(key, title).trailing(trailing),
            ));
        }

        let vm_add_pf = vm.config.name.clone();
        let mut add_entry = EntryRow::new(
            NodeKey::named("prefs-pf-add-row"),
            "Add port forward",
            &app.port_input,
            |ev| {
                (!matches!(ev, InputEvent::KeyDown { key: Key::Tab, .. }))
                    .then(|| Msg::PortInputEvent(ev.clone()))
            },
        )
        .placeholder("8080:80 or 8080:80/udp")
        .icon(Icon::Add);
        if let Some(err) = &app.port_input_error {
            add_entry = add_entry.error(err);
        }
        pf_rows.push(entry_row(theme, ctx, add_entry));

        content = content.child(preferences_group(
            theme,
            PreferencesGroup::new()
                .title("Port Forwards")
                .fill(ListFill::Veil)
                .header_suffix(button(
                    theme,
                    ctx.widgets(),
                    Button::new(NodeKey::named("prefs-btn-add-port"), "Add")
                        .lead_icon(Icon::Add)
                        .tone(ButtonTone::Tonal)
                        .size(ButtonSize::S)
                        .on_click(move || Msg::AddPortForward(vm_add_pf.clone())),
                ))
                .rows(pf_rows),
        ));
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

    let mut form_rows = Vec::new();

    if dialog.mode != CreationMode::LiveIso {
        let mut name_row = EntryRow::new(
            NodeKey::named("create-name-row"),
            "Name",
            &dialog.name,
            |ev| {
                (!matches!(ev, InputEvent::KeyDown { key: Key::Tab, .. }))
                    .then(|| Msg::CreateNameInput(ev.clone()))
            },
        )
        .placeholder("e.g. mercury-dev")
        .icon(Icon::DesktopWindows);
        if let Some(err) = &dialog.name_error {
            name_row = name_row.error(err);
        }
        form_rows.push(entry_row(theme, ctx, name_row));
    }

    let media_label = dialog
        .media_path
        .as_deref()
        .map(short_path)
        .unwrap_or_else(|| "None selected".into());
    let browse_btn = button(
        theme,
        ctx.widgets(),
        Button::new(NodeKey::named("create-pick-media"), "Browse…")
            .lead_icon(Icon::FolderOpen)
            .tone(ButtonTone::Tonal)
            .size(ButtonSize::S)
            .on_click(|| Msg::CreatePickMedia),
    );
    form_rows.push(action_row(
        theme,
        ctx,
        ActionRow::new(
            NodeKey::named("create-media-row"),
            match dialog.mode {
                CreationMode::BootDiskImage => "Disk image",
                CreationMode::InstallFromIso | CreationMode::LiveIso => "ISO image",
            },
        )
        .subtitle(media_label)
        .icon(Icon::FolderOpen)
        .trailing(browse_btn),
    ));

    if dialog.mode != CreationMode::LiveIso {
        form_rows.push(spin_row(
            theme,
            ctx,
            SpinRow::new(
                NodeKey::named("create-vcpus-row"),
                "CPUs",
                dialog.vcpus as f64,
                MIN_VCPUS as f64,
                MAX_VCPUS as f64,
                |val| Msg::CreateSetVcpus(val.round() as u32),
            )
            .icon(Icon::Memory),
        ));

        let cur_mem_gib = (dialog.memory_mib / 1024).max(MIN_MEMORY_GIB);
        form_rows.push(spin_row(
            theme,
            ctx,
            SpinRow::new(
                NodeKey::named("create-ram-row"),
                "Memory",
                cur_mem_gib as f64,
                MIN_MEMORY_GIB as f64,
                MAX_MEMORY_GIB as f64,
                |val| Msg::CreateSetMemory((val.round() as u64) * 1024),
            )
            .suffix(" GiB")
            .icon(Icon::Memory),
        ));
    }

    if dialog.mode == CreationMode::InstallFromIso {
        form_rows.push(spin_row(
            theme,
            ctx,
            SpinRow::new(
                NodeKey::named("create-disk-row"),
                "Disk",
                dialog.disk_gib as f64,
                MIN_DISK_GIB as f64,
                MAX_DISK_GIB as f64,
                |val| Msg::CreateSetDiskGib(val.round() as u64),
            )
            .suffix(" GiB")
            .icon(Icon::HardDrive),
        ));
    }

    if dialog.mode == CreationMode::BootDiskImage {
        form_rows.push(switch_row(
            theme,
            ctx,
            SwitchRow::new(
                NodeKey::named("create-ephemeral-row"),
                "Ephemeral",
                dialog.ephemeral_overlay,
                || Msg::CreateToggleEphemeral,
            )
            .subtitle("Discard disk changes on shutdown")
            .icon(Icon::Sync),
        ));
    }

    if dialog.mode != CreationMode::LiveIso {
        const FEATURE_CHOICES: &[(FeatureMode, &str)] = &[
            (FeatureMode::Auto, "Auto"),
            (FeatureMode::Enabled, "On"),
            (FeatureMode::Disabled, "Off"),
        ];
        let sb_idx = FEATURE_CHOICES
            .iter()
            .position(|(m, _)| *m == dialog.secure_boot)
            .unwrap_or(0);
        form_rows.push(combo_row(
            theme,
            ctx,
            ComboRow::new(
                NodeKey::named("create-secure-boot-row"),
                "Secure Boot",
                FEATURE_CHOICES
                    .iter()
                    .map(|(_, l)| (*l).to_owned())
                    .collect(),
                sb_idx,
                |idx| {
                    let mode = FEATURE_CHOICES
                        .get(idx)
                        .map(|(m, _)| *m)
                        .unwrap_or(FeatureMode::Auto);
                    Msg::CreateSetSecureBoot(mode)
                },
            )
            .icon(Icon::VpnKey),
        ));

        let tpm_idx = FEATURE_CHOICES
            .iter()
            .position(|(m, _)| *m == dialog.tpm)
            .unwrap_or(0);
        form_rows.push(combo_row(
            theme,
            ctx,
            ComboRow::new(
                NodeKey::named("create-tpm-row"),
                "TPM 2.0",
                FEATURE_CHOICES
                    .iter()
                    .map(|(_, l)| (*l).to_owned())
                    .collect(),
                tpm_idx,
                |idx| {
                    let mode = FEATURE_CHOICES
                        .get(idx)
                        .map(|(m, _)| *m)
                        .unwrap_or(FeatureMode::Auto);
                    Msg::CreateSetTpm(mode)
                },
            )
            .icon(Icon::Lock),
        ));

        form_rows.push(switch_row(
            theme,
            ctx,
            SwitchRow::new(
                NodeKey::named("create-boot-now-row"),
                "Start now",
                dialog.boot_now,
                || Msg::CreateToggleBootNow,
            )
            .icon(Icon::PlayArrow),
        ));
    }

    let submit_label = match (dialog.mode, dialog.boot_now) {
        (CreationMode::LiveIso, _) => "Start",
        (_, true) => "Create & Start",
        (_, false) => "Create",
    };

    let form_scroll = scroll_area(
        ScrollArea {
            key: NodeKey::named("create-dialog-scroll"),
            extent: ScrollExtent::AtMost(420.0),
            options: ScrollAreaOptions {
                gap: SPACE[2],
                ..ScrollAreaOptions::default()
            },
        },
        theme,
        ctx.widgets(),
        vec![preferences_group(
            theme,
            PreferencesGroup::new().fill(ListFill::Veil).rows(form_rows),
        )],
    );

    dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("create-vm-dialog"),
            icon: Some(Icon::Add),
            title: "New VM".into(),
            subtitle: dialog.detected_os.map(|os| format!("Detected: {os}")),
            body: None,
            width: Some(540.0),
            content: vec![mode_seg, form_scroll],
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
    )
}

// ── Destructive AlertDialog & Drag-and-Drop Card ─────────────────────────────

pub(super) fn build_pending_confirm(pending: &PendingConfirm) -> AlertDialog<Msg> {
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
        PendingConfirm::RewindCheckpoint { vm, name } => (
            NodeKey::named("rewind-checkpoint-confirm"),
            Icon::RestartAlt,
            format!("Rewind '{vm}' to '{name}'?"),
            "Current unsaved RAM and disk changes since this checkpoint will be discarded."
                .to_owned(),
            "Rewind".to_owned(),
        ),
    };

    AlertDialog::new(key, title)
        .icon(icon_glyph)
        .body(body)
        .on_dismiss(|| Msg::CancelConfirm)
        .action(AlertAction::cancel(key.child("cancel"), "Cancel", || {
            Msg::CancelConfirm
        }))
        .action(AlertAction::destructive(
            key.child("confirm"),
            confirm_label,
            || Msg::ConfirmPending,
        ))
}

pub(super) fn build_drop_overlay(theme: &Theme) -> Element<Msg> {
    dialog_card(
        theme,
        DialogCard {
            key: NodeKey::named("drop-target-card"),
            icon: Some(Icon::Download),
            title: "Drop image to create VM".into(),
            subtitle: Some("ISO, IMG, or RAW".into()),
            body: None,
            width: Some(420.0),
            content: Vec::new(),
            actions: Vec::new(),
        },
    )
}
