//! Unified modern VirtIO 1.2 PCIe transport (`PciEndpoint`) supporting both
//! in-process [`VirtioDevice`]s and out-of-process / in-kernel [`VhostBackend`]s.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::checkpoint::SnapshotSupport;
use crate::error::Result;
use crate::kvm::IrqRouter;
use crate::memory::GuestMemory;
use crate::pci::{PciDeviceSnapshot, PciEndpoint, PciFunction};
use crate::virtio::interrupt::{InterruptController, InterruptSnapshot, MSIX_MAX_VECTORS};
use crate::virtio::queue::VirtQueueSnapshot;
use crate::virtio::vhost::VhostBackend;
use crate::virtio::{VIRTIO_F_VERSION_1, VirtQueue, VirtioDevice};

pub const VIRTIO_PCI_BAR_INDEX: usize = 0;
pub const VIRTIO_PCI_BAR_SIZE: u64 = 0x10000;

pub(crate) const COMMON_CFG_OFFSET: u32 = 0x0000;
pub(crate) const COMMON_CFG_LEN: u32 = 0x1000;
pub(crate) const NOTIFY_CFG_OFFSET: u32 = 0x1000;
pub(crate) const NOTIFY_CFG_LEN: u32 = 0x1000;
pub(crate) const NOTIFY_OFF_MULTIPLIER: u32 = 4;
pub(crate) const ISR_CFG_OFFSET: u32 = 0x2000;
pub(crate) const ISR_CFG_LEN: u32 = 0x1000;
pub(crate) const DEVICE_CFG_OFFSET: u32 = 0x3000;
pub(crate) const DEVICE_CFG_LEN: u32 = 0x1000;
pub(crate) const MSIX_TABLE_OFFSET: u32 = 0x4000;
pub(crate) const MSIX_PBA_OFFSET: u32 = 0x5000;

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;
const VIRTIO_PCI_CAP_SHARED_MEMORY_CFG: u8 = 8;

const VIRTIO_STATUS_DRIVER_OK: u8 = 0x04;
const VIRTIO_STATUS_FEATURES_OK: u8 = 0x08;
const VIRTIO_STATUS_DEVICE_NEEDS_RESET: u8 = 0x40;

const EPOLL_TOKEN_STOP: u64 = u64::MAX;
const EPOLL_TOKEN_HOST_EVENT: u64 = u64::MAX - 1;
const EPOLL_TOKEN_EXTRA_POLL: u64 = u64::MAX - 2;
const EPOLL_TOKEN_RELAY_BASE: u64 = 1 << 32;

enum VirtioBackend {
    Local(Box<dyn VirtioDevice>),
    Vhost(VhostBackend),
}

impl VirtioBackend {
    fn features(&self) -> u64 {
        match self {
            Self::Local(d) => d.features(),
            Self::Vhost(v) => v.features(),
        }
    }
    fn config_read(&self, offset: u64, data: &mut [u8]) {
        match self {
            Self::Local(d) => d.config_read(offset, data),
            Self::Vhost(v) => v.config_read(offset, data),
        }
    }
    fn config_write(&mut self, offset: u64, data: &[u8]) {
        match self {
            Self::Local(d) => d.config_write(offset, data),
            Self::Vhost(v) => v.config_write(offset, data),
        }
    }
}

#[derive(Default, Clone)]
struct CommonCfgRegs {
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    device_status: u8,
    config_generation: u8,
}

#[derive(Clone)]
pub struct VirtioTransportSnapshot {
    regs: CommonCfgRegs,
    queues: Vec<VirtQueueSnapshot>,
    intr: InterruptSnapshot,
}

struct TransportState {
    backend: VirtioBackend,
    queues: Vec<VirtQueue>,
    intr: InterruptController,
    regs: CommonCfgRegs,
    quiesced: bool,
}

impl TransportState {
    fn features_locked(&self) -> bool {
        (self.regs.device_status & VIRTIO_STATUS_FEATURES_OK) != 0
    }
    fn driver_ok(&self) -> bool {
        (self.regs.device_status & VIRTIO_STATUS_DRIVER_OK) != 0
    }
    fn negotiated_features(&self) -> u64 {
        self.regs.driver_features & self.backend.features()
    }
}

struct RegisteredIoevent {
    mmio_addr: u64,
    evt: EventFd,
}

struct QueueWorker {
    epoll: Arc<Epoll>,
    stop_evt: EventFd,
    relay_fds: Arc<Mutex<Vec<(usize, EventFd)>>>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for QueueWorker {
    fn drop(&mut self) {
        let _ = self.stop_evt.write(1);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub struct VirtioPciDevice {
    func: PciFunction,
    msix_cap_offset: u8,
    bar0_base: Arc<AtomicU64>,
    shm_bar: Option<(usize, Arc<AtomicU64>)>,
    state: Arc<Mutex<TransportState>>,
    quiesce_cv: Arc<Condvar>,
    ioevents: Arc<Mutex<Vec<Option<RegisteredIoevent>>>>,
    last_mem: Option<Arc<GuestMemory>>,
    irqs: Option<Arc<IrqRouter>>,
    worker: Option<QueueWorker>,
}

impl Drop for VirtioPciDevice {
    fn drop(&mut self) {
        self.resume();
        self.unregister_all_ioevents();
        self.worker = None;
        if let VirtioBackend::Vhost(v) = &mut self.state.lock().backend {
            v.deactivate(self.irqs.as_ref());
        }
    }
}

impl VirtioPciDevice {
    pub fn new(
        slot: u8,
        bar_base: u64,
        irq: u32,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
    ) -> Self {
        let (virtio_id, sizes) = (device.device_id() as u16, device.queue_max_sizes().to_vec());
        Self::build(
            slot,
            bar_base,
            irq,
            class,
            subclass,
            virtio_id,
            &sizes,
            VirtioBackend::Local(device),
        )
    }

    pub fn new_vhost(slot: u8, bar_base: u64, irq: u32, backend: VhostBackend) -> Self {
        let (virtio_id, (class, subclass), sizes) = (
            backend.device_id() as u16,
            backend.pci_class(),
            backend.queue_max_sizes().to_vec(),
        );
        Self::build(
            slot,
            bar_base,
            irq,
            class,
            subclass,
            virtio_id,
            &sizes,
            VirtioBackend::Vhost(backend),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal unified VirtIO PCIe endpoint constructor"
    )]
    fn build(
        slot: u8,
        bar_base: u64,
        irq: u32,
        class: u8,
        subclass: u8,
        virtio_id: u16,
        queue_sizes: &[u16],
        backend: VirtioBackend,
    ) -> Self {
        let (func, msix_cap_offset) =
            init_virtio_pci_function(slot, bar_base, irq, class, subclass, virtio_id);
        let queues: Vec<VirtQueue> = queue_sizes.iter().map(|&m| VirtQueue::new(m)).collect();
        let nq = queues.len();
        Self {
            func,
            msix_cap_offset,
            bar0_base: Arc::new(AtomicU64::new(bar_base)),
            shm_bar: None,
            state: Arc::new(Mutex::new(TransportState {
                backend,
                queues,
                intr: InterruptController::new(irq, nq),
                regs: CommonCfgRegs::default(),
                quiesced: false,
            })),
            quiesce_cv: Arc::new(Condvar::new()),
            ioevents: Arc::new(Mutex::new(
                std::iter::repeat_with(|| None).take(nq).collect(),
            )),
            last_mem: None,
            irqs: None,
            worker: None,
        }
    }

    pub fn with_shm_bar(
        mut self,
        bar_idx: usize,
        shmid: u8,
        base_gpa: u64,
        size: u64,
        gpa_tracker: Arc<AtomicU64>,
    ) -> Self {
        self.func.set_bar64_prefetchable(bar_idx, base_gpa, size);
        gpa_tracker.store(base_gpa, Ordering::Release);
        self.func
            .add_capability(&build_virtio_shm_cap(bar_idx as u8, shmid, 0, size));
        self.shm_bar = Some((bar_idx, gpa_tracker));
        self
    }

    pub fn bar0_tracker(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.bar0_base)
    }

    fn ensure_worker(&mut self, mem: &Arc<GuestMemory>, irqs: &Arc<IrqRouter>) -> bool {
        if self.worker.is_some() {
            return true;
        }
        let (Ok(epoll), Ok(stop_evt)) = (Epoll::new(), EventFd::new(libc::EFD_NONBLOCK)) else {
            return false;
        };
        let epoll = Arc::new(epoll);
        if !epoll_add(&epoll, stop_evt.as_raw_fd(), EPOLL_TOKEN_STOP) {
            return false;
        }
        let (host_wake_fd, extra_poll_fds) = match &self.state.lock().backend {
            VirtioBackend::Local(d) => (d.host_wake_fd(), d.extra_poll_fds()),
            VirtioBackend::Vhost(_) => (None, Vec::new()),
        };
        if let Some(hfd) = host_wake_fd {
            epoll_add(&epoll, hfd, EPOLL_TOKEN_HOST_EVENT);
        }
        for efd in extra_poll_fds {
            epoll_add(&epoll, efd, EPOLL_TOKEN_EXTRA_POLL);
        }

        let (ep_bg, state, quiesce_cv, ioevents_ref, irqs_clone) = (
            Arc::clone(&epoll),
            Arc::clone(&self.state),
            Arc::clone(&self.quiesce_cv),
            Arc::clone(&self.ioevents),
            Arc::clone(irqs),
        );
        let relay_fds = Arc::new(Mutex::new(Vec::<(usize, EventFd)>::new()));
        let relay_ref = Arc::clone(&relay_fds);
        let dma = mem.dma_view();
        let handle = thread::Builder::new()
            .name(format!("virtio-slot-{}", self.func.device))
            .spawn(move || {
                let mut events = [EpollEvent::new(EventSet::empty(), 0); 16];
                loop {
                    let n = match ep_bg.wait(-1, &mut events) {
                        Ok(n) => n,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    for ev in &events[..n] {
                        let tok = ev.data();
                        if tok == EPOLL_TOKEN_STOP {
                            return;
                        }
                        if (EPOLL_TOKEN_RELAY_BASE..EPOLL_TOKEN_EXTRA_POLL).contains(&tok) {
                            let qidx = (tok - EPOLL_TOKEN_RELAY_BASE) as usize;
                            let drained = relay_ref
                                .lock()
                                .iter()
                                .find(|(q, _)| *q == qidx)
                                .is_some_and(|(_, fd)| {
                                    let _ = fd.read();
                                    true
                                });
                            if drained {
                                state.lock().intr.signal_queue(qidx, Some(&irqs_clone));
                            }
                            continue;
                        }
                        let mut st = state.lock();
                        while st.quiesced {
                            quiesce_cv.wait(&mut st);
                        }
                        if tok == EPOLL_TOKEN_HOST_EVENT || tok == EPOLL_TOKEN_EXTRA_POLL {
                            let TransportState {
                                backend, queues, ..
                            } = &mut *st;
                            let VirtioBackend::Local(d) = backend else {
                                continue;
                            };
                            let wake = d.poll_host_events(queues, &dma).unwrap_or_default();
                            if wake.config_changed {
                                st.regs.config_generation =
                                    st.regs.config_generation.wrapping_add(1);
                                st.intr.signal_config(Some(&irqs_clone));
                            }
                            for qidx in 0..8 {
                                if (wake.queue_irqs & (1 << qidx)) != 0 {
                                    st.intr.signal_queue(qidx, Some(&irqs_clone));
                                }
                            }
                        } else {
                            let qidx = tok as usize;
                            let active = ioevents_ref
                                .lock()
                                .get(qidx)
                                .and_then(Option::as_ref)
                                .is_some_and(|reg| {
                                    let _ = reg.evt.read();
                                    true
                                });
                            if !active {
                                continue;
                            }
                            let TransportState {
                                backend, queues, ..
                            } = &mut *st;
                            let raised = match backend {
                                VirtioBackend::Local(d) => queues
                                    .get_mut(qidx)
                                    .and_then(|q| d.process_queue(qidx, q, &dma).ok())
                                    .unwrap_or(false),
                                VirtioBackend::Vhost(_) => false,
                            };
                            if raised {
                                st.intr.signal_queue(qidx, Some(&irqs_clone));
                            }
                        }
                    }
                }
            })
            .ok();

        self.worker = Some(QueueWorker {
            epoll,
            stop_evt,
            relay_fds,
            handle,
        });
        true
    }

    fn register_local_ioevent(
        &mut self,
        qidx: usize,
        mem: &Arc<GuestMemory>,
        irqs: &Arc<IrqRouter>,
    ) {
        if self.ioevents.lock().get(qidx).is_none_or(Option::is_some) {
            return;
        }
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 || !self.ensure_worker(mem, irqs) {
            return;
        }
        let Ok(evt) = EventFd::new(libc::EFD_NONBLOCK) else {
            return;
        };
        let mmio_addr = bar_base
            + u64::from(NOTIFY_CFG_OFFSET)
            + (qidx as u64) * u64::from(NOTIFY_OFF_MULTIPLIER);
        if irqs.register_ioeventfd(&evt, mmio_addr).is_err() {
            return;
        }
        if let Some(worker) = &self.worker
            && !epoll_add(&worker.epoll, evt.as_raw_fd(), qidx as u64)
        {
            let _ = irqs.unregister_ioeventfd(&evt, mmio_addr);
            return;
        }
        self.irqs = Some(Arc::clone(irqs));
        if let Some(slot) = self.ioevents.lock().get_mut(qidx) {
            *slot = Some(RegisteredIoevent { mmio_addr, evt });
        }
    }

    fn register_all_ready_local_ioevents(&mut self, mem: &Arc<GuestMemory>, irqs: &Arc<IrqRouter>) {
        let ready: Vec<usize> = {
            let st = self.state.lock();
            if !matches!(st.backend, VirtioBackend::Local(_)) {
                return;
            }
            st.queues
                .iter()
                .enumerate()
                .filter_map(|(i, q)| q.ready().then_some(i))
                .collect()
        };
        for qidx in ready {
            self.register_local_ioevent(qidx, mem, irqs);
        }
    }

    fn unregister_all_ioevents(&mut self) {
        for slot in self.ioevents.lock().iter_mut() {
            if let Some(reg) = slot.take() {
                if let Some(worker) = &self.worker {
                    let _ = worker.epoll.ctl(
                        ControlOperation::Delete,
                        reg.evt.as_raw_fd(),
                        EpollEvent::new(EventSet::empty(), 0),
                    );
                }
                if let Some(irqs) = &self.irqs {
                    let _ = irqs.unregister_ioeventfd(&reg.evt, reg.mmio_addr);
                }
            }
        }
    }

    fn activate_vhost_if_applicable(&mut self, mem: &Arc<GuestMemory>, irqs: &Arc<IrqRouter>) {
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        let dma = mem.dma_view();
        let relays = {
            let mut st = self.state.lock();
            let negotiated = st.negotiated_features();
            let TransportState {
                backend,
                queues,
                intr,
                regs,
                ..
            } = &mut *st;
            let VirtioBackend::Vhost(vhost) = backend else {
                return;
            };
            if vhost.is_activated() {
                return;
            }
            match vhost.activate(queues, &dma, negotiated, bar_base, irqs, intr) {
                Ok(relays) => relays,
                Err(err) => {
                    eprintln!(
                        "[virtio-pci] slot={} vhost activate failed: {err}",
                        self.func.device
                    );
                    regs.device_status |= VIRTIO_STATUS_DEVICE_NEEDS_RESET;
                    return;
                }
            }
        };
        self.irqs = Some(Arc::clone(irqs));
        if !relays.is_empty()
            && self.ensure_worker(mem, irqs)
            && let Some(worker) = &mut self.worker
        {
            let mut guard = worker.relay_fds.lock();
            for (qidx, fd) in relays {
                if epoll_add(
                    &worker.epoll,
                    fd.as_raw_fd(),
                    EPOLL_TOKEN_RELAY_BASE + qidx as u64,
                ) {
                    guard.push((qidx, fd));
                }
            }
        }
    }

    fn read_common_cfg(st: &TransportState, offset: u64, data: &mut [u8]) {
        let qidx = usize::from(st.regs.queue_select);
        let q = st.queues.get(qidx);
        let val: u64 = match offset {
            0x00 => u64::from(st.regs.device_feature_select),
            0x04 => match st.regs.device_feature_select {
                0 => st.backend.features() & 0xffff_ffff,
                1 => st.backend.features() >> 32,
                _ => 0,
            },
            0x08 => u64::from(st.regs.driver_feature_select),
            0x0c => match st.regs.driver_feature_select {
                0 => st.regs.driver_features & 0xffff_ffff,
                1 => st.regs.driver_features >> 32,
                _ => 0,
            },
            0x10 => u64::from(st.intr.msix_config_vector()),
            0x12 => st.queues.len() as u64,
            0x14 => u64::from(st.regs.device_status),
            0x15 => u64::from(st.regs.config_generation),
            0x16 => u64::from(st.regs.queue_select),
            0x18 => q.map_or(0, |q| u64::from(q.size())),
            0x1a => u64::from(st.intr.queue_msix_vector(qidx)),
            0x1c => q.map_or(0, |q| u64::from(q.ready())),
            0x1e => u64::from(st.regs.queue_select),
            0x20 => q.map_or(0, VirtQueue::desc_addr),
            0x24 => q.map_or(0, |q| q.desc_addr() >> 32),
            0x28 => q.map_or(0, VirtQueue::avail_addr),
            0x2c => q.map_or(0, |q| q.avail_addr() >> 32),
            0x30 => q.map_or(0, VirtQueue::used_addr),
            0x34 => q.map_or(0, |q| q.used_addr() >> 32),
            _ => 0,
        };
        let n = data.len().min(8);
        data[..n].copy_from_slice(&val.to_le_bytes()[..n]);
    }

    fn write_common_cfg(
        &mut self,
        offset: u64,
        data: &[u8],
        mem: &Arc<GuestMemory>,
        irqs: Option<&Arc<IrqRouter>>,
    ) {
        let mut buf = [0u8; 8];
        let n = data.len().min(8);
        buf[..n].copy_from_slice(&data[..n]);
        let val = u64::from_le_bytes(buf);
        let (mut activated_local_queue, mut became_driver_ok, mut did_reset) = (None, false, false);
        let is_vhost;
        {
            let mut st = self.state.lock();
            if let Some(r) = irqs {
                st.intr.attach_router(r);
            }
            is_vhost = matches!(st.backend, VirtioBackend::Vhost(_));
            let qidx = usize::from(st.regs.queue_select);
            match offset {
                0x00 => st.regs.device_feature_select = val as u32,
                0x08 => st.regs.driver_feature_select = val as u32,
                0x0c if !st.features_locked() && st.regs.driver_feature_select <= 1 => {
                    st.regs.driver_features = merge_u64_half(
                        st.regs.driver_features,
                        val,
                        st.regs.driver_feature_select == 1,
                        false,
                    );
                }
                0x10 => st.intr.set_msix_config_vector(val as u16),
                0x14 => {
                    let mut next = val as u8;
                    if next == 0 {
                        st.regs.device_status = 0;
                        st.regs.driver_features = 0;
                        st.regs.config_generation = 0;
                        st.intr.reset();
                        for q in &mut st.queues {
                            q.reset();
                        }
                        match &mut st.backend {
                            VirtioBackend::Local(d) => d.reset(),
                            VirtioBackend::Vhost(v) => v.deactivate(irqs.or(self.irqs.as_ref())),
                        }
                        did_reset = true;
                    } else {
                        if (next & VIRTIO_STATUS_FEATURES_OK) != 0
                            && (st.regs.device_status & VIRTIO_STATUS_FEATURES_OK) == 0
                            && (st.negotiated_features() & VIRTIO_F_VERSION_1) == 0
                        {
                            next &= !VIRTIO_STATUS_FEATURES_OK;
                        }
                        let was_ok = st.driver_ok();
                        st.regs.device_status = next;
                        became_driver_ok = !was_ok && st.driver_ok();
                    }
                }
                0x16 => st.regs.queue_select = val as u16,
                0x18 if !st.driver_ok() => {
                    if let Some(q) = st.queues.get_mut(qidx)
                        && !q.ready()
                    {
                        q.set_size(val as u16);
                    }
                }
                0x1a => st.intr.set_queue_msix_vector(qidx, val as u16),
                0x1c => {
                    let negotiated = st.negotiated_features();
                    if (val as u16) != 0
                        && let Some(q) = st.queues.get_mut(qidx)
                        && !q.ready()
                    {
                        q.apply_features(negotiated);
                        q.set_ready(true);
                        if !is_vhost {
                            activated_local_queue = Some(qidx);
                        }
                    }
                }
                0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 if !st.driver_ok() => {
                    if let Some(q) = st.queues.get_mut(qidx)
                        && !q.ready()
                    {
                        let (hi, full) = ((offset & 4) != 0, data.len() == 8);
                        match offset & !4 {
                            0x20 => q.set_desc_addr(merge_u64_half(q.desc_addr(), val, hi, full)),
                            0x28 => q.set_avail_addr(merge_u64_half(q.avail_addr(), val, hi, full)),
                            0x30 => q.set_used_addr(merge_u64_half(q.used_addr(), val, hi, full)),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if did_reset {
            self.unregister_all_ioevents();
            if is_vhost {
                self.worker = None;
            }
        } else if let Some(irqs) = irqs {
            if let Some(qidx) = activated_local_queue {
                self.register_local_ioevent(qidx, mem, irqs);
            }
            if became_driver_ok {
                if is_vhost {
                    self.activate_vhost_if_applicable(mem, irqs);
                } else {
                    self.register_all_ready_local_ioevents(mem, irqs);
                }
            }
        }
    }
}

fn merge_u64_half(cur: u64, val: u64, hi: bool, full64: bool) -> u64 {
    if hi {
        (cur & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32)
    } else if full64 {
        val
    } else {
        (cur & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff)
    }
}

fn is_valid_bar(addr: u64) -> bool {
    addr != 0 && (addr & 0xffff_0000_0000) != 0xffff_0000_0000
}

impl PciEndpoint for VirtioPciDevice {
    fn bdf(&self) -> (u8, u8, u8) {
        (self.func.bus, self.func.device, self.func.function)
    }

    fn config_read(&self, offset: usize) -> u32 {
        self.func.read_u32(offset)
    }

    fn config_write(&mut self, offset: usize, val: u32) {
        let old_bar = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        self.func.write_u32(offset, val);
        let new_bar = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if old_bar != new_bar {
            let valid = is_valid_bar(new_bar);
            self.bar0_base
                .store(if valid { new_bar } else { 0 }, Ordering::Release);
            self.unregister_all_ioevents();
            let (is_vhost, driver_ok) = {
                let mut st = self.state.lock();
                let is_vhost = matches!(st.backend, VirtioBackend::Vhost(_));
                if let VirtioBackend::Vhost(v) = &mut st.backend {
                    v.deactivate(self.irqs.as_ref());
                }
                (is_vhost, st.driver_ok())
            };
            if is_vhost {
                self.worker = None;
            }
            if valid && let (Some(mem), Some(irqs)) = (self.last_mem.clone(), self.irqs.clone()) {
                if is_vhost && driver_ok {
                    self.activate_vhost_if_applicable(&mem, &irqs);
                } else if !is_vhost {
                    self.register_all_ready_local_ioevents(&mem, &irqs);
                }
            }
        }
        if let Some((shm_idx, tracker)) = &self.shm_bar {
            let shm_addr = self.func.bar64_addr(*shm_idx);
            if is_valid_bar(shm_addr) {
                tracker.store(shm_addr, Ordering::Release);
            }
        }
        let (enabled, func_masked) = self.func.msix_control(self.msix_cap_offset);
        let mut st = self.state.lock();
        if let Some(irqs) = &self.irqs {
            st.intr.attach_router(irqs);
        }
        st.intr.set_msix_control(enabled, func_masked);
    }

    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> bool {
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 || addr < bar_base || addr >= bar_base + VIRTIO_PCI_BAR_SIZE {
            return false;
        }
        let offset = addr - bar_base;
        let rel = offset & 0xfff;
        let mut st = self.state.lock();
        match offset >> 12 {
            0 => Self::read_common_cfg(&st, rel, data),
            2 => {
                data.fill(0);
                if let Some(first) = data.first_mut() {
                    *first = st.intr.read_isr();
                }
            }
            3 => st.backend.config_read(rel, data),
            4 => st.intr.read_msix_table(rel, data),
            5 => st.intr.read_pba(rel, data),
            _ => data.fill(0),
        }
        true
    }

    fn mmio_write(
        &mut self,
        addr: u64,
        data: &[u8],
        mem: &Arc<GuestMemory>,
        irqs: Option<&Arc<IrqRouter>>,
    ) -> Result<bool> {
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 || addr < bar_base || addr >= bar_base + VIRTIO_PCI_BAR_SIZE {
            return Ok(false);
        }
        if self.last_mem.is_none() {
            self.last_mem = Some(Arc::clone(mem));
        }
        if self.irqs.is_none()
            && let Some(r) = irqs
        {
            self.irqs = Some(Arc::clone(r));
        }
        let offset = addr - bar_base;
        let rel = offset & 0xfff;
        match offset >> 12 {
            0 => self.write_common_cfg(rel, data, mem, irqs),
            1 => {
                let mut st = self.state.lock();
                let qidx = (data.len() >= 2)
                    .then(|| u16::from_le_bytes([data[0], data[1]]) as usize)
                    .filter(|&v| v < st.queues.len())
                    .unwrap_or_else(|| (rel / u64::from(NOTIFY_OFF_MULTIPLIER)) as usize);
                let dma = mem.dma_view();
                let TransportState {
                    backend, queues, ..
                } = &mut *st;
                let raised = match backend {
                    VirtioBackend::Local(d) => match queues.get_mut(qidx) {
                        Some(q) => d.process_queue(qidx, q, &dma)?,
                        None => false,
                    },
                    VirtioBackend::Vhost(_) => false,
                };
                if raised {
                    st.intr.signal_queue(qidx, irqs);
                }
            }
            3 => self.state.lock().backend.config_write(rel, data),
            4 => self.state.lock().intr.write_msix_table(rel, data, irqs),
            _ => {}
        }
        Ok(true)
    }

    fn snapshot_support(&self) -> (String, SnapshotSupport) {
        match &self.state.lock().backend {
            VirtioBackend::Local(d) => (
                format!("virtio-id{}-slot{}", d.device_id(), self.func.device),
                d.snapshot_support(),
            ),
            VirtioBackend::Vhost(v) => (
                format!("vhost-id{}-slot{}", v.device_id(), self.func.device),
                SnapshotSupport::ExternalState,
            ),
        }
    }

    fn quiesce(&mut self) {
        self.state.lock().quiesced = true;
    }

    fn resume(&mut self) {
        self.state.lock().quiesced = false;
        self.quiesce_cv.notify_all();
    }

    fn capture_state(&self) -> Option<PciDeviceSnapshot> {
        let st = self.state.lock();
        Some(PciDeviceSnapshot {
            bdf: self.bdf(),
            config: self.func.config_snapshot(),
            virtio: Some(VirtioTransportSnapshot {
                regs: st.regs.clone(),
                queues: st.queues.iter().map(VirtQueue::snapshot).collect(),
                intr: st.intr.snapshot(),
            }),
        })
    }

    fn restore_state(&mut self, snap: &PciDeviceSnapshot) -> Result<()> {
        let Some(vt) = &snap.virtio else {
            return Ok(());
        };
        self.func.restore_config(&snap.config);
        let bar = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        let valid = is_valid_bar(bar);
        self.bar0_base
            .store(if valid { bar } else { 0 }, Ordering::Release);
        {
            let mut st = self.state.lock();
            if vt.queues.len() != st.queues.len() {
                return Err(crate::error::VmmError::Config(
                    "virtio queue count mismatch during restore".into(),
                ));
            }
            st.regs = vt.regs.clone();
            for (q, qsnap) in st.queues.iter_mut().zip(&vt.queues) {
                q.restore(qsnap)?;
            }
            st.intr.restore(&vt.intr);
        }
        self.unregister_all_ioevents();
        if valid && let (Some(mem), Some(irqs)) = (self.last_mem.clone(), self.irqs.clone()) {
            self.register_all_ready_local_ioevents(&mem, &irqs);
        }
        Ok(())
    }
}

fn epoll_add(epoll: &Epoll, fd: i32, token: u64) -> bool {
    epoll
        .ctl(
            ControlOperation::Add,
            fd,
            EpollEvent::new(EventSet::IN, token),
        )
        .is_ok()
}

fn init_virtio_pci_function(
    slot: u8,
    bar_base: u64,
    irq: u32,
    class: u8,
    subclass: u8,
    virtio_id: u16,
) -> (PciFunction, u8) {
    let mut func = PciFunction::new(0, slot, 0, 0x1af4, 0x1040 + virtio_id);
    func.set_class(class, subclass, 0x00, 0x01);
    func.set_subsystem(0x1af4, 0x0040 + virtio_id);
    func.set_interrupt(irq as u8, 1);
    func.set_bar64(VIRTIO_PCI_BAR_INDEX, bar_base, VIRTIO_PCI_BAR_SIZE);

    let mut msix_cap = [0u8; 12];
    msix_cap[0] = 0x11;
    msix_cap[2..4].copy_from_slice(&((MSIX_MAX_VECTORS as u16) - 1).to_le_bytes());
    msix_cap[4..8]
        .copy_from_slice(&(MSIX_TABLE_OFFSET | (VIRTIO_PCI_BAR_INDEX as u32)).to_le_bytes());
    msix_cap[8..12]
        .copy_from_slice(&(MSIX_PBA_OFFSET | (VIRTIO_PCI_BAR_INDEX as u32)).to_le_bytes());
    let msix_cap_offset = func.add_capability(&msix_cap);

    let bar = VIRTIO_PCI_BAR_INDEX as u8;
    for (cfg_type, off, len) in [
        (VIRTIO_PCI_CAP_COMMON_CFG, COMMON_CFG_OFFSET, COMMON_CFG_LEN),
        (VIRTIO_PCI_CAP_ISR_CFG, ISR_CFG_OFFSET, ISR_CFG_LEN),
        (VIRTIO_PCI_CAP_DEVICE_CFG, DEVICE_CFG_OFFSET, DEVICE_CFG_LEN),
    ] {
        func.add_capability(&build_virtio_cap(cfg_type, bar, off, len));
    }
    let mut notify_cap = [0u8; 20];
    notify_cap[..16].copy_from_slice(&build_virtio_cap(
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        bar,
        NOTIFY_CFG_OFFSET,
        NOTIFY_CFG_LEN,
    ));
    notify_cap[2] = 20;
    notify_cap[16..20].copy_from_slice(&NOTIFY_OFF_MULTIPLIER.to_le_bytes());
    func.add_capability(&notify_cap);
    (func, msix_cap_offset)
}

fn build_virtio_cap(cfg_type: u8, bar: u8, offset: u32, length: u32) -> [u8; 16] {
    let mut cap = [0u8; 16];
    (cap[0], cap[2], cap[3], cap[4]) = (0x09, 16, cfg_type, bar);
    cap[8..12].copy_from_slice(&offset.to_le_bytes());
    cap[12..16].copy_from_slice(&length.to_le_bytes());
    cap
}

fn build_virtio_shm_cap(bar: u8, shmid: u8, offset: u64, length: u64) -> [u8; 24] {
    let mut cap = [0u8; 24];
    (cap[0], cap[2], cap[3], cap[4], cap[5]) =
        (0x09, 24, VIRTIO_PCI_CAP_SHARED_MEMORY_CFG, bar, shmid);
    cap[8..12].copy_from_slice(&(offset as u32).to_le_bytes());
    cap[12..16].copy_from_slice(&(length as u32).to_le_bytes());
    cap[16..20].copy_from_slice(&((offset >> 32) as u32).to_le_bytes());
    cap[20..24].copy_from_slice(&((length >> 32) as u32).to_le_bytes());
    cap
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::DmaMemory;
    use crate::virtio::VIRTIO_DEVICE_RNG;

    struct DummyDevice;
    impl VirtioDevice for DummyDevice {
        fn device_id(&self) -> u32 {
            VIRTIO_DEVICE_RNG
        }
        fn queue_max_sizes(&self) -> &[u16] {
            &[64]
        }
        fn process_queue(&mut self, _: usize, _: &mut VirtQueue, _: &DmaMemory) -> Result<bool> {
            Ok(false)
        }
    }

    #[test]
    fn virtio_1_2_status_machine_enforces_features_and_immutability() {
        let bar = 0x8000_0000;
        let mem = Arc::new(GuestMemory::new(2 * 1024 * 1024).unwrap());
        let mut dev = VirtioPciDevice::new(3, bar, 10, 0x00, 0xff, Box::new(DummyDevice));
        let mut status = [0u8; 1];

        dev.mmio_write(bar + 0x14, &[0x0b], &mem, None).unwrap();
        dev.mmio_read(bar + 0x14, &mut status);
        assert_eq!(status[0] & VIRTIO_STATUS_FEATURES_OK, 0);

        dev.mmio_write(bar + 0x08, &1u32.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_write(bar + 0x0c, &1u32.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_write(bar + 0x14, &[0x0b], &mem, None).unwrap();
        dev.mmio_read(bar + 0x14, &mut status);
        assert_ne!(status[0] & VIRTIO_STATUS_FEATURES_OK, 0);

        dev.mmio_write(bar + 0x18, &32u16.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_write(bar + 0x20, &0x1000u64.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_write(bar + 0x1c, &1u16.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_write(bar + 0x18, &16u16.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_write(bar + 0x20, &0x2000u64.to_le_bytes(), &mem, None)
            .unwrap();

        let mut qsize = [0u8; 2];
        dev.mmio_read(bar + 0x18, &mut qsize);
        assert_eq!(u16::from_le_bytes(qsize), 32);

        dev.mmio_write(bar + 0x14, &[0], &mem, None).unwrap();
        dev.mmio_read(bar + 0x18, &mut qsize);
        assert_eq!(u16::from_le_bytes(qsize), 64);
        dev.mmio_write(bar + 0x18, &16u16.to_le_bytes(), &mem, None)
            .unwrap();
        dev.mmio_read(bar + 0x18, &mut qsize);
        assert_eq!(u16::from_le_bytes(qsize), 16);
    }
}
