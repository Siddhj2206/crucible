use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

/// Result of an on-demand 3D scanout RGBA readback.
#[derive(Debug)]
pub enum ReadbackResult {
    /// No 3D scanout is active; caller may read the 2D CPU framebuffer.
    No3dActive,
    /// Successfully captured RGBA8888 pixels for the exact `generation`.
    Ok {
        width: u32,
        height: u32,
        generation: u64,
        rgba: Vec<u8>,
    },
    /// A 3D scanout is active, but readback failed; caller must NOT fall back to stale CPU pixels.
    Failed(String),
}

/// Optional on-demand RGBA readback hook used by 3D/Venus scanouts for screenshots.
pub type ScanoutReadbackFn = Arc<dyn Fn() -> ReadbackResult + Send + Sync>;

/// VirtIO absolute tablet axis maximum (`ABS_X` / `ABS_Y` in `0..=32767`).
pub const VIRTIO_ABS_MAX: u32 = 32_767;

/// Dirty rectangle reported directly by `virtio-gpu` on `RESOURCE_FLUSH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Metadata for a single committed guest scanout frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub dirty_rects: Vec<DamageRect>,
}

#[derive(Debug)]
struct SurfaceState {
    generation: u64,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    last_dirty: Vec<DamageRect>,
    last_damage_at: Instant,
}

impl SurfaceState {
    fn meta(&self) -> FrameMeta {
        FrameMeta {
            generation: self.generation,
            width: self.width,
            height: self.height,
            dirty_rects: self.last_dirty.clone(),
        }
    }
}

/// Copies a clipped RGBA8888 sub-rectangle from `src` (at `src_origin`) into `dst`.
#[allow(clippy::too_many_arguments, reason = "2D scanout sub-rectangle blit")]
pub(crate) fn blit_cropped_rows(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_stride_px: u32,
    src_origin_x: u32,
    src_origin_y: u32,
    rect: DamageRect,
) {
    let dst_stride = (dst_w as usize) * 4;
    let src_stride = (src_stride_px as usize) * 4;
    let copy_w = rect.width.min(dst_w.saturating_sub(rect.x)) as usize;
    let copy_h = rect.height.min(dst_h.saturating_sub(rect.y)) as usize;
    let row_bytes = copy_w * 4;
    if row_bytes == 0 || copy_h == 0 {
        return;
    }
    for row in 0..copy_h {
        let dst_y = (rect.y as usize) + row;
        let src_y = (src_origin_y as usize) + dst_y;
        let src_off = src_y * src_stride + ((src_origin_x + rect.x) as usize) * 4;
        let dst_off = dst_y * dst_stride + (rect.x as usize) * 4;
        if src_off + row_bytes <= src.len() && dst_off + row_bytes <= dst.len() {
            dst[dst_off..dst_off + row_bytes].copy_from_slice(&src[src_off..src_off + row_bytes]);
        }
    }
}

/// Event-driven guest scanout surface shared between `virtio-gpu` and agent CUA clients.
pub struct FrameSurface {
    state: Mutex<SurfaceState>,
    changed: Condvar,
    readback: Mutex<Option<ScanoutReadbackFn>>,
}

impl FrameSurface {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            state: Mutex::new(SurfaceState {
                generation: 0,
                width,
                height,
                pixels: Vec::new(),
                last_dirty: Vec::new(),
                last_damage_at: Instant::now(),
            }),
            changed: Condvar::new(),
            readback: Mutex::new(None),
        }
    }

    /// Registers an on-demand 3D scanout readback callback used by [`Self::try_snapshot_rgba`].
    pub fn set_readback(&self, cb: Option<ScanoutReadbackFn>) {
        *self.readback.lock() = cb;
    }

    pub fn snapshot_meta(&self) -> FrameMeta {
        self.state.lock().meta()
    }

    /// Updates only the damaged sub-rectangle from a source RGBA8888 resource buffer.
    #[allow(
        clippy::too_many_arguments,
        reason = "scanout crop + dirty-rect blitting parameters"
    )]
    pub fn publish_scanout_damage(
        &self,
        scanout_w: u32,
        scanout_h: u32,
        src_pixels: &[u8],
        src_stride_px: u32,
        src_origin_x: u32,
        src_origin_y: u32,
        rect: DamageRect,
    ) -> u64 {
        let expected_len = (scanout_w as usize)
            .saturating_mul(scanout_h as usize)
            .saturating_mul(4);
        let mut guard = self.state.lock();
        let resized = guard.width != scanout_w
            || guard.height != scanout_h
            || guard.pixels.len() != expected_len;
        if resized {
            guard.width = scanout_w;
            guard.height = scanout_h;
            guard.pixels.resize(expected_len, 0);
        }
        let copy_rect = if resized {
            DamageRect {
                x: 0,
                y: 0,
                width: scanout_w,
                height: scanout_h,
            }
        } else {
            rect
        };
        blit_cropped_rows(
            &mut guard.pixels,
            scanout_w,
            scanout_h,
            src_pixels,
            src_stride_px,
            src_origin_x,
            src_origin_y,
            copy_rect,
        );
        guard.generation = guard.generation.saturating_add(1);
        guard.last_dirty = vec![rect];
        guard.last_damage_at = Instant::now();
        let generation = guard.generation;
        self.changed.notify_all();
        generation
    }

    /// Returns a consistent snapshot of `(width, height, generation, rgba_pixels)`.
    pub fn try_snapshot_rgba(&self) -> std::result::Result<(u32, u32, u64, Vec<u8>), String> {
        if let Some(readback) = self.readback.lock().clone() {
            match readback() {
                ReadbackResult::Ok {
                    width,
                    height,
                    generation,
                    rgba,
                } => return Ok((width, height, generation, rgba)),
                ReadbackResult::Failed(reason) => return Err(reason),
                ReadbackResult::No3dActive => {}
            }
        }
        let guard = self.state.lock();
        Ok((
            guard.width,
            guard.height,
            guard.generation,
            guard.pixels.clone(),
        ))
    }

    /// Convenience wrapper returning `(0, 0, 0, Vec::new())` if 3D readback fails.
    pub fn snapshot_rgba(&self) -> (u32, u32, u64, Vec<u8>) {
        self.try_snapshot_rgba().unwrap_or_default()
    }

    /// Records a guest GPU flush, bumps the frame generation, and wakes waiting agents.
    pub fn record_damage(&self, width: u32, height: u32, dirty_rects: Vec<DamageRect>) -> u64 {
        let mut guard = self.state.lock();
        guard.generation = guard.generation.saturating_add(1);
        guard.width = width;
        guard.height = height;
        guard.last_dirty = dirty_rects;
        guard.last_damage_at = Instant::now();
        let generation = guard.generation;
        self.changed.notify_all();
        generation
    }

    /// Wakes all threads blocked in `wait_for_change_or_cancel` / `wait_for_idle_or_cancel`.
    pub fn wake_waiters(&self) {
        let _guard = self.state.lock();
        self.changed.notify_all();
    }

    /// Waits until `generation > since_generation` or `cancel` becomes true, or returns `None` on timeout.
    pub fn wait_for_change_or_cancel(
        &self,
        since_generation: u64,
        timeout: Option<Duration>,
        cancel: &AtomicBool,
    ) -> Option<FrameMeta> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut guard = self.state.lock();
        loop {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            if guard.generation > since_generation {
                return Some(guard.meta());
            }
            if let Some(dl) = deadline {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero()
                    || (self.changed.wait_for(&mut guard, remaining).timed_out()
                        && guard.generation <= since_generation)
                {
                    return None;
                }
            } else {
                self.changed.wait(&mut guard);
            }
        }
    }

    /// Waits until no new GPU damage arrives for at least `quiet_window`, or `cancel`/timeout fires.
    pub fn wait_for_idle_or_cancel(
        &self,
        quiet_window: Duration,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Option<FrameMeta> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock();
        loop {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            let elapsed_quiet = now.saturating_duration_since(guard.last_damage_at);
            if elapsed_quiet >= quiet_window {
                return Some(guard.meta());
            }
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return None;
            }
            self.changed
                .wait_for(&mut guard, (quiet_window - elapsed_quiet).min(remaining));
        }
    }
}

/// Pointer coordinate in either exact framebuffer pixels or `[0.0, 1.0]` normalized space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "space", rename_all = "snake_case")]
pub enum PointerCoord {
    Pixel { x: u32, y: u32 },
    Normalized { x: f64, y: f64 },
}

impl PointerCoord {
    pub fn to_pixel(self, width: u32, height: u32) -> (u32, u32) {
        let (max_x, max_y) = (width.saturating_sub(1), height.saturating_sub(1));
        match self {
            Self::Pixel { x, y } => (x.min(max_x), y.min(max_y)),
            Self::Normalized { x, y } => (
                ((x.clamp(0.0, 1.0) * f64::from(max_x)).round() as u32).min(max_x),
                ((y.clamp(0.0, 1.0) * f64::from(max_y)).round() as u32).min(max_y),
            ),
        }
    }

    pub fn to_virtio_abs(self, width: u32, height: u32) -> (u32, u32) {
        let (px, py) = self.to_pixel(width, height);
        let scale = |p: u32, dim: u32| -> u32 {
            if dim <= 1 {
                0
            } else {
                (((u64::from(p) * u64::from(VIRTIO_ABS_MAX)) / u64::from(dim - 1)) as u32)
                    .min(VIRTIO_ABS_MAX)
            }
        };
        (scale(px, width), scale(py, height))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CuaAction {
    Move {
        to: PointerCoord,
    },
    Click {
        at: PointerCoord,
        #[serde(default = "default_left_button")]
        button: MouseButton,
    },
    DoubleClick {
        at: PointerCoord,
    },
    Drag {
        from: PointerCoord,
        to: PointerCoord,
        #[serde(default = "default_left_button")]
        button: MouseButton,
    },
    Scroll {
        at: PointerCoord,
        dx: i32,
        dy: i32,
    },
    TypeText {
        text: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    WaitForChange {
        timeout_ms: u64,
    },
    WaitForIdle {
        quiet_ms: u64,
        timeout_ms: u64,
    },
    Capture,
}

fn default_left_button() -> MouseButton {
    MouseButton::Left
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionBatch {
    pub actions: Vec<CuaAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReport {
    pub executed: usize,
    #[serde(default)]
    pub suppressed: usize,
    pub frame: FrameMeta,
    pub timed_out: bool,
}

pub trait InputActuator {
    fn pointer_move_abs(&mut self, abs_x: u32, abs_y: u32) -> bool;
    fn pointer_button(&mut self, button: MouseButton, pressed: bool) -> bool;
    fn pointer_scroll(&mut self, dx: i32, dy: i32) -> bool;
    fn type_text(&mut self, text: &str) -> bool;
    fn hotkey(&mut self, keys: &[String]) -> bool;
}

/// Executes an `ActionBatch` atomically against `actuator` and `surface`,
/// aborting cleanly if `cancel` is signalled.
pub fn execute_batch_with_cancel(
    batch: &ActionBatch,
    surface: &FrameSurface,
    actuator: &mut dyn InputActuator,
    cancel: &AtomicBool,
) -> BatchReport {
    let (mut executed, mut suppressed, mut timed_out) = (0usize, 0usize, false);
    let mut last_gen = surface.snapshot_meta().generation;
    let click = |act: &mut dyn InputActuator, btn: MouseButton| {
        act.pointer_button(btn, true) && act.pointer_button(btn, false)
    };

    for action in &batch.actions {
        if cancel.load(Ordering::Acquire) {
            timed_out = true;
            break;
        }
        let meta = surface.snapshot_meta();
        let abs = |c: PointerCoord| c.to_virtio_abs(meta.width, meta.height);
        let accepted = match action {
            CuaAction::Move { to } => {
                let (x, y) = abs(*to);
                actuator.pointer_move_abs(x, y)
            }
            CuaAction::Click { at, button } => {
                let (x, y) = abs(*at);
                actuator.pointer_move_abs(x, y) && click(actuator, *button)
            }
            CuaAction::DoubleClick { at } => {
                let (x, y) = abs(*at);
                actuator.pointer_move_abs(x, y)
                    && click(actuator, MouseButton::Left)
                    && click(actuator, MouseButton::Left)
            }
            CuaAction::Drag { from, to, button } => {
                let ((fx, fy), (tx, ty)) = (abs(*from), abs(*to));
                actuator.pointer_move_abs(fx, fy)
                    && actuator.pointer_button(*button, true)
                    && actuator.pointer_move_abs(tx, ty)
                    && actuator.pointer_button(*button, false)
            }
            CuaAction::Scroll { at, dx, dy } => {
                let (x, y) = abs(*at);
                actuator.pointer_move_abs(x, y) && actuator.pointer_scroll(*dx, *dy)
            }
            CuaAction::TypeText { text } => actuator.type_text(text),
            CuaAction::Hotkey { keys } => actuator.hotkey(keys),
            CuaAction::WaitForChange { timeout_ms } => {
                if let Some(u) = surface.wait_for_change_or_cancel(
                    last_gen,
                    Some(Duration::from_millis(*timeout_ms)),
                    cancel,
                ) {
                    last_gen = u.generation;
                } else {
                    timed_out = true;
                }
                true
            }
            CuaAction::WaitForIdle {
                quiet_ms,
                timeout_ms,
            } => {
                if let Some(s) = surface.wait_for_idle_or_cancel(
                    Duration::from_millis(*quiet_ms),
                    Duration::from_millis(*timeout_ms),
                    cancel,
                ) {
                    last_gen = s.generation;
                } else {
                    timed_out = true;
                }
                true
            }
            CuaAction::Capture => {
                last_gen = meta.generation;
                true
            }
        };
        if accepted {
            executed += 1;
        } else {
            suppressed += 1;
        }
    }

    BatchReport {
        executed,
        suppressed,
        frame: surface.snapshot_meta(),
        timed_out,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[derive(Default)]
    struct RecordingActuator {
        events: Vec<String>,
        trigger_on_hotkey: Option<mpsc::Sender<()>>,
    }

    impl InputActuator for RecordingActuator {
        fn pointer_move_abs(&mut self, abs_x: u32, abs_y: u32) -> bool {
            self.events.push(format!("move:{abs_x},{abs_y}"));
            true
        }
        fn pointer_button(&mut self, button: MouseButton, pressed: bool) -> bool {
            self.events.push(format!("btn:{button:?}:{pressed}"));
            true
        }
        fn pointer_scroll(&mut self, dx: i32, dy: i32) -> bool {
            self.events.push(format!("scroll:{dx},{dy}"));
            true
        }
        fn type_text(&mut self, text: &str) -> bool {
            self.events.push(format!("type:{text}"));
            true
        }
        fn hotkey(&mut self, keys: &[String]) -> bool {
            self.events.push(format!("hotkey:{}", keys.join("+")));
            if let Some(tx) = self.trigger_on_hotkey.take() {
                let _ = tx.send(());
            }
            true
        }
    }

    #[test]
    fn coordinate_mapping_is_exact_one_to_one() {
        assert_eq!(
            PointerCoord::Pixel { x: 0, y: 0 }.to_virtio_abs(1920, 1080),
            (0, 0)
        );
        assert_eq!(
            PointerCoord::Pixel { x: 1919, y: 1079 }.to_virtio_abs(1920, 1080),
            (VIRTIO_ABS_MAX, VIRTIO_ABS_MAX)
        );
        assert_eq!(
            PointerCoord::Normalized { x: 0.5, y: 0.5 }.to_pixel(1920, 1080),
            (960, 540)
        );
    }

    #[test]
    fn failed_3d_readback_does_not_fall_back_to_stale_cpu_pixels() {
        let surface = FrameSurface::new(2, 2);
        surface.publish_scanout_damage(
            2,
            2,
            &[0xFF; 16],
            2,
            0,
            0,
            DamageRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
        );
        surface.set_readback(Some(Arc::new(|| {
            ReadbackResult::Failed("GPU readback failed".into())
        })));
        assert!(surface.try_snapshot_rgba().is_err());
    }

    #[test]
    fn wait_for_change_wakes_on_gpu_damage_and_batches_actions() {
        let surface = Arc::new(FrameSurface::new(1280, 720));
        let (tx, rx) = mpsc::channel::<()>();
        let bg = Arc::clone(&surface);
        let producer = thread::spawn(move || {
            rx.recv().expect("triggered");
            bg.record_damage(
                1280,
                720,
                vec![DamageRect {
                    x: 100,
                    y: 200,
                    width: 300,
                    height: 40,
                }],
            );
        });
        let batch = ActionBatch {
            actions: vec![
                CuaAction::Click {
                    at: PointerCoord::Normalized { x: 0.5, y: 0.5 },
                    button: MouseButton::Left,
                },
                CuaAction::TypeText {
                    text: "hello crucible".into(),
                },
                CuaAction::Hotkey {
                    keys: vec!["ctrl".into(), "enter".into()],
                },
                CuaAction::WaitForChange { timeout_ms: 500 },
            ],
        };
        let mut actuator = RecordingActuator {
            trigger_on_hotkey: Some(tx),
            ..Default::default()
        };
        let report =
            execute_batch_with_cancel(&batch, &surface, &mut actuator, &AtomicBool::new(false));
        producer.join().expect("join");
        assert_eq!(
            (report.executed, report.timed_out, report.frame.generation),
            (4, false, 1)
        );
    }
}
