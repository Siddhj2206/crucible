//! Modern VirtIO 1.2 Input devices (`virtio-input`, device ID 18) and
//! `VirtioInputMux` for concurrent human + CUA agent input with zero stuck keys.
//!
//! Exposes three dedicated VirtIO-PCI input endpoints matching Linux `virtio_input`:
//! - **Keyboard**: full AT/evdev keyboard (`KEY_ESC..=KEY_MAX`, `EV_LED`, `EV_REP`)
//! - **Absolute Tablet**: 1:1 pointer (`ABS_X`/`ABS_Y` in `0..=32767`, mouse buttons, hi-res scroll)
//! - **Relative Mouse**: unaccelerated pointer (`REL_X`/`REL_Y`, mouse buttons, hi-res scroll)

use std::collections::{HashSet, VecDeque};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use vmm_sys_util::eventfd::EventFd;

use crate::cua::{InputActuator, MouseButton, VIRTIO_ABS_MAX};
use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{
    HostEventWake, QueueLimits, VIRTIO_DEVICE_INPUT, VIRTIO_F_VERSION_1, VirtQueue, VirtioDevice,
};

// VirtIO input config select values (VirtIO 1.2 §5.8.2)
const CFG_UNSET: u8 = 0x00;
const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

// Linux evdev event types
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_LED: u16 = 0x11;
pub const EV_REP: u16 = 0x14;

pub const SYN_REPORT: u16 = 0x00;

// Linux evdev relative axes
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_WHEEL_HI_RES: u16 = 0x0b;
pub const REL_HWHEEL_HI_RES: u16 = 0x0c;

// Linux evdev absolute axes
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

// Linux evdev mouse buttons
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

const BUS_VIRTUAL: u16 = 0x06;
const MAX_PENDING_EVENTS: usize = 2048;

/// A single 8-byte `virtio_input_event` packet (`struct virtio_input_event`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    pub const fn new(event_type: u16, code: u16, value: i32) -> Self {
        Self {
            event_type,
            code,
            value,
        }
    }

    pub const fn syn_report() -> Self {
        Self::new(EV_SYN, SYN_REPORT, 0)
    }

    pub fn to_le_bytes(self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..2].copy_from_slice(&self.event_type.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }
}

/// Which logical VirtIO input device personality this endpoint presents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtioInputKind {
    Keyboard,
    Tablet,
    Mouse,
}

/// Thread-safe handle allowing host display / CUA threads to inject events into
/// a running `VirtioInput` PCI device with zero polling.
#[derive(Clone)]
pub struct VirtioInputHandle {
    pending: Arc<Mutex<VecDeque<VirtioInputEvent>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioInputHandle {
    /// Queues one or more `virtio_input_event` packets and wakes the device worker.
    pub fn push_events(&self, events: &[VirtioInputEvent]) {
        if events.is_empty() {
            return;
        }
        {
            let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            for &ev in events {
                if q.len() >= MAX_PENDING_EVENTS {
                    q.pop_front();
                }
                q.push_back(ev);
            }
        }
        let _ = self.wake_fd.write(1);
    }
}

/// VirtIO 1.2 Input device (`VIRTIO_DEVICE_INPUT = 18`).
pub struct VirtioInput {
    kind: VirtioInputKind,
    select: u8,
    subsel: u8,
    pending: Arc<Mutex<VecDeque<VirtioInputEvent>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioInput {
    pub fn new(kind: VirtioInputKind) -> Result<(Self, VirtioInputHandle)> {
        let pending = Arc::new(Mutex::new(VecDeque::with_capacity(64)));
        let wake_fd = Arc::new(EventFd::new(libc::EFD_NONBLOCK)?);
        let handle = VirtioInputHandle {
            pending: Arc::clone(&pending),
            wake_fd: Arc::clone(&wake_fd),
        };
        let dev = Self {
            kind,
            select: CFG_UNSET,
            subsel: 0,
            pending,
            wake_fd,
        };
        Ok((dev, handle))
    }

    fn build_config_payload(&self) -> Vec<u8> {
        match self.select {
            CFG_ID_NAME => match self.kind {
                VirtioInputKind::Keyboard => b"Crucible VirtIO Keyboard".to_vec(),
                VirtioInputKind::Tablet => b"Crucible VirtIO Tablet".to_vec(),
                VirtioInputKind::Mouse => b"Crucible VirtIO Mouse".to_vec(),
            },
            CFG_ID_SERIAL => match self.kind {
                VirtioInputKind::Keyboard => b"crucible-kbd-0".to_vec(),
                VirtioInputKind::Tablet => b"crucible-tablet-0".to_vec(),
                VirtioInputKind::Mouse => b"crucible-mouse-0".to_vec(),
            },
            CFG_ID_DEVIDS => {
                let product: u16 = match self.kind {
                    VirtioInputKind::Keyboard => 0x0001,
                    VirtioInputKind::Tablet => 0x0002,
                    VirtioInputKind::Mouse => 0x0003,
                };
                let mut out = [0u8; 8];
                out[0..2].copy_from_slice(&BUS_VIRTUAL.to_le_bytes());
                out[2..4].copy_from_slice(&0x1af4u16.to_le_bytes());
                out[4..6].copy_from_slice(&product.to_le_bytes());
                out[6..8].copy_from_slice(&1u16.to_le_bytes());
                out.to_vec()
            }
            CFG_PROP_BITS => Vec::new(),
            CFG_EV_BITS => self.build_ev_bits(u16::from(self.subsel)),
            CFG_ABS_INFO if self.kind == VirtioInputKind::Tablet => {
                if u16::from(self.subsel) == ABS_X || u16::from(self.subsel) == ABS_Y {
                    let mut out = [0u8; 20];
                    // min = 0, max = VIRTIO_ABS_MAX, fuzz = 0, flat = 0, res = 0
                    out[4..8].copy_from_slice(&VIRTIO_ABS_MAX.to_le_bytes());
                    out.to_vec()
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    fn build_ev_bits(&self, ev_type: u16) -> Vec<u8> {
        let mut bits = [0u8; 128];
        let mut max_bit: Option<usize> = None;
        let mut set_bit = |bit: u16| {
            let b = usize::from(bit);
            if b / 8 < bits.len() {
                bits[b / 8] |= 1 << (b % 8);
                max_bit = Some(max_bit.map_or(b, |m| m.max(b)));
            }
        };

        match (self.kind, ev_type) {
            (VirtioInputKind::Keyboard, EV_SYN) => {
                set_bit(EV_SYN);
                set_bit(EV_KEY);
                set_bit(EV_LED);
                set_bit(EV_REP);
            }
            (VirtioInputKind::Keyboard, EV_KEY) => {
                for code in 1..=248u16 {
                    set_bit(code);
                }
            }
            (VirtioInputKind::Keyboard, EV_LED) => {
                for led in 0..=4u16 {
                    set_bit(led);
                }
            }
            (VirtioInputKind::Tablet, EV_SYN) => {
                set_bit(EV_SYN);
                set_bit(EV_KEY);
                set_bit(EV_REL);
                set_bit(EV_ABS);
            }
            (VirtioInputKind::Tablet, EV_KEY) | (VirtioInputKind::Mouse, EV_KEY) => {
                for btn in BTN_LEFT..=BTN_EXTRA {
                    set_bit(btn);
                }
            }
            (VirtioInputKind::Tablet, EV_ABS) => {
                set_bit(ABS_X);
                set_bit(ABS_Y);
            }
            (VirtioInputKind::Tablet, EV_REL) => {
                set_bit(REL_HWHEEL);
                set_bit(REL_WHEEL);
                set_bit(REL_WHEEL_HI_RES);
                set_bit(REL_HWHEEL_HI_RES);
            }
            (VirtioInputKind::Mouse, EV_SYN) => {
                set_bit(EV_SYN);
                set_bit(EV_KEY);
                set_bit(EV_REL);
            }
            (VirtioInputKind::Mouse, EV_REL) => {
                set_bit(REL_X);
                set_bit(REL_Y);
                set_bit(REL_HWHEEL);
                set_bit(REL_WHEEL);
                set_bit(REL_WHEEL_HI_RES);
                set_bit(REL_HWHEEL_HI_RES);
            }
            _ => {}
        }

        match max_bit {
            Some(m) => bits[..(m / 8) + 1].to_vec(),
            None => Vec::new(),
        }
    }

    fn drain_to_eventq(&mut self, queue: &mut VirtQueue, mem: &DmaMemory) -> Result<bool> {
        if !queue.ready {
            return Ok(false);
        }
        let mut delivered = false;
        loop {
            let next_ev = {
                let q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                q.front().copied()
            };
            let Some(ev) = next_ev else {
                break;
            };
            let Some(chain) = queue.pop_validated(mem, QueueLimits::CONTROL)? else {
                // Guest has not replenished eventq yet; keep event queued.
                break;
            };
            {
                let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                let _ = q.pop_front();
            }
            let bytes = ev.to_le_bytes();
            let mut written = 0u32;
            for desc in &chain.writable {
                if desc.len >= 8 {
                    mem.write_slice(desc.addr, &bytes)?;
                    written = 8;
                    break;
                }
            }
            if queue.push_used(mem, chain.head, written)? {
                delivered = true;
            }
        }
        Ok(delivered)
    }
}

impl VirtioDevice for VirtioInput {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_INPUT
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // Queue 0 = eventq (device -> guest), Queue 1 = statusq (guest -> device LEDs)
        &[64, 64]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let payload = self.build_config_payload();
        let mut cfg = [0u8; 136];
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        cfg[2] = payload.len().min(128) as u8;
        let copy_len = payload.len().min(128);
        cfg[8..8 + copy_len].copy_from_slice(&payload[..copy_len]);

        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn config_write(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            match offset + (i as u64) {
                0 => self.select = b,
                1 => self.subsel = b,
                _ => {}
            }
        }
    }

    fn reset(&mut self) {
        self.select = CFG_UNSET;
        self.subsel = 0;
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn host_wake_fd(&self) -> Option<RawFd> {
        Some(self.wake_fd.as_raw_fd())
    }

    fn poll_host_events(
        &mut self,
        queues: &mut [VirtQueue],
        mem: &DmaMemory,
    ) -> Result<HostEventWake> {
        let mut wake = HostEventWake::default();
        if let Some(eventq) = queues.first_mut()
            && self.drain_to_eventq(eventq, mem)?
        {
            wake.queue_irqs |= 1 << 0;
        }
        Ok(wake)
    }

    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        if queue_idx == 0 {
            return self.drain_to_eventq(queue, mem);
        }
        // Queue 1 (statusq): acknowledge LED status updates immediately.
        let mut acked = false;
        while let Some(chain) = queue.pop_validated(mem, QueueLimits::CONTROL)? {
            if queue.push_used(mem, chain.head, 0)? {
                acked = true;
            }
        }
        Ok(acked)
    }
}

/// Identifies whether an input stream originates from the human GUI or a CUA agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    Human,
    Agent,
}

/// Human/agent co-pilot input arbitration policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputArbitrationPolicy {
    /// Both human and agent may inject input; human interaction automatically
    /// releases any agent-held keys/buttons to prevent stuck modifiers.
    #[default]
    CoPilot,
    /// Human input temporarily pauses agent input for a quiet window after
    /// each human event (default 1500 ms) and releases all agent-held keys.
    HumanPriority,
    /// Only human input is accepted; agent input is ignored until released.
    HumanOnly,
}

/// Snapshot of live human/agent input arbitration state exposed over `cua.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputArbitrationStatus {
    pub policy: InputArbitrationPolicy,
    pub active_owner: InputSource,
    pub held_human_keys: usize,
    pub held_agent_keys: usize,
    pub held_human_buttons: usize,
    pub held_agent_buttons: usize,
    pub last_human_input_ms_ago: Option<u64>,
}

const HUMAN_PRIORITY_QUIET_MS: u64 = 1500;

struct HeldState {
    human_keys: HashSet<u16>,
    agent_keys: HashSet<u16>,
    human_buttons: HashSet<u16>,
    agent_buttons: HashSet<u16>,
    scroll_v_acc: i32,
    scroll_h_acc: i32,
    policy: InputArbitrationPolicy,
    active_owner: InputSource,
    last_human_input: Option<Instant>,
}

impl Default for HeldState {
    fn default() -> Self {
        Self {
            human_keys: HashSet::new(),
            agent_keys: HashSet::new(),
            human_buttons: HashSet::new(),
            agent_buttons: HashSet::new(),
            scroll_v_acc: 0,
            scroll_h_acc: 0,
            policy: InputArbitrationPolicy::CoPilot,
            active_owner: InputSource::Human,
            last_human_input: None,
        }
    }
}

/// Multiplexes human Wayland input and AI agent CUA input onto the three VirtIO
/// input endpoints while tracking held keys/buttons per source to prevent stuck keys.
#[derive(Clone)]
pub struct VirtioInputMux {
    keyboard: VirtioInputHandle,
    tablet: VirtioInputHandle,
    mouse: VirtioInputHandle,
    held: Arc<Mutex<HeldState>>,
    batch_lock: Arc<Mutex<()>>,
}

impl VirtioInputMux {
    pub fn new(
        keyboard: VirtioInputHandle,
        tablet: VirtioInputHandle,
        mouse: VirtioInputHandle,
    ) -> Self {
        Self {
            keyboard,
            tablet,
            mouse,
            held: Arc::new(Mutex::new(HeldState::default())),
            batch_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Serializes concurrent CUA `ActionBatch` executions on this multiplexer.
    pub fn lock_batch(&self) -> std::sync::MutexGuard<'_, ()> {
        self.batch_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the current human/agent arbitration status.
    pub fn arbitration_status(&self) -> InputArbitrationStatus {
        let h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        InputArbitrationStatus {
            policy: h.policy,
            active_owner: h.active_owner,
            held_human_keys: h.human_keys.len(),
            held_agent_keys: h.agent_keys.len(),
            held_human_buttons: h.human_buttons.len(),
            held_agent_buttons: h.agent_buttons.len(),
            last_human_input_ms_ago: h.last_human_input.map(|t| t.elapsed().as_millis() as u64),
        }
    }

    /// Updates the human/agent co-pilot arbitration policy.
    pub fn set_policy(&self, policy: InputArbitrationPolicy) {
        {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            h.policy = policy;
        }
        if policy == InputArbitrationPolicy::HumanOnly {
            self.release_source(InputSource::Agent);
        }
    }

    /// Checks whether `source` is currently permitted to inject input, automatically
    /// releasing stuck agent keys when a human takes over.
    fn authorize_source(&self, source: InputSource) -> bool {
        let release_agent = {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            match source {
                InputSource::Human => {
                    h.last_human_input = Some(Instant::now());
                    h.active_owner = InputSource::Human;
                    !h.agent_keys.is_empty() || !h.agent_buttons.is_empty()
                }
                InputSource::Agent => {
                    match h.policy {
                        InputArbitrationPolicy::HumanOnly => return false,
                        InputArbitrationPolicy::HumanPriority => {
                            if h.last_human_input.is_some_and(|t| {
                                t.elapsed().as_millis() < u128::from(HUMAN_PRIORITY_QUIET_MS)
                            }) {
                                return false;
                            }
                        }
                        InputArbitrationPolicy::CoPilot => {}
                    }
                    h.active_owner = InputSource::Agent;
                    false
                }
            }
        };
        if release_agent {
            self.release_source(InputSource::Agent);
        }
        true
    }

    pub fn key(&self, source: InputSource, evdev: u32, pressed: bool) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        let Ok(code) = u16::try_from(evdev) else {
            return false;
        };
        {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let set = match source {
                InputSource::Human => &mut h.human_keys,
                InputSource::Agent => &mut h.agent_keys,
            };
            if pressed {
                set.insert(code);
            } else {
                set.remove(&code);
            }
        }
        self.keyboard.push_events(&[
            VirtioInputEvent::new(EV_KEY, code, i32::from(pressed)),
            VirtioInputEvent::syn_report(),
        ]);
        true
    }

    pub fn mouse_button(&self, source: InputSource, evdev_btn: u32, pressed: bool) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        let Ok(code) = u16::try_from(evdev_btn) else {
            return false;
        };
        {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let set = match source {
                InputSource::Human => &mut h.human_buttons,
                InputSource::Agent => &mut h.agent_buttons,
            };
            if pressed {
                set.insert(code);
            } else {
                set.remove(&code);
            }
        }
        self.tablet.push_events(&[
            VirtioInputEvent::new(EV_KEY, code, i32::from(pressed)),
            VirtioInputEvent::syn_report(),
        ]);
        true
    }

    /// Moves the absolute tablet pointer to `(abs_x, abs_y)` in `0..=32767` with arbitration.
    pub fn mouse_abs_for(&self, source: InputSource, abs_x: u32, abs_y: u32) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        self.mouse_abs(abs_x, abs_y);
        true
    }

    /// Moves the absolute tablet pointer to `(abs_x, abs_y)` in `0..=32767`.
    pub fn mouse_abs(&self, abs_x: u32, abs_y: u32) {
        let x = abs_x.min(VIRTIO_ABS_MAX) as i32;
        let y = abs_y.min(VIRTIO_ABS_MAX) as i32;
        self.tablet.push_events(&[
            VirtioInputEvent::new(EV_ABS, ABS_X, x),
            VirtioInputEvent::new(EV_ABS, ABS_Y, y),
            VirtioInputEvent::syn_report(),
        ]);
    }

    /// Moves the absolute tablet pointer using guest framebuffer pixel coordinates with arbitration.
    pub fn mouse_abs_pixel_for(
        &self,
        source: InputSource,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        self.mouse_abs_pixel(x, y, width, height);
        true
    }

    /// Moves the absolute tablet pointer using guest framebuffer pixel coordinates.
    pub fn mouse_abs_pixel(&self, x: u32, y: u32, width: u32, height: u32) {
        let ax = if width <= 1 {
            0
        } else {
            ((u64::from(x.min(width - 1)) * u64::from(VIRTIO_ABS_MAX)) / u64::from(width - 1))
                as u32
        };
        let ay = if height <= 1 {
            0
        } else {
            ((u64::from(y.min(height - 1)) * u64::from(VIRTIO_ABS_MAX)) / u64::from(height - 1))
                as u32
        };
        self.mouse_abs(ax, ay);
    }

    /// Injects relative pointer motion with human/agent arbitration.
    pub fn mouse_rel_for(&self, source: InputSource, dx: i32, dy: i32) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        self.mouse_rel(dx, dy);
        true
    }

    pub fn mouse_rel(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let mut evs = Vec::with_capacity(3);
        if dx != 0 {
            evs.push(VirtioInputEvent::new(EV_REL, REL_X, dx));
        }
        if dy != 0 {
            evs.push(VirtioInputEvent::new(EV_REL, REL_Y, dy));
        }
        evs.push(VirtioInputEvent::syn_report());
        self.mouse.push_events(&evs);
    }

    /// Injects high-resolution scroll with human/agent arbitration.
    pub fn scroll_120_for(
        &self,
        source: InputSource,
        horizontal_120: i32,
        vertical_120: i32,
    ) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        self.scroll_120(horizontal_120, vertical_120);
        true
    }

    /// Injects high-resolution scroll (`120` = 1 wheel detent; positive vertical = scroll down).
    pub fn scroll_120(&self, horizontal_120: i32, vertical_120: i32) {
        if horizontal_120 == 0 && vertical_120 == 0 {
            return;
        }
        let mut evs = Vec::with_capacity(5);
        // Linux evdev REL_WHEEL positive = scroll UP, whereas Wayland axis_value120 positive = DOWN.
        let v_hi = -vertical_120;
        let h_hi = horizontal_120;
        let (v_detents, h_detents) = {
            let mut st = self.held.lock().unwrap_or_else(|e| e.into_inner());
            st.scroll_v_acc = st.scroll_v_acc.saturating_add(v_hi);
            let vd = st.scroll_v_acc / 120;
            st.scroll_v_acc %= 120;
            st.scroll_h_acc = st.scroll_h_acc.saturating_add(h_hi);
            let hd = st.scroll_h_acc / 120;
            st.scroll_h_acc %= 120;
            (vd, hd)
        };
        if v_hi != 0 {
            evs.push(VirtioInputEvent::new(EV_REL, REL_WHEEL_HI_RES, v_hi));
        }
        if v_detents != 0 {
            evs.push(VirtioInputEvent::new(EV_REL, REL_WHEEL, v_detents));
        }
        if h_hi != 0 {
            evs.push(VirtioInputEvent::new(EV_REL, REL_HWHEEL_HI_RES, h_hi));
        }
        if h_detents != 0 {
            evs.push(VirtioInputEvent::new(EV_REL, REL_HWHEEL, h_detents));
        }
        evs.push(VirtioInputEvent::syn_report());
        self.tablet.push_events(&evs);
    }

    /// Synthetically releases every key and mouse button currently held by `source`.
    pub fn release_source(&self, source: InputSource) {
        let (keys, buttons): (Vec<u16>, Vec<u16>) = {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            match source {
                InputSource::Human => (
                    h.human_keys.drain().collect(),
                    h.human_buttons.drain().collect(),
                ),
                InputSource::Agent => (
                    h.agent_keys.drain().collect(),
                    h.agent_buttons.drain().collect(),
                ),
            }
        };
        if !keys.is_empty() {
            let mut evs = Vec::with_capacity(keys.len() + 1);
            for k in keys {
                evs.push(VirtioInputEvent::new(EV_KEY, k, 0));
            }
            evs.push(VirtioInputEvent::syn_report());
            self.keyboard.push_events(&evs);
        }
        if !buttons.is_empty() {
            let mut evs = Vec::with_capacity(buttons.len() + 1);
            for b in buttons {
                evs.push(VirtioInputEvent::new(EV_KEY, b, 0));
            }
            evs.push(VirtioInputEvent::syn_report());
            self.tablet.push_events(&evs);
        }
    }
}

impl InputActuator for VirtioInputMux {
    fn pointer_move_abs(&mut self, abs_x: u32, abs_y: u32) -> bool {
        self.mouse_abs_for(InputSource::Agent, abs_x, abs_y)
    }

    fn pointer_button(&mut self, button: MouseButton, pressed: bool) -> bool {
        let code = match button {
            MouseButton::Left => u32::from(BTN_LEFT),
            MouseButton::Middle => u32::from(BTN_MIDDLE),
            MouseButton::Right => u32::from(BTN_RIGHT),
        };
        self.mouse_button(InputSource::Agent, code, pressed)
    }

    fn pointer_scroll(&mut self, dx: i32, dy: i32) -> bool {
        self.scroll_120_for(
            InputSource::Agent,
            dx.saturating_mul(120),
            dy.saturating_mul(120),
        )
    }

    fn type_text(&mut self, text: &str) -> bool {
        let mut all_ok = true;
        for ch in text.chars() {
            if let Some((code, shift)) = ascii_to_evdev(ch) {
                if shift && !self.key(InputSource::Agent, 42, true) {
                    all_ok = false;
                    break;
                }
                if !self.key(InputSource::Agent, u32::from(code), true) {
                    if shift {
                        let _ = self.key(InputSource::Agent, 42, false);
                    }
                    all_ok = false;
                    break;
                }
                let _ = self.key(InputSource::Agent, u32::from(code), false);
                if shift {
                    let _ = self.key(InputSource::Agent, 42, false);
                }
            }
        }
        all_ok
    }

    fn hotkey(&mut self, keys: &[String]) -> bool {
        let codes: Vec<u32> = keys
            .iter()
            .filter_map(|k| key_name_to_evdev(k))
            .map(u32::from)
            .collect();
        let mut pressed = Vec::with_capacity(codes.len());
        for &c in &codes {
            if !self.key(InputSource::Agent, c, true) {
                for &p in pressed.iter().rev() {
                    let _ = self.key(InputSource::Agent, p, false);
                }
                return false;
            }
            pressed.push(c);
        }
        for &c in pressed.iter().rev() {
            let _ = self.key(InputSource::Agent, c, false);
        }
        true
    }
}

fn ascii_to_evdev(ch: char) -> Option<(u16, bool)> {
    Some(match ch {
        'a' => (30, false),
        'b' => (48, false),
        'c' => (46, false),
        'd' => (32, false),
        'e' => (18, false),
        'f' => (33, false),
        'g' => (34, false),
        'h' => (35, false),
        'i' => (23, false),
        'j' => (36, false),
        'k' => (37, false),
        'l' => (38, false),
        'm' => (50, false),
        'n' => (49, false),
        'o' => (24, false),
        'p' => (25, false),
        'q' => (16, false),
        'r' => (19, false),
        's' => (31, false),
        't' => (20, false),
        'u' => (22, false),
        'v' => (47, false),
        'w' => (17, false),
        'x' => (45, false),
        'y' => (21, false),
        'z' => (44, false),
        'A'..='Z' => {
            let (c, _) = ascii_to_evdev(ch.to_ascii_lowercase())?;
            (c, true)
        }
        '1' => (2, false),
        '2' => (3, false),
        '3' => (4, false),
        '4' => (5, false),
        '5' => (6, false),
        '6' => (7, false),
        '7' => (8, false),
        '8' => (9, false),
        '9' => (10, false),
        '0' => (11, false),
        ' ' => (57, false),
        '\n' => (28, false),
        '\t' => (15, false),
        '-' => (12, false),
        '=' => (13, false),
        '[' => (26, false),
        ']' => (27, false),
        ';' => (39, false),
        '\'' => (40, false),
        '`' => (41, false),
        '\\' => (43, false),
        ',' => (51, false),
        '.' => (52, false),
        '/' => (53, false),
        _ => return None,
    })
}

fn key_name_to_evdev(name: &str) -> Option<u16> {
    match name.to_ascii_lowercase().as_str() {
        "esc" | "escape" => Some(1),
        "enter" | "return" => Some(28),
        "tab" => Some(15),
        "backspace" => Some(14),
        "space" => Some(57),
        "ctrl" | "control" | "lctrl" => Some(29),
        "rctrl" => Some(97),
        "shift" | "lshift" => Some(42),
        "rshift" => Some(54),
        "alt" | "lalt" => Some(56),
        "ralt" => Some(100),
        "super" | "meta" | "win" => Some(125),
        "up" => Some(103),
        "down" => Some(108),
        "left" => Some(105),
        "right" => Some(106),
        s if s.len() == 1 => ascii_to_evdev(s.chars().next()?).map(|(c, _)| c),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tablet_reports_abs_axis_info_and_ev_bits() {
        let (mut tablet, _handle) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();

        tablet.config_write(0, &[CFG_ABS_INFO, ABS_X as u8]);
        let mut cfg = [0u8; 28];
        tablet.config_read(0, &mut cfg);
        assert_eq!(cfg[2], 20);
        let max_val = u32::from_le_bytes([cfg[12], cfg[13], cfg[14], cfg[15]]);
        assert_eq!(max_val, VIRTIO_ABS_MAX);

        tablet.config_write(0, &[CFG_EV_BITS, EV_SYN as u8]);
        tablet.config_read(0, &mut cfg);
        assert!(cfg[2] >= 1);
        assert_ne!(cfg[8] & (1 << EV_ABS), 0);
        assert_ne!(cfg[8] & (1 << EV_KEY), 0);
    }

    #[test]
    fn mux_releases_stuck_keys_per_source() {
        let (kbd, kbd_h) = VirtioInput::new(VirtioInputKind::Keyboard).unwrap();
        let (_tab, tab_h) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
        let (_ms, ms_h) = VirtioInput::new(VirtioInputKind::Mouse).unwrap();
        let mux = VirtioInputMux::new(kbd_h, tab_h, ms_h);

        mux.key(InputSource::Human, 29, true); // Ctrl down
        mux.key(InputSource::Agent, 30, true); // 'a' down
        mux.release_source(InputSource::Human);

        let q = kbd.pending.lock().unwrap();
        // Should contain: Ctrl press, SYN, 'a' press, SYN, Ctrl release, SYN (not 'a' release)
        assert!(
            q.iter()
                .any(|e| e.event_type == EV_KEY && e.code == 29 && e.value == 0)
        );
        assert!(
            !q.iter()
                .any(|e| e.event_type == EV_KEY && e.code == 30 && e.value == 0)
        );
    }
}
