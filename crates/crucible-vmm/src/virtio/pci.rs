//! Modern VirtIO 1.1+ PCIe endpoint (`PciEndpoint`) with `KVM_IOEVENTFD` queue kicks
//! and `KVM_IRQFD` + `KVM_SET_GSI_ROUTING` MSI-X interrupt delivery.
//!
//! Layout inside 64 KiB 64-bit MMIO BAR0 (leaving BAR2 free for 64-bit prefetchable SHM):
//! - `0x0000..0x1000`: Common Configuration (`VIRTIO_PCI_CAP_COMMON_CFG`)
//! - `0x1000..0x2000`: Queue Notify (`VIRTIO_PCI_CAP_NOTIFY_CFG`, multiplier = 4)
//! - `0x2000..0x3000`: ISR Status (`VIRTIO_PCI_CAP_ISR_CFG`)
//! - `0x3000..0x4000`: Device-Specific Configuration (`VIRTIO_PCI_CAP_DEVICE_CFG`)
//! - `0x4000..0x5000`: MSI-X Vector Table (16 vectors × 16 bytes)
//! - `0x5000..0x6000`: MSI-X Pending Bit Array

#![allow(
    unsafe_code,
    reason = "Audited epoll_create1/epoll_ctl/epoll_wait for zero-CPU-idle ioeventfd worker"
)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use vmm_sys_util::eventfd::EventFd;

use crate::error::Result;
use crate::kvm::IrqRouter;
use crate::memory::GuestMemory;
use crate::pci::{PciEndpoint, PciFunction};
use crate::virtio::{VirtQueue, VirtioDevice};

pub const VIRTIO_PCI_BAR_INDEX: usize = 0;
pub const VIRTIO_PCI_BAR_SIZE: u64 = 0x10000; // 64 KiB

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
pub(crate) const MSIX_MAX_VECTORS: usize = 16;

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;
const VIRTIO_PCI_CAP_SHARED_MEMORY_CFG: u8 = 8;

pub(crate) const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;
const EPOLL_TOKEN_STOP: u64 = u64::MAX;
const EPOLL_TOKEN_HOST_EVENT: u64 = u64::MAX - 1;
const EPOLL_TOKEN_EXTRA_POLL: u64 = u64::MAX - 2;

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MsixEntry {
    pub(crate) msg_addr_lo: u32,
    pub(crate) msg_addr_hi: u32,
    pub(crate) msg_data: u32,
    pub(crate) vector_ctrl: u32, // bit 0 = masked (starts masked per PCIe spec)
}

/// Initializes a modern VirtIO 1.1+ `PciFunction` with BAR0 (64 KiB), MSI-X
/// capability (16 vectors), and the four standard VirtIO PCI capabilities
/// (`COMMON_CFG`, `NOTIFY_CFG`, `ISR_CFG`, `DEVICE_CFG`).
pub(crate) fn init_virtio_pci_function(
    slot: u8,
    bar_base: u64,
    irq: u32,
    class: u8,
    subclass: u8,
    virtio_id: u16,
) -> (PciFunction, u8) {
    let mut func = PciFunction::new(0, slot, 0, 0x1af4, 0x1040 + virtio_id);
    // Revision 1 = VirtIO 1.0+ non-transitional modern device
    func.set_class(class, subclass, 0x00, 0x01);
    func.set_subsystem(0x1af4, 0x0040 + virtio_id);
    func.set_interrupt(irq as u8, 1); // INTA#
    func.set_bar64(VIRTIO_PCI_BAR_INDEX, bar_base, VIRTIO_PCI_BAR_SIZE);

    let table_size_minus_1 = (MSIX_MAX_VECTORS as u16) - 1;
    let mut msix_cap = [0u8; 12];
    msix_cap[0] = 0x11;
    msix_cap[2..4].copy_from_slice(&table_size_minus_1.to_le_bytes());
    let table_bir = MSIX_TABLE_OFFSET | (VIRTIO_PCI_BAR_INDEX as u32);
    let pba_bir = MSIX_PBA_OFFSET | (VIRTIO_PCI_BAR_INDEX as u32);
    msix_cap[4..8].copy_from_slice(&table_bir.to_le_bytes());
    msix_cap[8..12].copy_from_slice(&pba_bir.to_le_bytes());
    let msix_cap_offset = func.add_capability(&msix_cap);

    func.add_capability(&build_virtio_cap(
        VIRTIO_PCI_CAP_COMMON_CFG,
        VIRTIO_PCI_BAR_INDEX as u8,
        COMMON_CFG_OFFSET,
        COMMON_CFG_LEN,
    ));

    let mut notify_cap = [0u8; 20];
    notify_cap[..16].copy_from_slice(&build_virtio_cap(
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        VIRTIO_PCI_BAR_INDEX as u8,
        NOTIFY_CFG_OFFSET,
        NOTIFY_CFG_LEN,
    ));
    notify_cap[2] = 20;
    notify_cap[16..20].copy_from_slice(&NOTIFY_OFF_MULTIPLIER.to_le_bytes());
    func.add_capability(&notify_cap);

    func.add_capability(&build_virtio_cap(
        VIRTIO_PCI_CAP_ISR_CFG,
        VIRTIO_PCI_BAR_INDEX as u8,
        ISR_CFG_OFFSET,
        ISR_CFG_LEN,
    ));

    func.add_capability(&build_virtio_cap(
        VIRTIO_PCI_CAP_DEVICE_CFG,
        VIRTIO_PCI_BAR_INDEX as u8,
        DEVICE_CFG_OFFSET,
        DEVICE_CFG_LEN,
    ));

    (func, msix_cap_offset)
}

/// Returns a freshly initialized MSI-X vector table with all vectors masked per PCIe spec.
pub(crate) fn default_msix_table() -> [MsixEntry; MSIX_MAX_VECTORS] {
    let mut table = [MsixEntry::default(); MSIX_MAX_VECTORS];
    for entry in &mut table {
        entry.vector_ctrl = 1;
    }
    table
}

struct MsixBinding {
    gsi: u32,
    irqfd: EventFd,
}

struct VirtioDeviceState {
    irq: u32,
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    queue_msix_vectors: Vec<u16>,
    msix_config_vector: u16,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    device_status: u8,
    config_generation: u8,
    isr_status: u8,
    msix_table: [MsixEntry; MSIX_MAX_VECTORS],
    msix_bindings: Vec<Option<MsixBinding>>,
    msix_pba: u64,
}

impl VirtioDeviceState {
    fn sync_msix_binding(&mut self, idx: usize, irqs: &IrqRouter) {
        let Some(entry) = self.msix_table.get(idx).copied() else {
            return;
        };
        let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
        if addr == 0 {
            return;
        }
        if let Some(binding) = &self.msix_bindings[idx] {
            let _ = irqs.update_msi_route(binding.gsi, addr, entry.msg_data);
        } else if let Ok((gsi, irqfd)) = irqs.allocate_msi_irqfd(addr, entry.msg_data) {
            self.msix_bindings[idx] = Some(MsixBinding { gsi, irqfd });
        }
    }

    fn replay_pending_msix(
        &mut self,
        idx: usize,
        msix_enabled: bool,
        msix_func_masked: bool,
        irqs: &IrqRouter,
    ) {
        if !msix_enabled || msix_func_masked || idx >= MSIX_MAX_VECTORS {
            return;
        }
        let bit = 1u64 << idx;
        if (self.msix_pba & bit) == 0 {
            return;
        }
        let entry = self.msix_table[idx];
        if (entry.vector_ctrl & 1) != 0 {
            return;
        }
        self.msix_pba &= !bit;
        if let Some(binding) = &self.msix_bindings[idx] {
            let _ = binding.irqfd.write(1);
            return;
        }
        let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
        if addr != 0 {
            let _ = irqs.signal_msi(addr, entry.msg_data);
        }
    }

    fn signal_config_irq(&mut self, msix_enabled: bool, msix_func_masked: bool, irqs: &IrqRouter) {
        self.config_generation = self.config_generation.wrapping_add(1);
        if msix_enabled {
            let vec = self.msix_config_vector;
            if vec != VIRTIO_MSI_NO_VECTOR && usize::from(vec) < MSIX_MAX_VECTORS {
                let idx = usize::from(vec);
                let entry = self.msix_table[idx];
                if msix_func_masked || (entry.vector_ctrl & 1) != 0 {
                    self.msix_pba |= 1u64 << vec;
                    return;
                }
                if let Some(binding) = &self.msix_bindings[idx] {
                    let _ = binding.irqfd.write(1);
                    return;
                }
                let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
                if addr != 0 {
                    let _ = irqs.signal_msi(addr, entry.msg_data);
                }
            }
            return;
        }
        self.isr_status |= 0x02;
        let _ = irqs.pulse_irq(self.irq);
    }

    fn signal_queue_irq(
        &mut self,
        qidx: usize,
        msix_enabled: bool,
        msix_func_masked: bool,
        irqs: &IrqRouter,
    ) {
        if msix_enabled {
            let vec = self
                .queue_msix_vectors
                .get(qidx)
                .copied()
                .unwrap_or(VIRTIO_MSI_NO_VECTOR);
            if vec != VIRTIO_MSI_NO_VECTOR && usize::from(vec) < MSIX_MAX_VECTORS {
                let idx = usize::from(vec);
                let entry = self.msix_table[idx];
                if msix_func_masked || (entry.vector_ctrl & 1) != 0 {
                    self.msix_pba |= 1u64 << vec;
                    return;
                }
                if let Some(binding) = &self.msix_bindings[idx] {
                    // Fast path: write directly into KVM's kernel irqfd.
                    let _ = binding.irqfd.write(1);
                    return;
                }
                let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
                if addr != 0 {
                    let _ = irqs.signal_msi(addr, entry.msg_data);
                }
            }
            return;
        }
        self.isr_status |= 0x01;
        let _ = irqs.pulse_irq(self.irq);
    }
}

struct RegisteredIoevent {
    mmio_addr: u64,
    evt: EventFd,
}

struct QueueWorker {
    epoll_fd: OwnedFd,
    stop_evt: EventFd,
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

/// Modern VirtIO 1.1+ PCIe endpoint wrapping any `VirtioDevice`.
pub struct VirtioPciDevice {
    func: PciFunction,
    msix_cap_offset: u8,
    msix_enabled: Arc<AtomicBool>,
    msix_func_masked: Arc<AtomicBool>,
    shm_bar: Option<(usize, Arc<AtomicU64>)>,
    state: Arc<Mutex<VirtioDeviceState>>,
    ioevents: Arc<Mutex<Vec<Option<RegisteredIoevent>>>>,
    irqs: Option<Arc<IrqRouter>>,
    worker: Option<QueueWorker>,
}

impl Drop for VirtioPciDevice {
    fn drop(&mut self) {
        self.unregister_all_ioevents();
        self.worker = None;
    }
}

impl VirtioPciDevice {
    /// Creates a `VirtioPciDevice` with VirtIO 1.1+ capabilities, MSI-X capability, and 64-bit BAR4.
    pub fn new(
        slot: u8,
        bar_base: u64,
        irq: u32,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
    ) -> Self {
        let virtio_id = device.device_id() as u16;
        let (func, msix_cap_offset) =
            init_virtio_pci_function(slot, bar_base, irq, class, subclass, virtio_id);

        let queues: Vec<VirtQueue> = device
            .queue_max_sizes()
            .iter()
            .map(|&max| VirtQueue::new(max))
            .collect();
        let num_queues = queues.len();
        let queue_msix_vectors = vec![VIRTIO_MSI_NO_VECTOR; num_queues];
        let msix_table = default_msix_table();
        let mut msix_bindings = Vec::with_capacity(MSIX_MAX_VECTORS);
        msix_bindings.resize_with(MSIX_MAX_VECTORS, || None);

        let state = Arc::new(Mutex::new(VirtioDeviceState {
            irq,
            device,
            queues,
            queue_msix_vectors,
            msix_config_vector: VIRTIO_MSI_NO_VECTOR,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            device_status: 0,
            config_generation: 0,
            isr_status: 0,
            msix_table,
            msix_bindings,
            msix_pba: 0,
        }));

        let mut ioevents = Vec::with_capacity(num_queues);
        ioevents.resize_with(num_queues, || None);

        Self {
            func,
            msix_cap_offset,
            msix_enabled: Arc::new(AtomicBool::new(false)),
            msix_func_masked: Arc::new(AtomicBool::new(false)),
            shm_bar: None,
            state,
            ioevents: Arc::new(Mutex::new(ioevents)),
            irqs: None,
            worker: None,
        }
    }

    /// Attaches a 64-bit prefetchable Shared Memory BAR (`VIRTIO_PCI_CAP_SHARED_MEMORY_CFG`)
    /// and updates `gpa_tracker` whenever the guest/OVMF relocates the BAR.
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

    fn ensure_worker(&mut self, mem: &Arc<GuestMemory>, irqs: &Arc<IrqRouter>) -> bool {
        if self.worker.is_some() {
            return true;
        }
        // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` is a standard Linux syscall.
        let raw_ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw_ep < 0 {
            return false;
        }
        // SAFETY: `raw_ep` is a valid newly created epoll fd.
        let epoll_fd = unsafe { OwnedFd::from_raw_fd(raw_ep) };
        let Ok(stop_evt) = EventFd::new(libc::EFD_NONBLOCK) else {
            return false;
        };
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: EPOLL_TOKEN_STOP,
        };
        // SAFETY: `epoll_fd` and `stop_evt` are valid fds; `ev` is valid for the call.
        if unsafe {
            libc::epoll_ctl(
                epoll_fd.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                stop_evt.as_raw_fd(),
                &mut ev,
            )
        } < 0
        {
            return false;
        }

        let (host_wake_fd, extra_poll_fds) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.device.host_wake_fd(), guard.device.extra_poll_fds())
        };
        if let Some(hfd) = host_wake_fd {
            let mut hev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: EPOLL_TOKEN_HOST_EVENT,
            };
            // SAFETY: `epoll_fd` and `hfd` are valid fds owned for the worker's lifetime.
            let _ = unsafe {
                libc::epoll_ctl(epoll_fd.as_raw_fd(), libc::EPOLL_CTL_ADD, hfd, &mut hev)
            };
        }
        for efd in extra_poll_fds {
            let mut eev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: EPOLL_TOKEN_EXTRA_POLL,
            };
            // SAFETY: `epoll_fd` and `efd` are valid fds owned by the device for the worker's lifetime.
            let _ = unsafe {
                libc::epoll_ctl(epoll_fd.as_raw_fd(), libc::EPOLL_CTL_ADD, efd, &mut eev)
            };
        }

        let ep_raw = epoll_fd.as_raw_fd();
        let state = Arc::clone(&self.state);
        let ioevents_ref = Arc::clone(&self.ioevents);
        let dma = mem.dma_view();
        let mem_clone = dma;
        let irqs_clone = Arc::clone(irqs);
        let msix_enabled = Arc::clone(&self.msix_enabled);
        let msix_func_masked = Arc::clone(&self.msix_func_masked);
        let slot = self.func.device;

        let handle = thread::Builder::new()
            .name(format!("virtio-slot-{slot}"))
            .spawn(move || {
                let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
                loop {
                    // SAFETY: `ep_raw` is owned by `QueueWorker` and stays open until thread exits.
                    let n = unsafe {
                        libc::epoll_wait(ep_raw, events.as_mut_ptr(), events.len() as i32, -1)
                    };
                    if n < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        break;
                    }
                    for ev in &events[..n as usize] {
                        if ev.u64 == EPOLL_TOKEN_STOP {
                            return;
                        }
                        if ev.u64 == EPOLL_TOKEN_HOST_EVENT || ev.u64 == EPOLL_TOKEN_EXTRA_POLL {
                            if ev.u64 == EPOLL_TOKEN_HOST_EVENT
                                && let Some(hfd) = host_wake_fd
                            {
                                let mut counter = 0u64;
                                // SAFETY: `hfd` is a valid non-blocking EventFd; `counter` is 8 bytes.
                                let _ = unsafe {
                                    libc::read(
                                        hfd,
                                        (&mut counter as *mut u64).cast::<libc::c_void>(),
                                        8,
                                    )
                                };
                            }
                            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                            let wake = {
                                let VirtioDeviceState { device, queues, .. } = &mut *guard;
                                device
                                    .poll_host_events(queues, &mem_clone)
                                    .unwrap_or_default()
                            };
                            let msix_on = msix_enabled.load(Ordering::Acquire);
                            let msix_masked = msix_func_masked.load(Ordering::Acquire);
                            if wake.config_changed {
                                guard.signal_config_irq(msix_on, msix_masked, &irqs_clone);
                            }
                            for qidx in 0..8 {
                                if (wake.queue_irqs & (1 << qidx)) != 0 {
                                    guard.signal_queue_irq(qidx, msix_on, msix_masked, &irqs_clone);
                                }
                            }
                            continue;
                        }
                        let qidx = ev.u64 as usize;
                        // Drain via the live synchronized `ioevents` table so a deregistered
                        // fd can never be read after close/reuse.
                        let still_registered = {
                            let guard = ioevents_ref.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(Some(reg)) = guard.get(qidx) {
                                let _ = reg.evt.read();
                                true
                            } else {
                                false
                            }
                        };
                        if !still_registered {
                            continue;
                        }

                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        let raised = {
                            let VirtioDeviceState { device, queues, .. } = &mut *guard;
                            queues
                                .get_mut(qidx)
                                .and_then(|q| device.process_queue(qidx, q, &mem_clone).ok())
                                .unwrap_or(false)
                        };
                        if raised {
                            guard.signal_queue_irq(
                                qidx,
                                msix_enabled.load(Ordering::Acquire),
                                msix_func_masked.load(Ordering::Acquire),
                                &irqs_clone,
                            );
                        }
                    }
                }
            })
            .ok();

        self.worker = Some(QueueWorker {
            epoll_fd,
            stop_evt,
            handle,
        });
        true
    }

    fn register_queue_ioevent(
        &mut self,
        qidx: usize,
        mem: &Arc<GuestMemory>,
        irqs: &Arc<IrqRouter>,
    ) {
        {
            let guard = self.ioevents.lock().unwrap_or_else(|e| e.into_inner());
            if qidx >= guard.len() || guard[qidx].is_some() {
                return;
            }
        }
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 {
            return;
        }
        if !self.ensure_worker(mem, irqs) {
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
        if let Some(worker) = &self.worker {
            let mut ev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: qidx as u64,
            };
            // SAFETY: `worker.epoll_fd` and `evt` are valid fds.
            let added = unsafe {
                libc::epoll_ctl(
                    worker.epoll_fd.as_raw_fd(),
                    libc::EPOLL_CTL_ADD,
                    evt.as_raw_fd(),
                    &mut ev,
                )
            };
            if added < 0 {
                let _ = irqs.unregister_ioeventfd(&evt, mmio_addr);
                return;
            }
        }
        self.irqs = Some(Arc::clone(irqs));
        let mut guard = self.ioevents.lock().unwrap_or_else(|e| e.into_inner());
        if qidx < guard.len() {
            guard[qidx] = Some(RegisteredIoevent { mmio_addr, evt });
        }
    }

    fn unregister_all_ioevents(&mut self) {
        let mut guard = self.ioevents.lock().unwrap_or_else(|e| e.into_inner());
        for slot in guard.iter_mut() {
            if let Some(reg) = slot.take() {
                if let Some(worker) = &self.worker {
                    // SAFETY: `worker.epoll_fd` and `reg.evt` are valid fds.
                    unsafe {
                        let _ = libc::epoll_ctl(
                            worker.epoll_fd.as_raw_fd(),
                            libc::EPOLL_CTL_DEL,
                            reg.evt.as_raw_fd(),
                            std::ptr::null_mut(),
                        );
                    }
                }
                if let Some(irqs) = &self.irqs {
                    let _ = irqs.unregister_ioeventfd(&reg.evt, reg.mmio_addr);
                }
            }
        }
    }

    fn read_common_cfg(st: &VirtioDeviceState, offset: u64, data: &mut [u8]) {
        let qidx = usize::from(st.queue_select);
        let q = st.queues.get(qidx);
        let val_u64: u64 = match offset {
            0x00 => u64::from(st.device_feature_select),
            0x04 => {
                let f = st.device.features();
                match st.device_feature_select {
                    0 => f & 0xffff_ffff,
                    1 => f >> 32,
                    _ => 0,
                }
            }
            0x08 => u64::from(st.driver_feature_select),
            0x0c => match st.driver_feature_select {
                0 => st.driver_features & 0xffff_ffff,
                1 => st.driver_features >> 32,
                _ => 0,
            },
            0x10 => u64::from(st.msix_config_vector),
            0x12 => st.queues.len() as u64,
            0x14 => u64::from(st.device_status),
            0x15 => u64::from(st.config_generation),
            0x16 => u64::from(st.queue_select),
            0x18 => q.map_or(0, |q| u64::from(q.size)),
            0x1a => st
                .queue_msix_vectors
                .get(qidx)
                .copied()
                .map_or(u64::from(VIRTIO_MSI_NO_VECTOR), u64::from),
            0x1c => q.map_or(0, |q| u64::from(q.ready)),
            0x1e => u64::from(st.queue_select), // queue_notify_off
            0x20 => q.map_or(0, |q| q.desc_addr),
            0x24 => q.map_or(0, |q| q.desc_addr >> 32),
            0x28 => q.map_or(0, |q| q.avail_addr),
            0x2c => q.map_or(0, |q| q.avail_addr >> 32),
            0x30 => q.map_or(0, |q| q.used_addr),
            0x34 => q.map_or(0, |q| q.used_addr >> 32),
            _ => 0,
        };
        let bytes = val_u64.to_le_bytes();
        let n = data.len().min(8);
        data[..n].copy_from_slice(&bytes[..n]);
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

        let mut activated_queue = None;
        let mut did_reset = false;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let qidx = usize::from(st.queue_select);

            match offset {
                0x00 => st.device_feature_select = val as u32,
                0x08 => st.driver_feature_select = val as u32,
                0x0c => match st.driver_feature_select {
                    0 => {
                        st.driver_features =
                            (st.driver_features & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                    }
                    1 => {
                        st.driver_features = (st.driver_features & 0x0000_0000_ffff_ffff)
                            | ((val & 0xffff_ffff) << 32);
                    }
                    _ => {}
                },
                0x10 => st.msix_config_vector = val as u16,
                0x14 => {
                    st.device_status = val as u8;
                    if st.device_status == 0 {
                        st.isr_status = 0;
                        st.msix_config_vector = VIRTIO_MSI_NO_VECTOR;
                        for q in &mut st.queues {
                            q.reset();
                        }
                        st.queue_msix_vectors.fill(VIRTIO_MSI_NO_VECTOR);
                        st.device.reset();
                        did_reset = true;
                    }
                }
                0x16 => st.queue_select = val as u16,
                0x18 => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        q.set_size(val as u16);
                    }
                }
                0x1a => {
                    if let Some(v) = st.queue_msix_vectors.get_mut(qidx) {
                        *v = val as u16;
                    }
                }
                0x1c => {
                    let negotiated = st.driver_features & st.device.features();
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let ready = (val as u16) != 0;
                        q.apply_features(negotiated);
                        q.set_ready(ready);
                        if ready {
                            activated_queue = Some(qidx);
                        }
                    }
                }
                0x20 => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let addr = if data.len() == 8 {
                            val
                        } else {
                            (q.desc_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff)
                        };
                        q.set_desc_addr(addr);
                    }
                }
                0x24 => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let addr =
                            (q.desc_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                        q.set_desc_addr(addr);
                    }
                }
                0x28 => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let addr = if data.len() == 8 {
                            val
                        } else {
                            (q.avail_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff)
                        };
                        q.set_avail_addr(addr);
                    }
                }
                0x2c => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let addr =
                            (q.avail_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                        q.set_avail_addr(addr);
                    }
                }
                0x30 => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let addr = if data.len() == 8 {
                            val
                        } else {
                            (q.used_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff)
                        };
                        q.set_used_addr(addr);
                    }
                }
                0x34 => {
                    if let Some(q) = st.queues.get_mut(qidx) {
                        let addr =
                            (q.used_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                        q.set_used_addr(addr);
                    }
                }
                _ => {}
            }
        }

        if did_reset {
            self.unregister_all_ioevents();
        } else if let (Some(qidx), Some(irqs)) = (activated_queue, irqs) {
            self.register_queue_ioevent(qidx, mem, irqs);
        }
    }

    fn read_msix_table(st: &VirtioDeviceState, offset: u64, data: &mut [u8]) {
        let idx = (offset / 16) as usize;
        let field = (offset % 16) as usize;
        let Some(entry) = st.msix_table.get(idx) else {
            data.fill(0);
            return;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = raw.get(field + i).copied().unwrap_or(0);
        }
    }

    fn write_msix_table(
        st: &mut VirtioDeviceState,
        offset: u64,
        data: &[u8],
        irqs: Option<&Arc<IrqRouter>>,
    ) {
        let idx = (offset / 16) as usize;
        let field = (offset % 16) as usize;
        let Some(entry) = st.msix_table.get_mut(idx) else {
            return;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        for (i, &b) in data.iter().enumerate() {
            if let Some(dst) = raw.get_mut(field + i) {
                *dst = b;
            }
        }
        entry.msg_addr_lo = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        entry.msg_addr_hi = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        entry.msg_data = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        entry.vector_ctrl = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);

        if let Some(irqs) = irqs {
            st.sync_msix_binding(idx, irqs);
        }
    }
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
            self.unregister_all_ioevents();
        }
        if let Some((shm_idx, tracker)) = &self.shm_bar {
            let shm_addr = self.func.bar64_addr(*shm_idx);
            // Ignore temporary BAR sizing probes (0xFFFF_FFFF writes produce all-1s masked value).
            if shm_addr != 0 && (shm_addr & 0xffff_0000_0000) != 0xffff_0000_0000 {
                tracker.store(shm_addr, Ordering::Release);
            }
        }
        let (enabled, func_masked) = self.func.msix_control(self.msix_cap_offset);
        self.msix_enabled.store(enabled, Ordering::Release);
        self.msix_func_masked.store(func_masked, Ordering::Release);
        if enabled
            && !func_masked
            && let Some(irqs) = &self.irqs
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for idx in 0..MSIX_MAX_VECTORS {
                st.replay_pending_msix(idx, enabled, func_masked, irqs);
            }
        }
    }

    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> bool {
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 || addr < bar_base || addr >= bar_base + VIRTIO_PCI_BAR_SIZE {
            return false;
        }
        let offset = addr - bar_base;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if offset < u64::from(COMMON_CFG_OFFSET + COMMON_CFG_LEN) {
            Self::read_common_cfg(&st, offset, data);
        } else if (u64::from(ISR_CFG_OFFSET)..u64::from(ISR_CFG_OFFSET + ISR_CFG_LEN))
            .contains(&offset)
        {
            if let Some(first) = data.first_mut() {
                *first = st.isr_status;
                st.isr_status = 0; // Read-to-clear
            }
            for b in data.iter_mut().skip(1) {
                *b = 0;
            }
        } else if (u64::from(DEVICE_CFG_OFFSET)..u64::from(DEVICE_CFG_OFFSET + DEVICE_CFG_LEN))
            .contains(&offset)
        {
            st.device
                .config_read(offset - u64::from(DEVICE_CFG_OFFSET), data);
        } else if (u64::from(MSIX_TABLE_OFFSET)..u64::from(MSIX_TABLE_OFFSET + 0x1000))
            .contains(&offset)
        {
            Self::read_msix_table(&st, offset - u64::from(MSIX_TABLE_OFFSET), data);
        } else if (u64::from(MSIX_PBA_OFFSET)..u64::from(MSIX_PBA_OFFSET + 0x1000))
            .contains(&offset)
        {
            let bytes = st.msix_pba.to_le_bytes();
            let rel = (offset - u64::from(MSIX_PBA_OFFSET)) as usize;
            for (i, dst) in data.iter_mut().enumerate() {
                *dst = bytes.get(rel + i).copied().unwrap_or(0);
            }
        } else {
            data.fill(0);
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
        let offset = addr - bar_base;
        if offset < u64::from(COMMON_CFG_OFFSET + COMMON_CFG_LEN) {
            self.write_common_cfg(offset, data, mem, irqs);
            return Ok(true);
        }
        if (u64::from(NOTIFY_CFG_OFFSET)..u64::from(NOTIFY_CFG_OFFSET + NOTIFY_CFG_LEN))
            .contains(&offset)
        {
            let rel = offset - u64::from(NOTIFY_CFG_OFFSET);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let qidx = if data.len() >= 2 {
                let val = u16::from_le_bytes([data[0], data[1]]) as usize;
                if val < st.queues.len() {
                    val
                } else {
                    (rel / u64::from(NOTIFY_OFF_MULTIPLIER)) as usize
                }
            } else {
                (rel / u64::from(NOTIFY_OFF_MULTIPLIER)) as usize
            };

            let dma = mem.dma_view();
            let raised = {
                let VirtioDeviceState { device, queues, .. } = &mut *st;
                if let Some(q) = queues.get_mut(qidx) {
                    device.process_queue(qidx, q, &dma)?
                } else {
                    false
                }
            };
            if raised && let Some(irqs) = irqs {
                st.signal_queue_irq(
                    qidx,
                    self.msix_enabled.load(Ordering::Acquire),
                    self.msix_func_masked.load(Ordering::Acquire),
                    irqs,
                );
            }
            return Ok(true);
        }
        if (u64::from(DEVICE_CFG_OFFSET)..u64::from(DEVICE_CFG_OFFSET + DEVICE_CFG_LEN))
            .contains(&offset)
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.device
                .config_write(offset - u64::from(DEVICE_CFG_OFFSET), data);
            return Ok(true);
        }
        if (u64::from(MSIX_TABLE_OFFSET)..u64::from(MSIX_TABLE_OFFSET + 0x1000)).contains(&offset) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let rel = offset - u64::from(MSIX_TABLE_OFFSET);
            Self::write_msix_table(&mut st, rel, data, irqs);
            if let Some(irqs) = irqs {
                st.replay_pending_msix(
                    (rel / 16) as usize,
                    self.msix_enabled.load(Ordering::Acquire),
                    self.msix_func_masked.load(Ordering::Acquire),
                    irqs,
                );
            }
        }
        Ok(true)
    }
}

fn build_virtio_cap(cfg_type: u8, bar: u8, offset: u32, length: u32) -> [u8; 16] {
    let mut cap = [0u8; 16];
    cap[0] = 0x09; // Vendor-specific capability
    cap[2] = 16; // cap_len
    cap[3] = cfg_type;
    cap[4] = bar;
    cap[8..12].copy_from_slice(&offset.to_le_bytes());
    cap[12..16].copy_from_slice(&length.to_le_bytes());
    cap
}

fn build_virtio_shm_cap(bar: u8, shmid: u8, offset: u64, length: u64) -> [u8; 24] {
    let mut cap = [0u8; 24];
    cap[0] = 0x09; // Vendor-specific capability
    cap[2] = 24; // cap_len (`virtio_pci_cap64`)
    cap[3] = VIRTIO_PCI_CAP_SHARED_MEMORY_CFG;
    cap[4] = bar;
    cap[5] = shmid;
    cap[8..12].copy_from_slice(&(offset as u32).to_le_bytes());
    cap[12..16].copy_from_slice(&(length as u32).to_le_bytes());
    cap[16..20].copy_from_slice(&((offset >> 32) as u32).to_le_bytes());
    cap[20..24].copy_from_slice(&((length >> 32) as u32).to_le_bytes());
    cap
}
