//! Embedded zero-copy VM viewport manager bridging `crucible-vmm`'s `display.sock`
//! (`crucible_core::DisplaySession`) with `triton_engine::ImageStore` and
//! raw Wayland input (`RawInputEvent`, `zwp_relative_pointer_v1`,
//! `zwp_pointer_constraints_v1`, `axis_value120`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crucible_core::{DisplayCommand, DisplayDmaBuf, DisplayEvent, DisplaySession, StorageLayout};
use triton_engine::{
    DmaBufData, DmaBufPlane, EventSender, ImageData, ImageId, ImageStore, RawInputEvent, Rect,
};

use super::watcher::{GuiEvent, VmSnapshot};

/// Linux evdev keycodes for the release-grab chord (`Right Ctrl + Alt`).
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_RIGHTALT: u32 = 100;

/// One outstanding wake per stream, even with a hidden or slow surface.
/// Dropping a superseded binding releases its descriptors on the producer.
#[derive(Default, Clone)]
struct FrameSlot(Arc<Mutex<Option<DisplayEvent>>>);

impl FrameSlot {
    fn publish(&self, event: DisplayEvent) -> bool {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(event, DisplayEvent::DamageDmaBuf { .. }) && slot.is_some() {
            return false;
        }
        slot.replace(event).is_none()
    }

    fn take(&self) -> Option<DisplayEvent> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// Pending hardware cursor texture mutation staged on the GUI thread.
#[derive(Debug)]
enum PendingCursor {
    None,
    Update(ImageData),
    Clear,
}

/// Positioned guest hardware cursor overlay in logical pixels local to the
/// viewport surface element.
#[derive(Debug, Clone, Copy)]
pub struct CursorOverlay {
    pub image_id: ImageId,
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// Live display state for one running embedded-display VM.
pub struct VmViewport {
    session: DisplaySession,
    /// VMM process ID this display session is attached to (used to detect
    /// CLI restarts and re-attach seamlessly without restarting the GUI).
    pid: Option<u32>,
    pub connected: bool,
    pub is_dmabuf: bool,
    pub resolution: Option<(u32, u32)>,
    pub image_id: Option<ImageId>,
    pending: FrameSlot,
    cursor_image_id: Option<ImageId>,
    cursor_size: (u32, u32),
    cursor_hot: (i32, i32),
    cursor_pos: (i32, i32),
    cursor_visible: bool,
    pending_cursor: PendingCursor,
    last_sent_resize: Option<(u32, u32)>,
}

impl std::fmt::Debug for VmViewport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmViewport")
            .field("connected", &self.connected)
            .field("is_dmabuf", &self.is_dmabuf)
            .field("resolution", &self.resolution)
            .field("image_id", &self.image_id)
            .finish_non_exhaustive()
    }
}

/// Outcome of reconciling display sessions or processing a display event.
#[derive(Debug, Clone, Copy, Default)]
pub struct ViewportSyncOutcome {
    /// Whether the UI should redraw.
    pub dirty: bool,
    /// Whether an active Wayland input grab must be revoked via `AppCommand::SetInputGrab(None)`.
    pub release_grab: bool,
}

/// How the guest framebuffer scales inside the viewport canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplayScaleMode {
    /// Preserve guest aspect ratio, letterboxing if needed (`ImageFit::Contain`).
    #[default]
    Fit,
    /// Stretch guest framebuffer to fill the entire viewport (`ImageFit::Fill`).
    Fill,
}

/// Manages embedded zero-copy viewports and live thumbnails for all
/// running embedded-display VMs in the unified Crucible window.
#[derive(Debug)]
pub struct ViewportManager {
    sessions: HashMap<String, VmViewport>,
    /// Pre-seeded or test-only static thumbnails/frames (no live VMM session).
    static_frames: HashMap<String, (ImageId, (u32, u32), bool)>,
    pending_removals: Vec<ImageId>,

    /// Automatically resize the guest display (`SetUIInfo`) when the viewport
    /// changes size (GNOME Boxes / UTM behavior). Defaults to `true`.
    pub auto_resize: bool,
    /// Active display scaling mode (`Fit` preserves aspect ratio; `Fill` stretches).
    pub scale_mode: DisplayScaleMode,

    /// VM currently capturing keyboard + pointer input.
    pub grabbed_vm: Option<String>,
    /// Whether the user requested pointer lock (awaiting compositor `Locked`).
    pub pointer_lock_requested: bool,
    /// Whether `zwp_pointer_constraints_v1` lock is confirmed active by the compositor.
    pub pointer_locked: bool,
    /// Last known guest-facing viewport rect (for absolute pointer mapping & scroll hit test).
    pub last_viewport_rect: Option<Rect>,
    /// Desired physical-pixel resolution per VM from the latest layout pass,
    /// applied automatically when `auto_resize` is enabled.
    desired_resizes: HashMap<String, (u32, u32)>,

    // Held keys & mouse buttons for clean synthetic release on grab loss/teardown.
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    // Fractional unaccelerated relative pointer accumulators.
    rel_acc_x: f64,
    rel_acc_y: f64,
}

impl Default for ViewportManager {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            static_frames: HashMap::new(),
            pending_removals: Vec::new(),
            auto_resize: true,
            scale_mode: DisplayScaleMode::Fit,
            grabbed_vm: None,
            pointer_lock_requested: false,
            pointer_locked: false,
            last_viewport_rect: None,
            desired_resizes: HashMap::new(),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            rel_acc_x: 0.0,
            rel_acc_y: 0.0,
        }
    }
}

impl ViewportManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the live [`ImageId`] for `vm` (used by both the embedded main
    /// viewport and the sidebar live thumbnail — zero extra VRAM or copies).
    pub fn image_id(&self, vm: &str) -> Option<ImageId> {
        self.sessions
            .get(vm)
            .and_then(|v| v.image_id)
            .or_else(|| self.static_frames.get(vm).map(|(id, _, _)| *id))
    }

    /// Return `(width, height)` of the live framebuffer for `vm`, if known.
    pub fn resolution(&self, vm: &str) -> Option<(u32, u32)> {
        self.sessions
            .get(vm)
            .and_then(|v| v.resolution)
            .or_else(|| self.static_frames.get(vm).map(|(_, res, _)| *res))
    }

    /// Return the positioned guest hardware cursor overlay (in local logical
    /// pixels inside the viewport canvas) if the guest has an active, visible
    /// hardware cursor plane (e.g. GNOME/Mutter on `virtio-gpu`).
    pub fn cursor_overlay(&self, vm: &str) -> Option<CursorOverlay> {
        let vp = self.sessions.get(vm)?;
        if !vp.cursor_visible {
            return None;
        }
        let image_id = vp.cursor_image_id?;
        let (cw, ch) = vp.cursor_size;
        if cw == 0 || ch == 0 {
            return None;
        }
        let (gw, gh) = vp.resolution?;
        if gw == 0 || gh == 0 {
            return None;
        }
        let rect = self.last_viewport_rect?;
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return None;
        }
        let dst = match self.scale_mode {
            DisplayScaleMode::Fit => triton_engine::image::compute_contain_dst(
                gw as f32,
                gh as f32,
                [0.0, 0.0, rect.w, rect.h],
            ),
            DisplayScaleMode::Fill => [0.0, 0.0, rect.w, rect.h],
        };
        let sx = dst[2] / (gw as f32);
        let sy = dst[3] / (gh as f32);
        Some(CursorOverlay {
            image_id,
            left: dst[0] + ((vp.cursor_pos.0 - vp.cursor_hot.0) as f32) * sx,
            top: dst[1] + ((vp.cursor_pos.1 - vp.cursor_hot.1) as f32) * sy,
            width: (cw as f32) * sx,
            height: (ch as f32) * sy,
        })
    }

    /// Inject a synthetic frame for headless screenshot/UI tests.
    #[cfg(test)]
    pub fn set_test_frame(
        &mut self,
        vm: impl Into<String>,
        id: ImageId,
        res: (u32, u32),
        is_dmabuf: bool,
    ) {
        self.static_frames.insert(vm.into(), (id, res, is_dmabuf));
    }

    /// Reconcile active native display sessions against the latest VM inventory.
    ///
    /// Attaches only to running non-headless VMs launched with `embedded_display`
    /// over `display.sock`, and tears down sessions for VMs that stopped.
    /// Returns whether an active Wayland grab must be released.
    pub fn sync_running_vms(
        &mut self,
        vms: &[VmSnapshot],
        layout: &StorageLayout,
        events: Option<&EventSender<GuiEvent>>,
    ) -> ViewportSyncOutcome {
        let mut outcome = ViewportSyncOutcome::default();
        let mut active_pids: HashMap<&str, Option<u32>> = HashMap::new();
        for vm in vms {
            let has_native_display = layout
                .runtime_paths(&vm.config.name)
                .is_ok_and(|rt| rt.display_socket().exists());
            let running_embedded = (vm.status.state == "running" || vm.status.state == "paused")
                && !vm.status.headless
                && (vm.status.embedded_display || has_native_display);
            if running_embedded {
                active_pids.insert(vm.config.name.as_str(), vm.status.pid);
            }
        }

        // Tear down sessions for VMs that stopped OR restarted with a new VMM PID.
        let to_remove: Vec<String> = self
            .sessions
            .iter()
            .filter(|(name, vp)| match active_pids.get(name.as_str()) {
                None => true,
                Some(&new_pid) => new_pid.is_some() && vp.pid.is_some() && new_pid != vp.pid,
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in to_remove {
            if self.grabbed_vm.as_deref() == Some(name.as_str()) {
                self.release_grab();
                outcome.release_grab = true;
            }
            if let Some(vp) = self.sessions.remove(&name) {
                vp.session.disconnect();
                if let Some(id) = vp.image_id {
                    self.pending_removals.push(id);
                }
                if let Some(cid) = vp.cursor_image_id {
                    self.pending_removals.push(cid);
                }
            }
            outcome.dirty = true;
        }

        let Some(tx) = events else {
            return outcome;
        };

        // Attach to newly running (or newly restarted) embedded-display VMs.
        for (name, pid) in active_pids {
            if let Some(existing) = self.sessions.get_mut(name) {
                if existing.pid.is_none() {
                    existing.pid = pid;
                }
                continue;
            }
            let Ok(rt) = layout.runtime_paths(name) else {
                continue;
            };
            let display_sock = rt.display_socket();
            if !display_sock.exists() {
                continue;
            }
            let vm_name = name.to_owned();
            let tx_clone = tx.clone();
            let pending = FrameSlot::default();
            let producer = pending.clone();
            let callback = move |event| {
                if matches!(
                    event,
                    DisplayEvent::ScanoutDmaBuf(_)
                        | DisplayEvent::DamageDmaBuf { .. }
                        | DisplayEvent::RgbaReady
                ) {
                    if producer.publish(event) {
                        let _ = tx_clone.send(GuiEvent::FrameReady);
                    }
                    return;
                }
                let _ = tx_clone.send(GuiEvent::Display {
                    vm: vm_name.clone(),
                    event,
                });
            };
            let session_res = DisplaySession::connect(display_sock, callback);
            match session_res {
                Ok(session) => {
                    tracing::debug!(vm = name, ?pid, "attached native display session");
                    self.sessions.insert(
                        name.to_owned(),
                        VmViewport {
                            session,
                            pid,
                            connected: false,
                            is_dmabuf: false,
                            resolution: None,
                            image_id: None,
                            pending,
                            cursor_image_id: None,
                            cursor_size: (0, 0),
                            cursor_hot: (0, 0),
                            cursor_pos: (0, 0),
                            cursor_visible: false,
                            pending_cursor: PendingCursor::None,
                            last_sent_resize: None,
                        },
                    );
                    outcome.dirty = true;
                }
                Err(err) => {
                    tracing::debug!(vm = name, %err, "could not attach native display session");
                }
            }
        }

        outcome
    }

    /// Process a [`DisplayEvent`] arriving from a background native display thread.
    pub fn on_display_event(&mut self, vm: &str, event: DisplayEvent) -> ViewportSyncOutcome {
        let Some(vp) = self.sessions.get_mut(vm) else {
            return ViewportSyncOutcome::default();
        };
        match event {
            DisplayEvent::Connected => {
                vp.connected = true;
                if self.auto_resize
                    && let Some(&(w, h)) = self.desired_resizes.get(vm)
                    && vp.last_sent_resize != Some((w, h))
                {
                    vp.last_sent_resize = Some((w, h));
                    vp.session.send(DisplayCommand::Resize {
                        width: w,
                        height: h,
                    });
                }
                ViewportSyncOutcome {
                    dirty: true,
                    release_grab: false,
                }
            }
            DisplayEvent::ScanoutDmaBuf(_)
            | DisplayEvent::DamageDmaBuf { .. }
            | DisplayEvent::RgbaReady => ViewportSyncOutcome {
                dirty: vp.pending.publish(event),
                release_grab: false,
            },
            DisplayEvent::CursorDefine {
                width,
                height,
                hot_x,
                hot_y,
                rgba,
            } => {
                if width == 0 || height == 0 || rgba.is_empty() {
                    vp.cursor_size = (0, 0);
                    vp.cursor_hot = (0, 0);
                    vp.pending_cursor = PendingCursor::Clear;
                } else if let Some(img) = ImageData::from_rgba(width, height, rgba) {
                    vp.cursor_size = (width, height);
                    vp.cursor_hot = (hot_x, hot_y);
                    vp.pending_cursor = PendingCursor::Update(img);
                }
                ViewportSyncOutcome {
                    dirty: true,
                    release_grab: false,
                }
            }
            DisplayEvent::MouseSet { x, y, visible } => {
                vp.cursor_pos = (x, y);
                vp.cursor_visible = visible;
                ViewportSyncOutcome {
                    dirty: true,
                    release_grab: false,
                }
            }
            DisplayEvent::Disabled => {
                // Keep the last valid GPU texture and resolution visible across
                // transient guest modesets / output switches so resolution
                // changes never flash a blank screen or loading placeholder.
                tracing::debug!(
                    vm,
                    "guest display disabled/modesetting; retaining last frame"
                );
                ViewportSyncOutcome::default()
            }
            DisplayEvent::Disconnected { .. } => {
                let mut release_grab = false;
                if self.grabbed_vm.as_deref() == Some(vm) {
                    self.release_grab();
                    release_grab = true;
                }
                if let Some(removed) = self.sessions.remove(vm) {
                    if let Some(id) = removed.image_id {
                        self.pending_removals.push(id);
                    }
                    if let Some(cid) = removed.cursor_image_id {
                        self.pending_removals.push(cid);
                    }
                }
                ViewportSyncOutcome {
                    dirty: true,
                    release_grab,
                }
            }
        }
    }

    pub fn remove_images(&mut self, images: &mut ImageStore) {
        for id in self.pending_removals.drain(..) {
            images.remove(id);
        }
    }

    pub fn sync_images(&mut self, images: &mut ImageStore) {
        for vp in self.sessions.values_mut() {
            match vp.pending.take() {
                Some(DisplayEvent::ScanoutDmaBuf(buf)) => {
                    if let Some(dmabuf) = convert_dmabuf(buf) {
                        vp.connected = true;
                        vp.is_dmabuf = true;
                        vp.resolution = Some(dmabuf.visible_dimensions());
                        match vp.image_id {
                            Some(id) => {
                                images.update_dmabuf(id, dmabuf);
                            }
                            None => {
                                vp.image_id = Some(images.insert_dmabuf(dmabuf));
                            }
                        }
                    }
                }
                Some(DisplayEvent::DamageDmaBuf { .. }) => {
                    if let Some(id) = vp.image_id {
                        images.mark_updated(id);
                    }
                }
                Some(DisplayEvent::RgbaReady) => {
                    if let Some(frame) = vp.session.take_latest_rgba()
                        && let Some(data) =
                            ImageData::from_rgba(frame.width, frame.height, frame.rgba)
                    {
                        vp.connected = true;
                        vp.is_dmabuf = false;
                        vp.resolution = Some((frame.width, frame.height));
                        match vp.image_id {
                            Some(id) => {
                                images.update(id, data);
                            }
                            None => {
                                vp.image_id = Some(images.insert(data));
                            }
                        }
                    }
                }
                _ => {}
            }
            match std::mem::replace(&mut vp.pending_cursor, PendingCursor::None) {
                PendingCursor::None => {}
                PendingCursor::Update(data) => match vp.cursor_image_id {
                    Some(id) => {
                        images.update(id, data);
                    }
                    None => {
                        vp.cursor_image_id = Some(images.insert(data));
                    }
                },
                PendingCursor::Clear => {
                    if let Some(id) = vp.cursor_image_id.take() {
                        images.remove(id);
                    }
                }
            }
        }
    }

    /// Update the resolved viewport rectangle and HiDPI scale from `on_layout`
    /// and automatically request a matching physical-pixel guest resolution
    /// when `auto_resize` is enabled.
    pub fn update_viewport_layout(&mut self, vm: &str, rect: Rect, scale: f32) {
        self.last_viewport_rect = Some(rect);
        let eff_scale = if scale.is_finite() && scale > 0.25 {
            scale
        } else {
            1.0
        };
        // Match `triton-engine`'s exact physical pixel edge rounding so the
        // guest framebuffer maps 1:1 onto the physical buffer without 1 px
        // fractional-scale resampling blur.
        let x0 = (rect.x * eff_scale).round();
        let y0 = (rect.y * eff_scale).round();
        let x1 = ((rect.x + rect.w) * eff_scale).round();
        let y1 = ((rect.y + rect.h) * eff_scale).round();
        let phys_w = ((x1 - x0).max(0.0) as u32).min(7680);
        let phys_h = ((y1 - y0).max(0.0) as u32).min(4320);
        if phys_w < 320 || phys_h < 200 {
            return;
        }
        self.desired_resizes.insert(vm.to_owned(), (phys_w, phys_h));
        if self.auto_resize {
            self.request_resize(vm, phys_w, phys_h);
        }
    }

    /// Toggle automatic resize-to-window behavior; when turned on, immediately
    /// resizes `vm` to match the current viewport dimensions.
    pub fn set_auto_resize(&mut self, vm: Option<&str>, enabled: bool) {
        self.auto_resize = enabled;
        if enabled && let Some(name) = vm {
            self.force_resize_to_window(name);
        }
    }

    /// Force an immediate `SetUIInfo` resize for `vm` matching the last measured
    /// viewport size (even if the same dimensions were sent previously).
    pub fn force_resize_to_window(&mut self, vm: &str) {
        let Some(&(w, h)) = self.desired_resizes.get(vm) else {
            return;
        };
        if let Some(vp) = self.sessions.get_mut(vm) {
            vp.last_sent_resize = None;
        }
        self.request_resize(vm, w, h);
    }

    /// Switch `vm` to a fixed guest resolution and disable `auto_resize`.
    pub fn set_fixed_resolution(&mut self, vm: &str, width: u32, height: u32) {
        self.auto_resize = false;
        if let Some(vp) = self.sessions.get_mut(vm) {
            vp.last_sent_resize = None;
        }
        self.request_resize(vm, width, height);
    }

    /// Send a synthetic key chord (e.g. `Ctrl+Alt+Del`, `Ctrl+Alt+F2`, `Super`)
    /// directly to `vm` via the native `display.sock` keyboard interface.
    pub fn send_key_chord(&self, vm: &str, evdev_codes: &[u32]) {
        let Some(vp) = self.sessions.get(vm) else {
            return;
        };
        for &code in evdev_codes {
            vp.session.send(DisplayCommand::KeyPress(code));
        }
        for &code in evdev_codes.iter().rev() {
            vp.session.send(DisplayCommand::KeyRelease(code));
        }
    }

    /// Request the guest display to resize to `(width, height)` if changed.
    pub fn request_resize(&mut self, vm: &str, width: u32, height: u32) {
        if width < 320 || height < 200 {
            return;
        }
        let Some(vp) = self.sessions.get_mut(vm) else {
            return;
        };
        if !vp.connected || vp.last_sent_resize == Some((width, height)) {
            return;
        }
        vp.last_sent_resize = Some((width, height));
        vp.session.send(DisplayCommand::Resize { width, height });
    }

    /// Start grabbing input for `vm`.
    ///
    /// Note: `pointer_locked` stays `false` until the compositor confirms the
    /// lock via `RawInputEvent::PointerLockChanged { locked: true }`, so
    /// absolute pointer input remains usable if pointer constraints are absent.
    pub fn start_grab(&mut self, vm: String, lock_pointer: bool) {
        if self.grabbed_vm.as_deref() != Some(vm.as_str()) {
            self.release_grab();
        }
        self.grabbed_vm = Some(vm);
        self.pointer_lock_requested = lock_pointer;
        if !lock_pointer {
            self.pointer_locked = false;
        }
        self.rel_acc_x = 0.0;
        self.rel_acc_y = 0.0;
    }

    /// Release any active input grab and synthesize key-up and button-up events
    /// for all held inputs so nothing sticks inside the guest.
    pub fn release_grab(&mut self) {
        if let Some(vm) = self.grabbed_vm.take()
            && let Some(vp) = self.sessions.get(&vm)
        {
            for &code in &self.held_keys {
                vp.session.send(DisplayCommand::KeyRelease(code));
            }
            for &btn in &self.held_buttons {
                vp.session.send(DisplayCommand::MouseRelease(btn));
            }
        }
        self.held_keys.clear();
        self.held_buttons.clear();
        self.pointer_lock_requested = false;
        self.pointer_locked = false;
        self.rel_acc_x = 0.0;
        self.rel_acc_y = 0.0;
    }

    /// Send an absolute pointer position mapped from viewport-local `(x, y)`
    /// inside `rect` to guest framebuffer coordinates.
    pub fn send_abs_pointer(&self, vm: &str, pos: (f32, f32), rect: Rect) {
        if self.pointer_locked {
            return;
        }
        let Some(vp) = self.sessions.get(vm) else {
            return;
        };
        let Some((gw, gh)) = vp.resolution else {
            return;
        };
        if let Some((gx, gy)) = map_viewport_to_guest(pos, rect, (gw, gh), self.scale_mode) {
            vp.session.send(DisplayCommand::MouseAbs { x: gx, y: gy });
        }
    }

    /// Send a mouse button press/release to `vm` and track held buttons for
    /// clean teardown.
    pub fn send_mouse_button(&mut self, vm: &str, button: u32, pressed: bool) {
        if pressed {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        let Some(vp) = self.sessions.get(vm) else {
            return;
        };
        let cmd = if pressed {
            DisplayCommand::MousePress(button)
        } else {
            DisplayCommand::MouseRelease(button)
        };
        vp.session.send(cmd);
    }

    /// Process a [`RawInputEvent`] from `triton-engine`.
    ///
    /// Returns `true` if the engine grab should be revoked (`AppCommand::SetInputGrab(None)`).
    pub fn handle_raw_input(&mut self, event: RawInputEvent, active_vm: Option<&str>) -> bool {
        match event {
            RawInputEvent::InputGrabLost => {
                self.release_grab();
                true
            }
            RawInputEvent::KeyPress { raw_code, .. } => {
                let Some(vm) = self.grabbed_vm.clone() else {
                    return false;
                };
                self.held_keys.insert(raw_code);
                // Exact advertised escape chord: Right Ctrl + Alt (Left or Right).
                let release_chord = self.held_keys.contains(&KEY_RIGHTCTRL)
                    && (self.held_keys.contains(&KEY_LEFTALT)
                        || self.held_keys.contains(&KEY_RIGHTALT));
                if release_chord {
                    self.release_grab();
                    return true;
                }
                if let Some(vp) = self.sessions.get(&vm) {
                    vp.session.send(DisplayCommand::KeyPress(raw_code));
                }
                false
            }
            RawInputEvent::KeyRelease { raw_code } => {
                let Some(vm) = self.grabbed_vm.as_deref() else {
                    return false;
                };
                self.held_keys.remove(&raw_code);
                if let Some(vp) = self.sessions.get(vm) {
                    vp.session.send(DisplayCommand::KeyRelease(raw_code));
                }
                false
            }
            RawInputEvent::PointerMotion { x, y } => {
                if !self.pointer_locked
                    && let Some(vm) = self.grabbed_vm.as_deref()
                    && let Some(rect) = self.last_viewport_rect
                {
                    self.send_abs_pointer(vm, (x, y), rect);
                }
                false
            }
            RawInputEvent::PointerButton {
                x,
                y,
                button,
                pressed,
            } => {
                let Some(vm) = self.grabbed_vm.clone() else {
                    return false;
                };
                if self.pointer_locked {
                    self.send_mouse_button(&vm, button, pressed);
                } else if let Some(rect) = self.last_viewport_rect
                    && rect.contains(x, y)
                {
                    // Route non-left buttons (right, middle, side, extra) with
                    // proper press/release semantics when hovering the viewport.
                    if button != triton_engine::PointerButton::BTN_LEFT {
                        self.send_abs_pointer(&vm, (x, y), rect);
                        self.send_mouse_button(&vm, button, pressed);
                    }
                }
                false
            }
            RawInputEvent::RelativeMotion {
                dx_unaccel,
                dy_unaccel,
                ..
            } => {
                if !self.pointer_locked {
                    return false;
                }
                let Some(vm) = self.grabbed_vm.as_deref() else {
                    return false;
                };
                self.rel_acc_x += dx_unaccel;
                self.rel_acc_y += dy_unaccel;
                let dx = self.rel_acc_x.trunc() as i32;
                let dy = self.rel_acc_y.trunc() as i32;
                if dx != 0 || dy != 0 {
                    self.rel_acc_x -= f64::from(dx);
                    self.rel_acc_y -= f64::from(dy);
                    if let Some(vp) = self.sessions.get(vm) {
                        vp.session.send(DisplayCommand::MouseRel { dx, dy });
                    }
                }
                false
            }
            RawInputEvent::AxisValue120 {
                x,
                y,
                horizontal_120,
                vertical_120,
            } => {
                let target = self.grabbed_vm.as_deref().or(active_vm);
                let in_viewport = self.pointer_locked
                    || self
                        .last_viewport_rect
                        .is_none_or(|rect| rect.contains(x, y));
                if in_viewport
                    && self.grabbed_vm.is_some()
                    && let Some(vm) = target
                    && let Some(vp) = self.sessions.get(vm)
                {
                    vp.session.send(DisplayCommand::Scroll120 {
                        horizontal_120,
                        vertical_120,
                    });
                }
                false
            }
            RawInputEvent::PointerLockChanged { locked } => {
                self.pointer_locked = locked;
                if !locked {
                    self.pointer_lock_requested = false;
                }
                false
            }
        }
    }
}

fn convert_dmabuf(buf: DisplayDmaBuf) -> Option<DmaBufData> {
    let planes = buf
        .planes
        .into_iter()
        .map(|p| DmaBufPlane {
            fd: p.fd,
            offset: p.offset,
            stride: p.stride,
        })
        .collect();
    // A VirtIO primary scanout is an opaque desktop. Some renderers export
    // alpha-capable storage even though only RGB is defined for presentation.
    // The separate guest cursor retains its alpha channel.
    let fourcc = match &buf.fourcc.to_le_bytes() {
        b"AB24" => u32::from_le_bytes(*b"XB24"),
        b"AR24" => u32::from_le_bytes(*b"XR24"),
        _ => buf.fourcc,
    };
    let mut data = DmaBufData::new(
        buf.width,
        buf.height,
        fourcc,
        buf.modifier,
        buf.y0_top,
        planes,
    )?;
    if let Some([x, y, w, h]) = buf.crop {
        data = data.with_crop(x, y, w, h);
    }
    Some(data)
}

/// Map a window-space pointer position `pos` inside a viewport `rect` to exact
/// guest framebuffer pixel coordinates `(x, y)` respecting [`DisplayScaleMode`].
pub fn map_viewport_to_guest(
    pos: (f32, f32),
    rect: Rect,
    guest_size: (u32, u32),
    scale_mode: DisplayScaleMode,
) -> Option<(u32, u32)> {
    let (gw, gh) = guest_size;
    if gw == 0 || gh == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }
    let [cx, cy, cw, ch] = match scale_mode {
        DisplayScaleMode::Fit => triton_engine::image::compute_contain_dst(
            gw as f32,
            gh as f32,
            [rect.x, rect.y, rect.w, rect.h],
        ),
        DisplayScaleMode::Fill => [rect.x, rect.y, rect.w, rect.h],
    };
    if cw <= 0.0 || ch <= 0.0 {
        return None;
    }
    let nx = ((pos.0 - cx) / cw).clamp(0.0, 1.0);
    let ny = ((pos.1 - cy) / ch).clamp(0.0, 1.0);
    let gx = ((nx * (gw.saturating_sub(1)) as f32).round() as u32).min(gw - 1);
    let gy = ((ny * (gh.saturating_sub(1)) as f32).round() as u32).min(gh - 1);
    Some((gx, gy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_viewport_to_guest_respects_contain_letterbox() {
        let rect = Rect::new(100.0, 50.0, 1000.0, 1000.0);
        let top_left =
            map_viewport_to_guest((100.0, 268.75), rect, (1920, 1080), DisplayScaleMode::Fit)
                .unwrap();
        assert_eq!(top_left, (0, 0));

        let center =
            map_viewport_to_guest((600.0, 550.0), rect, (1920, 1080), DisplayScaleMode::Fit)
                .unwrap();
        assert!((center.0 as i32 - 960).abs() <= 1);
        assert!((center.1 as i32 - 540).abs() <= 1);

        let bottom_right =
            map_viewport_to_guest((1100.0, 831.25), rect, (1920, 1080), DisplayScaleMode::Fit)
                .unwrap();
        assert_eq!(bottom_right, (1919, 1079));

        // Fill mode maps directly across the full rect with no letterboxing.
        let fill_top =
            map_viewport_to_guest((100.0, 50.0), rect, (1920, 1080), DisplayScaleMode::Fill)
                .unwrap();
        assert_eq!(fill_top, (0, 0));
    }
}

#[test]
fn frame_wake_is_bounded_and_damage_preserves_the_binding() {
    let frames = FrameSlot::default();
    assert!(frames.publish(DisplayEvent::RgbaReady));
    for width in 1..100 {
        assert!(!frames.publish(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
            width,
            height: 1,
            crop: None,
            fourcc: 1,
            modifier: 0,
            y0_top: true,
            planes: vec![]
        })));
    }
    assert!(!frames.publish(DisplayEvent::DamageDmaBuf {
        x: 0,
        y: 0,
        width: 1,
        height: 1
    }));
    assert!(matches!(frames.take(),Some(DisplayEvent::ScanoutDmaBuf(buf)) if buf.width==99));
    assert!(frames.publish(DisplayEvent::RgbaReady));
}

/// Run against a disposable accelerated guest with CRUCIBLE_TEST_DISPLAY
/// pointing to display.sock. Exercises the real fd transfer, fences and EGL
/// texture path, including a guest modeset. No compositor or guest agent needed.
#[test]
#[ignore = "requires a running disposable accelerated VM and hardware EGL"]
fn accelerated_display_roundtrip() {
    use std::time::{Duration, Instant};
    use triton_engine::{HeadlessRenderer, HeadlessSession, ImageStyle, image};
    let path = std::path::PathBuf::from(std::env::var_os("CRUCIBLE_TEST_DISPLAY").unwrap());
    let mut renderer = HeadlessRenderer::new().unwrap();
    let mut scene = HeadlessSession::<()>::new((960., 540.), 1.);
    let slot = FrameSlot::default();
    let producer = slot.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let display = DisplaySession::connect(path, move |event| {
        if matches!(
            event,
            DisplayEvent::ScanoutDmaBuf(_) | DisplayEvent::DamageDmaBuf { .. }
        ) && producer.publish(event)
        {
            let _ = tx.send(());
        }
    })
    .unwrap();
    let mut current = None;
    for (width, height) in [(2880, 1733), (1920, 1080)] {
        display.send(DisplayCommand::Resize { width, height });
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut frames = 0;
        let mut size = None;
        let mut colorful = false;
        while Instant::now() < deadline {
            if rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
            {
                break;
            }
            match slot.take() {
                Some(DisplayEvent::ScanoutDmaBuf(buf)) => {
                    let data = convert_dmabuf(buf).unwrap();
                    size = Some(data.visible_dimensions());
                    if let Some(id) = current {
                        scene.images_mut().update_dmabuf(id, data);
                    } else {
                        current = Some(scene.images_mut().insert_dmabuf(data));
                    }
                }
                Some(DisplayEvent::DamageDmaBuf { .. }) => {
                    if let Some(id) = current {
                        scene.images_mut().mark_updated(id);
                    }
                }
                _ => continue,
            }
            let Some(id) = current else { continue };
            scene.render(|_| image(id, ImageStyle::default()).w_full().h_full());
            let (_, _, rgba) = renderer.render_rgba(&mut scene).unwrap();
            frames += 1;
            if size == Some((width, height))
                && rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[0].abs_diff(px[2]) > 20)
                    .count()
                    > 10000
            {
                colorful = true;
                if frames >= 4 {
                    break;
                }
            }
        }
        eprintln!("received {frames} frames, size {size:?}, colorful {colorful}");
        assert!(colorful);
        if let Some(dir) = std::env::var_os("CRUCIBLE_TEST_CAPTURE") {
            renderer
                .snap_png(
                    &mut scene,
                    std::path::PathBuf::from(dir).join(format!("triton-{width}.png")),
                )
                .unwrap();
        }
    }
}
