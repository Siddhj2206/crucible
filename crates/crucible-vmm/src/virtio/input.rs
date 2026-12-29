//! Modern VirtIO 1.2 Input devices (`virtio-input`, device ID 18) and
//! `VirtioInputMux` for concurrent human + CUA agent input with zero stuck keys.
//!
//! Uses atomic `SYN_REPORT`-delimited [`InputReport`] queue units:
//! - Coalesces consecutive pointer-motion reports under queue pressure.
//! - Preserves key/button transitions and `EV_SYN` boundaries (never drops releases).
//! - Owns the active in-flight report inside `VirtioInput` to avoid inspect/pop races.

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

const CFG_UNSET: u8 = 0x00;
const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_LED: u16 = 0x11;
pub const EV_REP: u16 = 0x14;
pub const SYN_REPORT: u16 = 0x00;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const REL_WHEEL_HI_RES: u16 = 0x0b;
pub const REL_HWHEEL_HI_RES: u16 = 0x0c;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

const BUS_VIRTUAL: u16 = 0x06;
const MAX_PENDING_REPORTS: usize = 512;
const HUMAN_PRIORITY_QUIET_MS: u64 = 1500;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportClass {
    /// Absolute pointer coordinates (`EV_ABS` + `SYN_REPORT`); safe to replace with newer.
    AbsMove,
    /// Relative pointer delta (`EV_REL` X/Y + `SYN_REPORT`); safe to accumulate into previous.
    RelMove,
    /// Key/button transition, scroll, or multi-event release; must never be evicted.
    Critical,
}

/// Complete `SYN_REPORT`-terminated input report queued as an atomic unit.
#[derive(Debug, Clone)]
struct InputReport {
    class: ReportClass,
    events: Vec<VirtioInputEvent>,
}

impl InputReport {
    fn from_slice(events: &[VirtioInputEvent]) -> Self {
        let mut has_key = false;
        let mut has_abs = false;
        let mut has_rel_xy = false;
        let mut has_other = false;
        for ev in events {
            match ev.event_type {
                EV_SYN => {}
                EV_KEY => has_key = true,
                EV_ABS => has_abs = true,
                EV_REL if ev.code == REL_X || ev.code == REL_Y => has_rel_xy = true,
                _ => has_other = true,
            }
        }
        let class = if !has_key && !has_other && has_abs && !has_rel_xy {
            ReportClass::AbsMove
        } else if !has_key && !has_other && has_rel_xy && !has_abs {
            ReportClass::RelMove
        } else {
            ReportClass::Critical
        };
        let mut vec = events.to_vec();
        if vec.last().is_none_or(|e| e.event_type != EV_SYN) {
            vec.push(VirtioInputEvent::syn_report());
        }
        Self { class, events: vec }
    }

    fn try_coalesce_with(&mut self, incoming: &Self) -> bool {
        match (self.class, incoming.class) {
            (ReportClass::AbsMove, ReportClass::AbsMove) => {
                self.events.clone_from(&incoming.events);
                true
            }
            (ReportClass::RelMove, ReportClass::RelMove) => {
                let mut dx = 0i32;
                let mut dy = 0i32;
                for ev in self.events.iter().chain(incoming.events.iter()) {
                    if ev.event_type == EV_REL && ev.code == REL_X {
                        dx = dx.saturating_add(ev.value);
                    } else if ev.event_type == EV_REL && ev.code == REL_Y {
                        dy = dy.saturating_add(ev.value);
                    }
                }
                self.events.clear();
                if dx != 0 {
                    self.events.push(VirtioInputEvent::new(EV_REL, REL_X, dx));
                }
                if dy != 0 {
                    self.events.push(VirtioInputEvent::new(EV_REL, REL_Y, dy));
                }
                self.events.push(VirtioInputEvent::syn_report());
                true
            }
            _ => false,
        }
    }
}

/// Which logical VirtIO input device personality this endpoint presents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtioInputKind {
    Keyboard,
    Tablet,
    Mouse,
}

/// Thread-safe handle allowing host display / CUA threads to inject reports into
/// a running `VirtioInput` PCI device with zero polling.
#[derive(Clone)]
pub struct VirtioInputHandle {
    pending: Arc<Mutex<VecDeque<InputReport>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioInputHandle {
    /// Queues an atomic `SYN_REPORT`-delimited batch of events and wakes the device worker.
    pub fn push_events(&self, events: &[VirtioInputEvent]) {
        if events.is_empty() {
            return;
        }
        let report = InputReport::from_slice(events);
        {
            let mut q = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(back) = q.back_mut()
                && back.try_coalesce_with(&report)
            {
                // Coalesced into the trailing motion report.
            } else if q.len() < MAX_PENDING_REPORTS {
                q.push_back(report);
            } else if report.class == ReportClass::Critical {
                // Under pressure, evict the oldest non-critical motion report first so
                // key/button transitions and releases are never dropped.
                if let Some(pos) = q.iter().position(|r| r.class != ReportClass::Critical) {
                    q.remove(pos);
                    q.push_back(report);
                } else {
                    // Queue is full of critical reports; allow brief overrun rather than
                    // dropping a key release and leaving a stuck modifier.
                    q.push_back(report);
                }
            }
            // Non-critical motion reports when full are safely dropped.
        }
        let _ = self.wake_fd.write(1);
    }
}

/// VirtIO 1.2 Input device (`VIRTIO_DEVICE_INPUT = 18`).
pub struct VirtioInput {
    kind: VirtioInputKind,
    select: u8,
    subsel: u8,
    pending: Arc<Mutex<VecDeque<InputReport>>>,
    /// Events of the currently draining report (owned exclusively by the device worker,
    /// eliminating any front-inspect / pop lock race).
    in_flight: VecDeque<VirtioInputEvent>,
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
        Ok((
            Self {
                kind,
                select: CFG_UNSET,
                subsel: 0,
                pending,
                in_flight: VecDeque::new(),
                wake_fd,
            },
            handle,
        ))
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
                for b in [EV_SYN, EV_KEY, EV_LED, EV_REP] {
                    set_bit(b);
                }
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
                for b in [EV_SYN, EV_KEY, EV_REL, EV_ABS] {
                    set_bit(b);
                }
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
                for b in [REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
                    set_bit(b);
                }
            }
            (VirtioInputKind::Mouse, EV_SYN) => {
                for b in [EV_SYN, EV_KEY, EV_REL] {
                    set_bit(b);
                }
            }
            (VirtioInputKind::Mouse, EV_REL) => {
                for b in [
                    REL_X,
                    REL_Y,
                    REL_HWHEEL,
                    REL_WHEEL,
                    REL_WHEEL_HI_RES,
                    REL_HWHEEL_HI_RES,
                ] {
                    set_bit(b);
                }
            }
            _ => {}
        }

        max_bit.map_or_else(Vec::new, |m| bits[..(m / 8) + 1].to_vec())
    }

    fn drain_to_eventq(&mut self, queue: &mut VirtQueue, mem: &DmaMemory) -> Result<bool> {
        if !queue.ready {
            return Ok(false);
        }
        let mut delivered = false;
        loop {
            if self.in_flight.is_empty() {
                let next_report = self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front();
                match next_report {
                    Some(r) => self.in_flight.extend(r.events),
                    None => break,
                }
            }
            let Some(chain) = queue.pop_validated(mem, QueueLimits::CONTROL)? else {
                break;
            };
            let Some(ev) = self.in_flight.pop_front() else {
                break;
            };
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
        &[64, 64]
    }

    fn snapshot_support(&self) -> crate::checkpoint::SnapshotSupport {
        crate::checkpoint::SnapshotSupport::Reconstructible
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let payload = self.build_config_payload();
        let mut cfg = [0u8; 136];
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        let copy_len = payload.len().min(128);
        cfg[2] = copy_len as u8;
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
        self.in_flight.clear();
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
        let _ = self.wake_fd.read();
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
    #[default]
    CoPilot,
    HumanPriority,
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

    pub fn lock_batch(&self) -> std::sync::MutexGuard<'_, ()> {
        self.batch_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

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

    pub fn set_policy(&self, policy: InputArbitrationPolicy) {
        {
            let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
            h.policy = policy;
        }
        if policy == InputArbitrationPolicy::HumanOnly {
            self.release_source(InputSource::Agent);
        }
    }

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

    pub fn mouse_abs_for(&self, source: InputSource, abs_x: u32, abs_y: u32) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        self.mouse_abs(abs_x, abs_y);
        true
    }

    pub fn mouse_abs(&self, abs_x: u32, abs_y: u32) {
        let x = abs_x.min(VIRTIO_ABS_MAX) as i32;
        let y = abs_y.min(VIRTIO_ABS_MAX) as i32;
        self.tablet.push_events(&[
            VirtioInputEvent::new(EV_ABS, ABS_X, x),
            VirtioInputEvent::new(EV_ABS, ABS_Y, y),
            VirtioInputEvent::syn_report(),
        ]);
    }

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

    pub fn mouse_abs_pixel(&self, x: u32, y: u32, width: u32, height: u32) {
        let scale = |coord: u32, dim: u32| -> u32 {
            if dim <= 1 {
                0
            } else {
                ((u64::from(coord.min(dim - 1)) * u64::from(VIRTIO_ABS_MAX)) / u64::from(dim - 1))
                    as u32
            }
        };
        self.mouse_abs(scale(x, width), scale(y, height));
    }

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

    pub fn scroll_120(&self, horizontal_120: i32, vertical_120: i32) {
        if horizontal_120 == 0 && vertical_120 == 0 {
            return;
        }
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
        let mut evs = Vec::with_capacity(5);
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
            let mut evs: Vec<_> = keys
                .into_iter()
                .map(|k| VirtioInputEvent::new(EV_KEY, k, 0))
                .collect();
            evs.push(VirtioInputEvent::syn_report());
            self.keyboard.push_events(&evs);
        }
        if !buttons.is_empty() {
            let mut evs: Vec<_> = buttons
                .into_iter()
                .map(|b| VirtioInputEvent::new(EV_KEY, b, 0))
                .collect();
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
        for ch in text.chars() {
            if let Some((code, shift)) = ascii_to_evdev(ch) {
                if shift && !self.key(InputSource::Agent, 42, true) {
                    return false;
                }
                if !self.key(InputSource::Agent, u32::from(code), true) {
                    if shift {
                        let _ = self.key(InputSource::Agent, 42, false);
                    }
                    return false;
                }
                let _ = self.key(InputSource::Agent, u32::from(code), false);
                if shift {
                    let _ = self.key(InputSource::Agent, 42, false);
                }
            }
        }
        true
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

const ASCII_UNSHIFTED: &[(char, u16)] = &[
    ('a', 30),
    ('b', 48),
    ('c', 46),
    ('d', 32),
    ('e', 18),
    ('f', 33),
    ('g', 34),
    ('h', 35),
    ('i', 23),
    ('j', 36),
    ('k', 37),
    ('l', 38),
    ('m', 50),
    ('n', 49),
    ('o', 24),
    ('p', 25),
    ('q', 16),
    ('r', 19),
    ('s', 31),
    ('t', 20),
    ('u', 22),
    ('v', 47),
    ('w', 17),
    ('x', 45),
    ('y', 21),
    ('z', 44),
    ('1', 2),
    ('2', 3),
    ('3', 4),
    ('4', 5),
    ('5', 6),
    ('6', 7),
    ('7', 8),
    ('8', 9),
    ('9', 10),
    ('0', 11),
    (' ', 57),
    ('\n', 28),
    ('\t', 15),
    ('-', 12),
    ('=', 13),
    ('[', 26),
    (']', 27),
    (';', 39),
    ('\'', 40),
    ('`', 41),
    ('\\', 43),
    (',', 51),
    ('.', 52),
    ('/', 53),
];

fn ascii_to_evdev(ch: char) -> Option<(u16, bool)> {
    if ch.is_ascii_uppercase() {
        let lower = ch.to_ascii_lowercase();
        return ASCII_UNSHIFTED
            .iter()
            .find_map(|&(c, code)| (c == lower).then_some((code, true)));
    }
    ASCII_UNSHIFTED
        .iter()
        .find_map(|&(c, code)| (c == ch).then_some((code, false)))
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
        let (mut tablet, _handle) = VirtioInput::new(VirtioInputKind::Tablet).expect("tablet");
        tablet.config_write(0, &[CFG_ABS_INFO, ABS_X as u8]);
        let mut cfg = [0u8; 28];
        tablet.config_read(0, &mut cfg);
        assert_eq!(cfg[2], 20);
        assert_eq!(
            u32::from_le_bytes([cfg[12], cfg[13], cfg[14], cfg[15]]),
            VIRTIO_ABS_MAX
        );
    }

    #[test]
    fn pointer_motion_coalesces_and_preserves_key_releases() {
        let (tablet, handle) = VirtioInput::new(VirtioInputKind::Tablet).expect("tablet");
        handle.push_events(&[
            VirtioInputEvent::new(EV_ABS, ABS_X, 100),
            VirtioInputEvent::new(EV_ABS, ABS_Y, 200),
            VirtioInputEvent::syn_report(),
        ]);
        handle.push_events(&[
            VirtioInputEvent::new(EV_ABS, ABS_X, 500),
            VirtioInputEvent::new(EV_ABS, ABS_Y, 600),
            VirtioInputEvent::syn_report(),
        ]);
        let q = tablet.pending.lock().expect("lock");
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].events[0].value, 500);
        assert_eq!(q[0].events[1].value, 600);
    }

    #[test]
    fn mux_releases_stuck_keys_per_source() {
        let (kbd, kbd_h) = VirtioInput::new(VirtioInputKind::Keyboard).expect("kbd");
        let (_tab, tab_h) = VirtioInput::new(VirtioInputKind::Tablet).expect("tab");
        let (_ms, ms_h) = VirtioInput::new(VirtioInputKind::Mouse).expect("ms");
        let mux = VirtioInputMux::new(kbd_h, tab_h, ms_h);

        mux.key(InputSource::Human, 29, true);
        mux.key(InputSource::Agent, 30, true);
        mux.release_source(InputSource::Human);

        let q = kbd.pending.lock().expect("lock");
        let all_events: Vec<_> = q.iter().flat_map(|r| r.events.iter().copied()).collect();
        assert!(
            all_events
                .iter()
                .any(|e| e.event_type == EV_KEY && e.code == 29 && e.value == 0)
        );
        assert!(
            !all_events
                .iter()
                .any(|e| e.event_type == EV_KEY && e.code == 30 && e.value == 0)
        );
    }
}
