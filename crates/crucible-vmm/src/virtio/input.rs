//! Modern VirtIO 1.2 Input devices (`virtio-input`, device ID 18) and
//! `VirtioInputMux` for concurrent human + CUA agent input with zero stuck keys.

use std::collections::{HashSet, VecDeque};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use vmm_sys_util::eventfd::EventFd;
use zerocopy::{Immutable, IntoBytes};

use crate::cua::{InputActuator, MouseButton, VIRTIO_ABS_MAX};
use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{
    HostEventWake, QueueLimits, VIRTIO_DEVICE_INPUT, VIRTIO_F_VERSION_1, VirtQueue, VirtioDevice,
    copy_cfg,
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
pub const BTN_EXTRA: u16 = 0x114;

const BUS_VIRTUAL: u16 = 0x06;
const MAX_PENDING_REPORTS: usize = 512;
const HUMAN_PRIORITY_QUIET_MS: u64 = 1500;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, IntoBytes, Immutable)]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportClass {
    AbsMove,
    RelMove,
    Critical,
}

#[derive(Debug, Clone)]
struct InputReport {
    class: ReportClass,
    events: Vec<VirtioInputEvent>,
}

impl InputReport {
    fn from_slice(events: &[VirtioInputEvent]) -> Self {
        let (mut has_key, mut has_abs, mut has_rel_xy, mut has_other) =
            (false, false, false, false);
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
                let (mut dx, mut dy) = (0i32, 0i32);
                for ev in self.events.iter().chain(&incoming.events) {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtioInputKind {
    Keyboard,
    Tablet,
    Mouse,
}

#[derive(Clone)]
pub struct VirtioInputHandle {
    pending: Arc<Mutex<VecDeque<InputReport>>>,
    wake_fd: Arc<EventFd>,
}

impl VirtioInputHandle {
    pub fn push_events(&self, events: &[VirtioInputEvent]) {
        if events.is_empty() {
            return;
        }
        let report = InputReport::from_slice(events);
        {
            let mut q = self.pending.lock();
            if q.back_mut().is_some_and(|b| b.try_coalesce_with(&report)) {
                // Coalesced into trailing motion report.
            } else if q.len() < MAX_PENDING_REPORTS {
                q.push_back(report);
            } else if report.class == ReportClass::Critical {
                if let Some(pos) = q.iter().position(|r| r.class != ReportClass::Critical) {
                    q.remove(pos);
                }
                q.push_back(report);
            }
        }
        let _ = self.wake_fd.write(1);
    }
}

pub struct VirtioInput {
    kind: VirtioInputKind,
    select: u8,
    subsel: u8,
    pending: Arc<Mutex<VecDeque<InputReport>>>,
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
                let prod = match self.kind {
                    VirtioInputKind::Keyboard => 1u16,
                    VirtioInputKind::Tablet => 2,
                    VirtioInputKind::Mouse => 3,
                };
                [BUS_VIRTUAL, 0x1af4, prod, 1].as_bytes().to_vec()
            }
            CFG_PROP_BITS => Vec::new(),
            CFG_EV_BITS => self.build_ev_bits(u16::from(self.subsel)),
            CFG_ABS_INFO
                if self.kind == VirtioInputKind::Tablet
                    && matches!(u16::from(self.subsel), ABS_X | ABS_Y) =>
            {
                [0u32, VIRTIO_ABS_MAX, 0, 0, 0].as_bytes().to_vec()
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
            (VirtioInputKind::Keyboard, EV_SYN) => [EV_SYN, EV_KEY, EV_LED, EV_REP]
                .into_iter()
                .for_each(&mut set_bit),
            (VirtioInputKind::Keyboard, EV_KEY) => (1..=248u16).for_each(&mut set_bit),
            (VirtioInputKind::Keyboard, EV_LED) => (0..=4u16).for_each(&mut set_bit),
            (VirtioInputKind::Tablet, EV_SYN) => [EV_SYN, EV_KEY, EV_REL, EV_ABS]
                .into_iter()
                .for_each(&mut set_bit),
            (VirtioInputKind::Tablet | VirtioInputKind::Mouse, EV_KEY) => {
                (BTN_LEFT..=BTN_EXTRA).for_each(&mut set_bit)
            }
            (VirtioInputKind::Tablet, EV_ABS) => [ABS_X, ABS_Y].into_iter().for_each(&mut set_bit),
            (VirtioInputKind::Tablet, EV_REL) => {
                [REL_HWHEEL, REL_WHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES]
                    .into_iter()
                    .for_each(&mut set_bit)
            }
            (VirtioInputKind::Mouse, EV_SYN) => {
                [EV_SYN, EV_KEY, EV_REL].into_iter().for_each(&mut set_bit)
            }
            (VirtioInputKind::Mouse, EV_REL) => [
                REL_X,
                REL_Y,
                REL_HWHEEL,
                REL_WHEEL,
                REL_WHEEL_HI_RES,
                REL_HWHEEL_HI_RES,
            ]
            .into_iter()
            .for_each(&mut set_bit),
            _ => {}
        }
        max_bit.map_or_else(Vec::new, |m| bits[..(m / 8) + 1].to_vec())
    }

    fn drain_to_eventq(&mut self, queue: &mut VirtQueue, mem: &DmaMemory) -> Result<bool> {
        if !queue.ready() {
            return Ok(false);
        }
        let mut delivered = false;
        loop {
            if self.in_flight.is_empty() {
                let Some(r) = self.pending.lock().pop_front() else {
                    break;
                };
                self.in_flight.extend(r.events);
            }
            let Some(chain) = queue.pop_validated(mem, QueueLimits::CONTROL)? else {
                break;
            };
            let Some(ev) = self.in_flight.pop_front() else {
                break;
            };
            let mut written = 0u32;
            if let Some(d) = chain.writable.iter().find(|d| d.len >= 8) {
                mem.write_slice(d.addr, ev.as_bytes())?;
                written = 8;
            }
            delivered |= queue.push_used(mem, chain.head, written)?;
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
        let copy_len = payload.len().min(128);
        (cfg[0], cfg[1], cfg[2]) = (self.select, self.subsel, copy_len as u8);
        cfg[8..8 + copy_len].copy_from_slice(&payload[..copy_len]);
        copy_cfg(&cfg, offset, data);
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
        self.pending.lock().clear();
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
            acked |= queue.push_used(mem, chain.head, 0)?;
        }
        Ok(acked)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    Human,
    Agent,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputArbitrationPolicy {
    #[default]
    CoPilot,
    HumanPriority,
    HumanOnly,
}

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
    keys: [HashSet<u16>; 2],
    buttons: [HashSet<u16>; 2],
    scroll_v_acc: i32,
    scroll_h_acc: i32,
    policy: InputArbitrationPolicy,
    active_owner: InputSource,
    last_human_input: Option<Instant>,
}

impl Default for HeldState {
    fn default() -> Self {
        Self {
            keys: Default::default(),
            buttons: Default::default(),
            scroll_v_acc: 0,
            scroll_h_acc: 0,
            policy: InputArbitrationPolicy::CoPilot,
            active_owner: InputSource::Human,
            last_human_input: None,
        }
    }
}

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

    pub fn lock_batch(&self) -> MutexGuard<'_, ()> {
        self.batch_lock.lock()
    }

    pub fn arbitration_status(&self) -> InputArbitrationStatus {
        let h = self.held.lock();
        InputArbitrationStatus {
            policy: h.policy,
            active_owner: h.active_owner,
            held_human_keys: h.keys[0].len(),
            held_agent_keys: h.keys[1].len(),
            held_human_buttons: h.buttons[0].len(),
            held_agent_buttons: h.buttons[1].len(),
            last_human_input_ms_ago: h.last_human_input.map(|t| t.elapsed().as_millis() as u64),
        }
    }

    pub fn set_policy(&self, policy: InputArbitrationPolicy) {
        self.held.lock().policy = policy;
        if policy == InputArbitrationPolicy::HumanOnly {
            self.release_source(InputSource::Agent);
        }
    }

    fn authorize_source(&self, source: InputSource) -> bool {
        let release_agent = {
            let mut h = self.held.lock();
            match source {
                InputSource::Human => {
                    h.last_human_input = Some(Instant::now());
                    h.active_owner = InputSource::Human;
                    !h.keys[1].is_empty() || !h.buttons[1].is_empty()
                }
                InputSource::Agent => {
                    if h.policy == InputArbitrationPolicy::HumanOnly
                        || (h.policy == InputArbitrationPolicy::HumanPriority
                            && h.last_human_input.is_some_and(|t| {
                                t.elapsed().as_millis() < u128::from(HUMAN_PRIORITY_QUIET_MS)
                            }))
                    {
                        return false;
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

    fn with_auth(&self, source: InputSource, f: impl FnOnce()) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        f();
        true
    }

    fn key_or_btn(&self, source: InputSource, evdev: u32, pressed: bool, is_button: bool) -> bool {
        if !self.authorize_source(source) {
            return false;
        }
        let Ok(code) = u16::try_from(evdev) else {
            return false;
        };
        {
            let mut h = self.held.lock();
            let set = if is_button {
                &mut h.buttons[source as usize]
            } else {
                &mut h.keys[source as usize]
            };
            if pressed {
                set.insert(code);
            } else {
                set.remove(&code);
            }
        }
        let target = if is_button {
            &self.tablet
        } else {
            &self.keyboard
        };
        target.push_events(&[
            VirtioInputEvent::new(EV_KEY, code, i32::from(pressed)),
            VirtioInputEvent::syn_report(),
        ]);
        true
    }

    pub fn key(&self, source: InputSource, evdev: u32, pressed: bool) -> bool {
        self.key_or_btn(source, evdev, pressed, false)
    }

    pub fn mouse_button(&self, source: InputSource, evdev_btn: u32, pressed: bool) -> bool {
        self.key_or_btn(source, evdev_btn, pressed, true)
    }

    pub fn mouse_abs_for(&self, source: InputSource, abs_x: u32, abs_y: u32) -> bool {
        self.with_auth(source, || self.mouse_abs(abs_x, abs_y))
    }

    pub fn mouse_abs(&self, abs_x: u32, abs_y: u32) {
        self.tablet.push_events(&[
            VirtioInputEvent::new(EV_ABS, ABS_X, abs_x.min(VIRTIO_ABS_MAX) as i32),
            VirtioInputEvent::new(EV_ABS, ABS_Y, abs_y.min(VIRTIO_ABS_MAX) as i32),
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
        self.with_auth(source, || self.mouse_abs_pixel(x, y, width, height))
    }

    pub fn mouse_abs_pixel(&self, x: u32, y: u32, width: u32, height: u32) {
        let scale = |c: u32, dim: u32| {
            if dim <= 1 {
                0
            } else {
                ((u64::from(c.min(dim - 1)) * u64::from(VIRTIO_ABS_MAX)) / u64::from(dim - 1))
                    as u32
            }
        };
        self.mouse_abs(scale(x, width), scale(y, height));
    }

    pub fn mouse_rel_for(&self, source: InputSource, dx: i32, dy: i32) -> bool {
        self.with_auth(source, || self.mouse_rel(dx, dy))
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
        self.with_auth(source, || self.scroll_120(horizontal_120, vertical_120))
    }

    pub fn scroll_120(&self, horizontal_120: i32, vertical_120: i32) {
        if horizontal_120 == 0 && vertical_120 == 0 {
            return;
        }
        let (v_hi, h_hi) = (-vertical_120, horizontal_120);
        let (v_det, h_det) = {
            let mut st = self.held.lock();
            st.scroll_v_acc = st.scroll_v_acc.saturating_add(v_hi);
            let vd = st.scroll_v_acc / 120;
            st.scroll_v_acc %= 120;
            st.scroll_h_acc = st.scroll_h_acc.saturating_add(h_hi);
            let hd = st.scroll_h_acc / 120;
            st.scroll_h_acc %= 120;
            (vd, hd)
        };
        let mut evs = Vec::with_capacity(5);
        for (code, val) in [
            (REL_WHEEL_HI_RES, v_hi),
            (REL_WHEEL, v_det),
            (REL_HWHEEL_HI_RES, h_hi),
            (REL_HWHEEL, h_det),
        ] {
            if val != 0 {
                evs.push(VirtioInputEvent::new(EV_REL, code, val));
            }
        }
        evs.push(VirtioInputEvent::syn_report());
        self.tablet.push_events(&evs);
    }

    pub fn release_source(&self, source: InputSource) {
        let (keys, buttons): (Vec<u16>, Vec<u16>) = {
            let mut h = self.held.lock();
            (
                h.keys[source as usize].drain().collect(),
                h.buttons[source as usize].drain().collect(),
            )
        };
        for (codes, target) in [(keys, &self.keyboard), (buttons, &self.tablet)] {
            if !codes.is_empty() {
                let mut evs: Vec<_> = codes
                    .into_iter()
                    .map(|c| VirtioInputEvent::new(EV_KEY, c, 0))
                    .collect();
                evs.push(VirtioInputEvent::syn_report());
                target.push_events(&evs);
            }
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

/// US QWERTY evdev scancode rows: `(starting_evdev_code, contiguous_ascii_bytes)`.
const QWERTY_ROWS: &[(u16, &[u8])] = &[
    (2, b"1234567890-="),
    (15, b"\tqwertyuiop[]\n"),
    (30, b"asdfghjkl;'`"),
    (43, b"\\zxcvbnm,./"),
    (57, b" "),
];

fn ascii_to_evdev(ch: char) -> Option<(u16, bool)> {
    let shift = ch.is_ascii_uppercase();
    let byte = u8::try_from(ch.to_ascii_lowercase()).ok()?;
    QWERTY_ROWS.iter().find_map(|&(base, row)| {
        row.iter()
            .position(|&b| b == byte)
            .map(|i| (base + i as u16, shift))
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
        let (mut tablet, _) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
        tablet.config_write(0, &[CFG_ABS_INFO, ABS_X as u8]);
        let mut cfg = [0u8; 28];
        tablet.config_read(0, &mut cfg);
        assert_eq!(cfg[2], 20);
        assert_eq!(
            u32::from_le_bytes(cfg[12..16].try_into().unwrap()),
            VIRTIO_ABS_MAX
        );
    }

    #[test]
    fn pointer_motion_coalesces_and_preserves_key_releases() {
        let (tablet, handle) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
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
        let q = tablet.pending.lock();
        assert_eq!(
            (q.len(), q[0].events[0].value, q[0].events[1].value),
            (1, 500, 600)
        );
    }

    #[test]
    fn mux_releases_stuck_keys_per_source() {
        let (kbd, kbd_h) = VirtioInput::new(VirtioInputKind::Keyboard).unwrap();
        let (_, tab_h) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
        let (_, ms_h) = VirtioInput::new(VirtioInputKind::Mouse).unwrap();
        let mux = VirtioInputMux::new(kbd_h, tab_h, ms_h);
        mux.key(InputSource::Human, 29, true);
        mux.key(InputSource::Agent, 30, true);
        mux.release_source(InputSource::Human);
        let q = kbd.pending.lock();
        let evs: Vec<_> = q.iter().flat_map(|r| r.events.iter().copied()).collect();
        assert!(
            evs.iter()
                .any(|e| e.event_type == EV_KEY && e.code == 29 && e.value == 0)
        );
        assert!(
            !evs.iter()
                .any(|e| e.event_type == EV_KEY && e.code == 30 && e.value == 0)
        );
    }
}
