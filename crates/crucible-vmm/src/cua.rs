use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

/// Event-driven guest scanout surface shared between `virtio-gpu` and agent CUA clients.
///
/// Unlike polling screenshot loops, `wait_for_change` and `wait_for_idle` block on a
/// `Condvar` woken directly by guest `RESOURCE_FLUSH` commits (0% idle CPU).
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
        *self.readback.lock().unwrap_or_else(|e| e.into_inner()) = cb;
    }

    pub fn snapshot_meta(&self) -> FrameMeta {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        FrameMeta {
            generation: guard.generation,
            width: guard.width,
            height: guard.height,
            dirty_rects: guard.last_dirty.clone(),
        }
    }

    /// Records a guest GPU flush with updated RGBA8888 framebuffer pixels and wakes waiting agents.
    pub fn publish_frame(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
        dirty_rects: Vec<DamageRect>,
    ) -> u64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.saturating_add(1);
        guard.width = width;
        guard.height = height;
        guard.pixels.resize(rgba.len(), 0);
        guard.pixels.copy_from_slice(rgba);
        guard.last_dirty = dirty_rects;
        guard.last_damage_at = Instant::now();
        let generation = guard.generation;
        self.changed.notify_all();
        generation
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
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

        let dst_stride = (scanout_w as usize) * 4;
        let src_stride = (src_stride_px as usize) * 4;
        let copy_w = copy_rect.width.min(scanout_w.saturating_sub(copy_rect.x)) as usize;
        let copy_h = copy_rect.height.min(scanout_h.saturating_sub(copy_rect.y)) as usize;
        let row_bytes = copy_w * 4;
        if row_bytes > 0 && copy_h > 0 {
            for row in 0..copy_h {
                let dst_y = (copy_rect.y as usize) + row;
                let src_y = (src_origin_y as usize) + dst_y;
                let src_off = src_y * src_stride + ((src_origin_x + copy_rect.x) as usize) * 4;
                let dst_off = dst_y * dst_stride + (copy_rect.x as usize) * 4;
                if src_off + row_bytes <= src_pixels.len()
                    && dst_off + row_bytes <= guard.pixels.len()
                {
                    guard.pixels[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&src_pixels[src_off..src_off + row_bytes]);
                }
            }
        }

        guard.generation = guard.generation.saturating_add(1);
        guard.last_dirty = vec![rect];
        guard.last_damage_at = Instant::now();
        let generation = guard.generation;
        self.changed.notify_all();
        generation
    }

    /// Returns a consistent snapshot of `(width, height, generation, rgba_pixels)`.
    ///
    /// When a 3D scanout is active, returns the exact generation captured by the 3D
    /// readback hook and returns `Err` on readback failure instead of falling back to
    /// stale 2D CPU pixels.
    pub fn try_snapshot_rgba(&self) -> std::result::Result<(u32, u32, u64, Vec<u8>), String> {
        let cb = self
            .readback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(readback) = cb {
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
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.saturating_add(1);
        guard.width = width;
        guard.height = height;
        guard.last_dirty = dirty_rects;
        guard.last_damage_at = Instant::now();
        let generation = guard.generation;
        self.changed.notify_all();
        generation
    }

    /// Wakes all threads blocked in `wait_for_change` / `wait_for_idle`.
    pub fn wake_waiters(&self) {
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            if guard.generation > since_generation {
                return Some(FrameMeta {
                    generation: guard.generation,
                    width: guard.width,
                    height: guard.height,
                    dirty_rects: guard.last_dirty.clone(),
                });
            }
            if let Some(dl) = deadline {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                let (next_guard, wait_res) = self
                    .changed
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                if wait_res.timed_out() && guard.generation <= since_generation {
                    return None;
                }
            } else {
                guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    pub fn wait_for_change(&self, since_generation: u64, timeout: Duration) -> Option<FrameMeta> {
        static NEVER: AtomicBool = AtomicBool::new(false);
        self.wait_for_change_or_cancel(since_generation, Some(timeout), &NEVER)
    }

    /// Waits until no new GPU damage arrives for at least `quiet_window`, or `cancel`/timeout fires.
    pub fn wait_for_idle_or_cancel(
        &self,
        quiet_window: Duration,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Option<FrameMeta> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            let elapsed_quiet = now.saturating_duration_since(guard.last_damage_at);
            if elapsed_quiet >= quiet_window {
                return Some(FrameMeta {
                    generation: guard.generation,
                    width: guard.width,
                    height: guard.height,
                    dirty_rects: guard.last_dirty.clone(),
                });
            }
            let remaining_total = deadline.saturating_duration_since(now);
            if remaining_total.is_zero() {
                return None;
            }
            let wait_for = (quiet_window - elapsed_quiet).min(remaining_total);
            let (next_guard, _) = self
                .changed
                .wait_timeout(guard, wait_for)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    pub fn wait_for_idle(&self, quiet_window: Duration, timeout: Duration) -> Option<FrameMeta> {
        static NEVER: AtomicBool = AtomicBool::new(false);
        self.wait_for_idle_or_cancel(quiet_window, timeout, &NEVER)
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
        let max_x = width.saturating_sub(1);
        let max_y = height.saturating_sub(1);
        match self {
            Self::Pixel { x, y } => (x.min(max_x), y.min(max_y)),
            Self::Normalized { x, y } => {
                let px = (x.clamp(0.0, 1.0) * f64::from(max_x)).round() as u32;
                let py = (y.clamp(0.0, 1.0) * f64::from(max_y)).round() as u32;
                (px.min(max_x), py.min(max_y))
            }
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
    let mut executed = 0usize;
    let mut suppressed = 0usize;
    let mut timed_out = false;
    let mut last_gen = surface.snapshot_meta().generation;

    for action in &batch.actions {
        if cancel.load(Ordering::Acquire) {
            timed_out = true;
            break;
        }
        let meta = surface.snapshot_meta();
        let accepted = match action {
            CuaAction::Move { to } => {
                let (ax, ay) = to.to_virtio_abs(meta.width, meta.height);
                actuator.pointer_move_abs(ax, ay)
            }
            CuaAction::Click { at, button } => {
                let (ax, ay) = at.to_virtio_abs(meta.width, meta.height);
                actuator.pointer_move_abs(ax, ay)
                    && actuator.pointer_button(*button, true)
                    && actuator.pointer_button(*button, false)
            }
            CuaAction::DoubleClick { at } => {
                let (ax, ay) = at.to_virtio_abs(meta.width, meta.height);
                let mut ok = actuator.pointer_move_abs(ax, ay);
                for _ in 0..2 {
                    ok = ok
                        && actuator.pointer_button(MouseButton::Left, true)
                        && actuator.pointer_button(MouseButton::Left, false);
                }
                ok
            }
            CuaAction::Drag { from, to, button } => {
                let (fx, fy) = from.to_virtio_abs(meta.width, meta.height);
                let (tx, ty) = to.to_virtio_abs(meta.width, meta.height);
                actuator.pointer_move_abs(fx, fy)
                    && actuator.pointer_button(*button, true)
                    && actuator.pointer_move_abs(tx, ty)
                    && actuator.pointer_button(*button, false)
            }
            CuaAction::Scroll { at, dx, dy } => {
                let (ax, ay) = at.to_virtio_abs(meta.width, meta.height);
                actuator.pointer_move_abs(ax, ay) && actuator.pointer_scroll(*dx, *dy)
            }
            CuaAction::TypeText { text } => actuator.type_text(text),
            CuaAction::Hotkey { keys } => actuator.hotkey(keys),
            CuaAction::WaitForChange { timeout_ms } => {
                if let Some(updated) = surface.wait_for_change_or_cancel(
                    last_gen,
                    Some(Duration::from_millis(*timeout_ms)),
                    cancel,
                ) {
                    last_gen = updated.generation;
                } else {
                    timed_out = true;
                }
                true
            }
            CuaAction::WaitForIdle {
                quiet_ms,
                timeout_ms,
            } => {
                if let Some(settled) = surface.wait_for_idle_or_cancel(
                    Duration::from_millis(*quiet_ms),
                    Duration::from_millis(*timeout_ms),
                    cancel,
                ) {
                    last_gen = settled.generation;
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

pub fn execute_batch(
    batch: &ActionBatch,
    surface: &FrameSurface,
    actuator: &mut dyn InputActuator,
) -> BatchReport {
    static NEVER: AtomicBool = AtomicBool::new(false);
    execute_batch_with_cancel(batch, surface, actuator, &NEVER)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[derive(Default)]
    struct RecordingActuator {
        events: Vec<String>,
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
        surface.publish_frame(2, 2, &[0xFF; 16], Vec::new());
        surface.set_readback(Some(Arc::new(|| {
            ReadbackResult::Failed("GPU readback failed".into())
        })));
        assert!(surface.try_snapshot_rgba().is_err());
    }

    #[test]
    fn wait_for_change_wakes_on_gpu_damage_and_batches_actions() {
        let surface = Arc::new(FrameSurface::new(1280, 720));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let bg_surface = Arc::clone(&surface);

        let producer = thread::spawn(move || {
            rx.recv().expect("triggered");
            bg_surface.record_damage(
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

        struct TriggeringActuator {
            inner: RecordingActuator,
            trigger: Option<std::sync::mpsc::Sender<()>>,
        }

        impl InputActuator for TriggeringActuator {
            fn pointer_move_abs(&mut self, abs_x: u32, abs_y: u32) -> bool {
                self.inner.pointer_move_abs(abs_x, abs_y)
            }
            fn pointer_button(&mut self, button: MouseButton, pressed: bool) -> bool {
                self.inner.pointer_button(button, pressed)
            }
            fn pointer_scroll(&mut self, dx: i32, dy: i32) -> bool {
                self.inner.pointer_scroll(dx, dy)
            }
            fn type_text(&mut self, text: &str) -> bool {
                self.inner.type_text(text)
            }
            fn hotkey(&mut self, keys: &[String]) -> bool {
                let ok = self.inner.hotkey(keys);
                if let Some(tx) = self.trigger.take() {
                    let _ = tx.send(());
                }
                ok
            }
        }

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

        let mut actuator = TriggeringActuator {
            inner: RecordingActuator::default(),
            trigger: Some(tx),
        };
        let report = execute_batch(&batch, &surface, &mut actuator);
        producer.join().expect("join");

        assert_eq!(report.executed, 4);
        assert!(!report.timed_out);
        assert_eq!(report.frame.generation, 1);
    }
}
