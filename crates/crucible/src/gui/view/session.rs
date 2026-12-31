//! Live capabilities and controls come from the supervisor and cua.sock.
use crate::gui::{
    state::{CrucibleApp, Msg},
    watcher::VmSnapshot,
};
use crucible_vmm::virtio::input::InputArbitrationPolicy;
use triton_design::{icon::Icon, shape::SPACE};
use triton_engine::{Element, NodeKey, ViewContext, col, row};
use triton_kit::{
    ActionRow, Button, ButtonSize, ButtonTone, ComboRow, PreferencesGroup, action_row, button,
    combo_row, preferences_group,
};

pub(super) fn session(
    app: &CrucibleApp,
    vm: &VmSnapshot,
    ctx: &mut ViewContext<'_>,
) -> Element<Msg> {
    let theme = &app.theme.for_desktop(ctx.desktop_preferences());
    let name = &vm.config.name;
    let status = &vm.status;
    let mut page = col().w_full().gap(SPACE[4]);
    let mut runtime = PreferencesGroup::new().title(if status.ephemeral {
        "Temporary session"
    } else {
        "Current session"
    });
    if vm.graphics_error {
        let target = name.clone();
        let mut warning = ActionRow::new("graphics-error", "The 3D renderer reported an error")
            .icon(Icon::Monitor)
            .subtitle("If the display is blank, use Safe 2D on the next boot.");
        if !vm.transient {
            warning = warning.trailing(button(
                theme,
                ctx.widgets(),
                Button::new("safe-next", "Use Safe 2D")
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .disabled(vm.config.graphics == crucible_core::GraphicsMode::Safe2d)
                    .on_click(move || Msg::SetGraphicsMode {
                        vm: target.clone(),
                        mode: crucible_core::GraphicsMode::Safe2d,
                    }),
            ));
        }
        runtime = runtime.row(action_row(theme, ctx, warning));
    }
    let mut info = Vec::new();
    if status.headless {
        info.push("Headless".into());
    } else {
        if let Some(gfx) = status.graphics_backend {
            info.push(format!("{gfx:?}"));
        }
        if let Some((w, h)) = app.viewports.resolution(name).or(status.display_size) {
            info.push(format!("{w} × {h}"));
        }
    }
    if let Some(cap) = &vm.capabilities {
        if cap.dmabuf {
            info.push("DMA-BUF".into());
        }
        if cap.networking {
            info.push("Network".into());
        }
        if cap.vsock {
            info.push("VSOCK".into());
        }
        for (i, reason) in cap.degraded.iter().enumerate() {
            runtime = runtime.row(action_row(
                theme,
                ctx,
                ActionRow::new(("degraded", i), "Unavailable at boot").subtitle(reason),
            ));
        }
    }
    if status.guest_agent {
        info.push("Guest agent connected".into());
    }
    let paused = status.state == "paused";
    let target = name.clone();
    let mut machine = ActionRow::new("runtime", if paused { "Paused" } else { "Running" })
        .icon(Icon::Monitor)
        .trailing(button(
            theme,
            ctx.widgets(),
            Button::new("pause", if paused { "Resume" } else { "Pause" })
                .tone(ButtonTone::Tonal)
                .size(ButtonSize::S)
                .on_click(move || Msg::TogglePauseVm(target.clone())),
        ));
    if !info.is_empty() {
        machine = machine.subtitle(info.join("  ·  "));
    }
    runtime = runtime.row(action_row(theme, ctx, machine));
    let stop = name.clone();
    let shutdown = ActionRow::new("session-stop", "Shut down")
        .icon(Icon::PowerSettingsNew)
        .subtitle(if status.ephemeral {
            "Disk changes will be discarded"
        } else {
            "Send the guest a power button press"
        })
        .trailing(button(
            theme,
            ctx.widgets(),
            Button::new("shutdown", "Shut down")
                .size(ButtonSize::S)
                .tone(if status.ephemeral {
                    ButtonTone::Destructive
                } else {
                    ButtonTone::Tonal
                })
                .disabled(paused)
                .on_click(move || Msg::ShutdownVm(stop.clone())),
        ));
    runtime = runtime.row(action_row(theme, ctx, shutdown));

    page = page.child(preferences_group(theme, runtime));
    if app.desktop.is_some() {
        let background = ActionRow::new("desktop-background", "Background access")
            .subtitle("Allow virtual machines to run after the window closes")
            .trailing(button(
                theme,
                ctx.widgets(),
                Button::new(
                    "request-background",
                    match app.background {
                        None => "Request access",
                        Some(false) => "Requesting…",
                        Some(true) => "Allowed",
                    },
                )
                .size(ButtonSize::S)
                .disabled(app.background.is_some())
                .on_click(|| Msg::RequestBackground),
            ));
        let suspend = ActionRow::new("desktop-suspend", "Prevent host suspend")
            .subtitle("While Crucible is open and any VM is active")
            .trailing(button(
                theme,
                ctx.widgets(),
                Button::new(
                    "toggle-suspend",
                    if app.suspend_requested {
                        "Release"
                    } else {
                        "Keep awake"
                    },
                )
                .size(ButtonSize::S)
                .disabled(app.suspend_pending)
                .on_click(|| Msg::ToggleSuspend),
            ));
        page = page.child(preferences_group(
            theme,
            PreferencesGroup::new()
                .title("Host desktop")
                .row(triton_kit::switch_row(
                    theme,
                    ctx,
                    triton_kit::SwitchRow::new(
                        NodeKey::named("notify-launch"),
                        "VM launch notifications",
                        app.launch_notifications,
                        || Msg::ToggleNotifications,
                    )
                    .subtitle("For all machines until you quit Crucible"),
                ))
                .row(action_row(theme, ctx, background))
                .row(action_row(theme, ctx, suspend)),
        ));
    }
    if !vm.cua_ready {
        return page;
    }
    if let Some(policy) = vm.input_policy {
        use InputArbitrationPolicy::{CoPilot, HumanOnly, HumanPriority};
        let policies = [CoPilot, HumanPriority, HumanOnly];
        let target = name.clone();
        let release = name.clone();
        let select = ComboRow::new(
            "input-policy",
            "Keyboard and pointer",
            vec!["Shared".into(), "Prefer human".into(), "Human only".into()],
            policies
                .iter()
                .position(|p| *p == policy)
                .unwrap_or_default(),
            move |i| Msg::SetInputPolicy {
                vm: target.clone(),
                policy: policies[i],
            },
        )
        .icon(Icon::Keyboard);
        let clear = ActionRow::new("agent-release", "Release agent input")
            .icon(Icon::Keyboard)
            .subtitle("Let go of keys and buttons held by the agent")
            .trailing(button(
                theme,
                ctx.widgets(),
                Button::new("release", "Release")
                    .size(ButtonSize::S)
                    .tone(ButtonTone::Tonal)
                    .on_click(move || Msg::ReleaseAgentInput(release.clone())),
            ));
        page = page.child(preferences_group(
            theme,
            PreferencesGroup::new()
                .title("Agent access")
                .row(combo_row(theme, ctx, select))
                .row(action_row(theme, ctx, clear)),
        ));
    }
    if !vm.checkpoint_blockers.is_empty() {
        let reason = match vm.checkpoint_blockers.as_slice() {
            [device] => format!("{device} cannot save its state."),
            devices => format!(
                "{} attached devices cannot save their state.",
                devices.len()
            ),
        };
        return page.child(preferences_group(
            theme,
            PreferencesGroup::new().row(action_row(
                theme,
                ctx,
                ActionRow::new("no-checkpoints", "Checkpoints unavailable")
                    .icon(Icon::Sync)
                    .subtitle(reason),
            )),
        ));
    }
    let target = name.clone();
    let mut group = PreferencesGroup::new()
        .title("Checkpoints")
        .header_suffix(button(
            theme,
            ctx.widgets(),
            Button::new("save-checkpoint", "Save checkpoint")
                .lead_icon(Icon::Add)
                .tone(ButtonTone::Tonal)
                .size(ButtonSize::S)
                .on_click(move || Msg::SaveCheckpoint(target.clone())),
        ));
    if vm.checkpoints.is_empty() {
        group = group.description("Save the current machine state to rewind this session later.");
    }
    for cp in vm.checkpoints.iter().rev() {
        let key = NodeKey::named("checkpoint").child(&cp.name);
        let (rewind, delete) = (name.clone(), name.clone());
        let (restore, remove) = (cp.name.clone(), cp.name.clone());
        let actions = row()
            .gap(SPACE[1])
            .items_center()
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(key.child("rewind"), "Rewind")
                    .tone(ButtonTone::Tonal)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::RewindCheckpoint {
                        vm: rewind.clone(),
                        name: restore.clone(),
                    }),
            ))
            .child(button(
                theme,
                ctx.widgets(),
                Button::new(key.child("delete"), "Delete")
                    .tone(ButtonTone::Destructive)
                    .size(ButtonSize::S)
                    .on_click(move || Msg::DeleteCheckpoint {
                        vm: delete.clone(),
                        name: remove.clone(),
                    }),
            ));
        group = group.row(action_row(
            theme,
            ctx,
            ActionRow::new(key, &cp.name)
                .icon(Icon::Sync)
                .subtitle(format!(
                    "{} memory pages  ·  {} disk snapshots",
                    cp.saved_pages, cp.disk_snapshots
                ))
                .trailing(actions),
        ));
    }
    page.child(preferences_group(theme, group))
}
