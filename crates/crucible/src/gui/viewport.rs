//! Embedded zero-copy VM viewport manager bridging QEMU's D-Bus display
//! (`crucible_core::DbusDisplaySession`) with `triton_engine::ImageStore` and
//! raw Wayland input (`RawInputEvent`, `zwp_relative_pointer_v1`,
//! `zwp_pointer_constraints_v1`, `axis_value120`).

use std::collections::{HashMap, HashSet};

use crucible_core::{
    DbusDisplaySession, DisplayCommand, DisplayDmaBuf, DisplayEvent, StorageLayout,
};
use triton_engine::{
    DmaBufData, DmaBufPlane, EventSender, ImageData, ImageId, ImageStore, RawInputEvent, Rect,
};

use super::watcher::{GuiEvent, VmSnapshot};

/// Linux evdev keycodes for the release-grab chord (`Right Ctrl + Alt`).
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_RIGHTALT: u32 = 100;

/// Pending GPU texture mutation staged on the GUI thread and applied inside
/// `DesktopApp::sync_images`.
#[derive(Debug)]
enum PendingFrame {
    None,
    DmaBuf(DmaBufData),
    DamageDmaBuf,
    Rgba(ImageData),
    Disabled,
}

/// Live display state for one running non-headless VM.
pub struct VmViewport {
    session: DbusDisplaySession,
    pub connected: bool,
    pub is_dmabuf: bool,
    pub resolution: Option<(u32, u32)>,
    pub image_id: Option<ImageId>,
    pending: PendingFrame,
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

/// Manages embedded zero-copy viewports and live sidebar thumbnails for all
/// running VMs in the unified Crucible window.
#[derive(Debug, Default)]
pub struct ViewportManager {
    sessions: HashMap<String, VmViewport>,
    /// Pre-seeded or test-only static thumbnails/frames (no live QEMU session).
    static_frames: HashMap<String, (ImageId, (u32, u32), bool)>,
    pending_removals: Vec<ImageId>,

    /// VM currently capturing keyboard + pointer input.
    pub grabbed_vm: Option<String>,
    /// Whether `zwp_pointer_constraints_v1` lock is active for `grabbed_vm`.
    pub pointer_locked: bool,
    /// Last known guest-facing viewport rect (for absolute pointer mapping).
    pub last_viewport_rect: Option<Rect>,

    // Held modifier tracking for clean grab release (`Right Ctrl + Alt`).
    held_keys: HashSet<u32>,
    // Fractional unaccelerated relative pointer accumulators.
    rel_acc_x: f64,
    rel_acc_y: f64,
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

    /// Whether `vm`'s live viewport is currently backed by a zero-copy DMA-BUF.
    pub fn is_dmabuf(&self, vm: &str) -> bool {
        self.sessions
            .get(vm)
            .map(|v| v.is_dmabuf)
            .or_else(|| self.static_frames.get(vm).map(|(_, _, dma)| *dma))
            .unwrap_or(false)
    }

    /// Whether `vm` has an active D-Bus display connection.
    pub fn is_connected(&self, vm: &str) -> bool {
        self.sessions.get(vm).is_some_and(|v| v.connected) || self.static_frames.contains_key(vm)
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

    /// Reconcile active D-Bus display sessions against the latest VM inventory.
    ///
    /// Attaches to every running non-headless VM so both the main embedded
    /// viewport and sidebar thumbnails update live with zero copies, and tears
    /// down sessions for VMs that stopped.
    pub fn sync_running_vms(
        &mut self,
        vms: &[VmSnapshot],
        layout: &StorageLayout,
        events: Option<&EventSender<GuiEvent>>,
    ) {
        let mut active_names: HashSet<&str> = HashSet::new();
        for vm in vms {
            let running = (vm.status.state == "running" || vm.status.state == "paused")
                && !vm.status.headless;
            if running {
                active_names.insert(vm.config.name.as_str());
            }
        }

        // Tear down sessions for VMs that are no longer running.
        let to_remove: Vec<String> = self
            .sessions
            .keys()
            .filter(|name| !active_names.contains(name.as_str()))
            .cloned()
            .collect();
        for name in to_remove {
            if let Some(vp) = self.sessions.remove(&name) {
                vp.session.disconnect();
                if let Some(id) = vp.image_id {
                    self.pending_removals.push(id);
                }
            }
            if self.grabbed_vm.as_deref() == Some(name.as_str()) {
                self.release_grab();
            }
        }

        let Some(tx) = events else {
            return;
        };

        // Attach to newly running non-headless VMs.
        for name in active_names {
            if self.sessions.contains_key(name) {
                continue;
            }
            let Ok(rt) = layout.runtime_paths(name) else {
                continue;
            };
            let qmp_sock = rt.qmp_socket();
            if !qmp_sock.exists() {
                continue;
            }
            let vm_name = name.to_owned();
            let tx_clone = tx.clone();
            match DbusDisplaySession::connect(qmp_sock, move |event| {
                let _ = tx_clone.send(GuiEvent::Display {
                    vm: vm_name.clone(),
                    event,
                });
            }) {
                Ok(session) => {
                    self.sessions.insert(
                        name.to_owned(),
                        VmViewport {
                            session,
                            connected: false,
                            is_dmabuf: false,
                            resolution: None,
                            image_id: None,
                            pending: PendingFrame::None,
                            last_sent_resize: None,
                        },
                    );
                }
                Err(err) => {
                    tracing::debug!(vm = name, %err, "could not attach D-Bus display session");
                }
            }
        }
    }

    /// Process a [`DisplayEvent`] arriving from a background D-Bus display thread.
    /// Returns `true` if the UI should redraw.
    pub fn on_display_event(&mut self, vm: &str, event: DisplayEvent) -> bool {
        let Some(vp) = self.sessions.get_mut(vm) else {
            return false;
        };
        match event {
            DisplayEvent::Connected => {
                vp.connected = true;
                true
            }
            DisplayEvent::ScanoutDmaBuf(buf) => {
                let res = (buf.width, buf.height);
                if let Some(dmabuf) = convert_dmabuf(buf) {
                    vp.connected = true;
                    vp.is_dmabuf = true;
                    vp.resolution = Some(res);
                    vp.pending = PendingFrame::DmaBuf(dmabuf);
                    true
                } else {
                    false
                }
            }
            DisplayEvent::DamageDmaBuf { .. } => {
                // Only bump revision if a full scanout isn't already queued.
                if matches!(vp.pending, PendingFrame::None) {
                    vp.pending = PendingFrame::DamageDmaBuf;
                }
                true
            }
            DisplayEvent::ScanoutRgba {
                width,
                height,
                rgba,
            } => {
                if let Some(img) = ImageData::from_rgba(width, height, rgba) {
                    vp.connected = true;
                    vp.is_dmabuf = false;
                    vp.resolution = Some((width, height));
                    vp.pending = PendingFrame::Rgba(img);
                    true
                } else {
                    false
                }
            }
            DisplayEvent::Disabled => {
                vp.pending = PendingFrame::Disabled;
                true
            }
            DisplayEvent::Disconnected { .. } => {
                if let Some(removed) = self.sessions.remove(vm)
                    && let Some(id) = removed.image_id
                {
                    self.pending_removals.push(id);
                }
                if self.grabbed_vm.as_deref() == Some(vm) {
                    self.release_grab();
                }
                true
            }
        }
    }

    /// Flush staged zero-copy DMA-BUF imports, in-place damage revisions, and
    /// 2D RGBA uploads into `triton-engine`'s [`ImageStore`].
    pub fn sync_images(&mut self, images: &mut ImageStore) {
        for id in self.pending_removals.drain(..) {
            images.remove(id);
        }
        for vp in self.sessions.values_mut() {
            match std::mem::replace(&mut vp.pending, PendingFrame::None) {
                PendingFrame::None => {}
                PendingFrame::DmaBuf(dmabuf) => match vp.image_id {
                    Some(id) => {
                        images.update_dmabuf(id, dmabuf);
                    }
                    None => {
                        vp.image_id = Some(images.insert_dmabuf(dmabuf));
                    }
                },
                PendingFrame::DamageDmaBuf => {
                    if let Some(id) = vp.image_id {
                        images.mark_updated(id);
                    }
                }
                PendingFrame::Rgba(data) => match vp.image_id {
                    Some(id) => {
                        images.update(id, data);
                    }
                    None => {
                        vp.image_id = Some(images.insert(data));
                    }
                },
                PendingFrame::Disabled => {
                    if let Some(id) = vp.image_id.take() {
                        images.remove(id);
                    }
                    vp.resolution = None;
                }
            }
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
    pub fn start_grab(&mut self, vm: String, lock_pointer: bool) {
        self.grabbed_vm = Some(vm);
        self.pointer_locked = lock_pointer;
        self.held_keys.clear();
        self.rel_acc_x = 0.0;
        self.rel_acc_y = 0.0;
    }

    /// Release any active input grab and send synthetic key-up events for any
    /// keys still held so modifiers never stick inside the guest.
    pub fn release_grab(&mut self) {
        if let Some(vm) = self.grabbed_vm.take()
            && let Some(vp) = self.sessions.get(&vm)
        {
            for &code in &self.held_keys {
                vp.session.send(DisplayCommand::KeyRelease(code));
            }
        }
        self.held_keys.clear();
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
        if let Some((gx, gy)) = map_viewport_to_guest(pos, rect, (gw, gh)) {
            vp.session.send(DisplayCommand::MouseAbs { x: gx, y: gy });
        }
    }

    /// Send a mouse button press/release to `vm`.
    pub fn send_mouse_button(&self, vm: &str, button: u32, pressed: bool) {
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
    /// Returns `true` if the user pressed the release-grab chord (`Right Ctrl + Alt`),
    /// signalling the caller to issue `AppCommand::SetInputGrab(None)`.
    pub fn handle_raw_input(&mut self, event: RawInputEvent, active_vm: Option<&str>) -> bool {
        match event {
            RawInputEvent::KeyPress { raw_code, .. } => {
                let Some(vm) = self.grabbed_vm.clone() else {
                    return false;
                };
                self.held_keys.insert(raw_code);
                let release_chord = self.held_keys.contains(&KEY_RIGHTCTRL)
                    && (self.held_keys.contains(&KEY_LEFTALT)
                        || self.held_keys.contains(&KEY_RIGHTALT)
                        || self.held_keys.contains(&KEY_LEFTCTRL));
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
                horizontal_120,
                vertical_120,
                ..
            } => {
                let target = self.grabbed_vm.as_deref().or(active_vm);
                if let Some(vm) = target
                    && self.grabbed_vm.is_some()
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
    DmaBufData::new(
        buf.width,
        buf.height,
        buf.fourcc,
        buf.modifier,
        buf.y0_top,
        planes,
    )
}

/// Map a window-space pointer position `pos` inside an `ImageFit::Contain`
/// viewport `rect` to exact guest framebuffer pixel coordinates `(x, y)`.
pub fn map_viewport_to_guest(
    pos: (f32, f32),
    rect: Rect,
    guest_size: (u32, u32),
) -> Option<(u32, u32)> {
    let (gw, gh) = guest_size;
    if gw == 0 || gh == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }
    let contained = triton_engine::image::compute_contain_dst(
        gw as f32,
        gh as f32,
        [rect.x, rect.y, rect.w, rect.h],
    );
    let [cx, cy, cw, ch] = contained;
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
        // 16:9 guest (1920x1080) inside a square 1000x1000 box at (100, 50):
        // contained height = 1000 / (16/9) = 562.5, centered vertically at y = 50 + 218.75 = 268.75
        let rect = Rect::new(100.0, 50.0, 1000.0, 1000.0);
        let top_left = map_viewport_to_guest((100.0, 268.75), rect, (1920, 1080)).unwrap();
        assert_eq!(top_left, (0, 0));

        let center = map_viewport_to_guest((600.0, 550.0), rect, (1920, 1080)).unwrap();
        assert!((center.0 as i32 - 960).abs() <= 1);
        assert!((center.1 as i32 - 540).abs() <= 1);

        let bottom_right = map_viewport_to_guest((1100.0, 831.25), rect, (1920, 1080)).unwrap();
        assert_eq!(bottom_right, (1919, 1079));
    }
}
