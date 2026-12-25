//! VirtIO 1.2 PCIe frontends backed by `rust-vmm/vhost`:
//! - `vhost-user` `virtio-net` (device ID 1) -> `passt --vhost-user`
//! - `vhost-user` `virtio-fs` (device ID 26) -> `virtiofsd`
//! - Kernel `/dev/vhost-vsock` `virtio-vsock` (device ID 19) -> host↔guest `AF_VSOCK`
//!
//! Once the guest sets `DRIVER_OK`, all queue notifications (`KVM_IOEVENTFD`) and
//! completions (`KVM_IRQFD` MSI-X) run directly between KVM and the out-of-process /
//! in-kernel vhost backend with zero VMM vCPU exits and zero VMM polling threads.

use std::path::Path;
use std::sync::Arc;

use vhost::vhost_kern::vsock::Vsock as KernVsock;
use vhost::vhost_user::message::{VhostUserConfigFlags, VhostUserProtocolFeatures};
use vhost::vhost_user::{Frontend as VhostUserClient, VhostUserFrontend};
use vhost::vsock::VhostVsock;
use vhost::{VhostBackend, VhostUserMemoryRegionInfo, VringConfigData};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

use crate::error::{Result, VmmError};
use crate::kvm::IrqRouter;
use crate::memory::GuestMemory;
use crate::pci::{PciEndpoint, PciFunction};
use crate::virtio::pci::{VIRTIO_PCI_BAR_INDEX, VIRTIO_PCI_BAR_SIZE};
use crate::virtio::{
    VIRTIO_DEVICE_FS, VIRTIO_DEVICE_NET, VIRTIO_DEVICE_VSOCK, VIRTIO_F_VERSION_1, VirtQueue,
};

const COMMON_CFG_OFFSET: u32 = 0x0000;
const COMMON_CFG_LEN: u32 = 0x1000;
const NOTIFY_CFG_OFFSET: u32 = 0x1000;
const NOTIFY_CFG_LEN: u32 = 0x1000;
const NOTIFY_OFF_MULTIPLIER: u32 = 4;
const ISR_CFG_OFFSET: u32 = 0x2000;
const ISR_CFG_LEN: u32 = 0x1000;
const DEVICE_CFG_OFFSET: u32 = 0x3000;
const DEVICE_CFG_LEN: u32 = 0x1000;
const MSIX_TABLE_OFFSET: u32 = 0x4000;
const MSIX_PBA_OFFSET: u32 = 0x5000;
const MSIX_MAX_VECTORS: usize = 16;

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;
const VIRTIO_STATUS_DRIVER_OK: u8 = 0x04;
const VHOST_USER_F_PROTOCOL_FEATURES: u64 = 1 << 30;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

#[derive(Debug, Default, Clone, Copy)]
struct MsixEntry {
    msg_addr_lo: u32,
    msg_addr_hi: u32,
    msg_data: u32,
    vector_ctrl: u32,
}

struct RegisteredIoevent {
    mmio_addr: u64,
    evt: EventFd,
}

enum VhostBackendKind {
    UserNet {
        client: VhostUserClient,
        mac: [u8; 6],
        protocol_features: bool,
    },
    UserFs {
        client: VhostUserClient,
        tag: [u8; 36],
        num_request_queues: u32,
        protocol_features: bool,
    },
    KernVsock {
        vsock: KernVsock<Arc<GuestMemoryMmap>>,
        guest_cid: u64,
    },
}

struct CallFdBinding {
    gsi: Option<u32>,
    evt: EventFd,
}

/// VirtIO 1.2 PCIe endpoint delegating its data plane to `vhost-user` or `/dev/vhost-vsock`.
pub struct VhostPciDevice {
    func: PciFunction,
    msix_cap_offset: u8,
    backend: VhostBackendKind,
    device_features: u64,
    driver_features: u64,
    device_feature_select: u32,
    driver_feature_select: u32,
    queues: Vec<VirtQueue>,
    vhost_queue_count: usize,
    queue_msix_vectors: Vec<u16>,
    msix_config_vector: u16,
    queue_select: u16,
    device_status: u8,
    isr_status: u8,
    msix_table: [MsixEntry; MSIX_MAX_VECTORS],
    msix_pba: u64,
    activated: bool,
    ioevents: Vec<Option<RegisteredIoevent>>,
    call_fds: Vec<Option<CallFdBinding>>,
    irqs: Option<Arc<IrqRouter>>,
}

impl Drop for VhostPciDevice {
    fn drop(&mut self) {
        self.deactivate();
    }
}

impl VhostPciDevice {
    /// Connects a `vhost-user` `virtio-net` PCI device to `passt --vhost-user`.
    pub fn new_vhost_user_net(
        slot: u8,
        bar_base: u64,
        irq: u32,
        socket_path: &Path,
        mac: [u8; 6],
    ) -> Result<Self> {
        let mut client = VhostUserClient::connect(socket_path, 2)
            .map_err(|e| VmmError::Config(format!("vhost-user net connect failed: {e}")))?;
        client
            .set_owner()
            .map_err(|e| VmmError::Config(format!("vhost-user net set_owner failed: {e}")))?;
        let mut features = client
            .get_features()
            .map_err(|e| VmmError::Config(format!("vhost-user net get_features failed: {e}")))?;
        let protocol_features = (features & VHOST_USER_F_PROTOCOL_FEATURES) != 0;
        if protocol_features && let Ok(proto) = client.get_protocol_features() {
            let supported = proto
                & (VhostUserProtocolFeatures::MQ
                    | VhostUserProtocolFeatures::CONFIG
                    | VhostUserProtocolFeatures::STATUS);
            let _ = client.set_protocol_features(supported);
        }
        // Advertise VirtIO 1.0+, MAC, and link status; mask out vhost-user internal bit from guest.
        features = (features & !VHOST_USER_F_PROTOCOL_FEATURES)
            | VIRTIO_F_VERSION_1
            | VIRTIO_NET_F_MAC
            | VIRTIO_NET_F_STATUS;

        Ok(Self::build(
            slot,
            bar_base,
            irq,
            0x02,
            0x00,
            VIRTIO_DEVICE_NET,
            features,
            &[256, 256],
            2,
            VhostBackendKind::UserNet {
                client,
                mac,
                protocol_features,
            },
        ))
    }

    /// Connects a `vhost-user` `virtio-fs` PCI device to `virtiofsd`.
    pub fn new_vhost_user_fs(
        slot: u8,
        bar_base: u64,
        irq: u32,
        socket_path: &Path,
        tag_str: &str,
    ) -> Result<Self> {
        let mut client = VhostUserClient::connect(socket_path, 2)
            .map_err(|e| VmmError::Config(format!("vhost-user fs connect failed: {e}")))?;
        client
            .set_owner()
            .map_err(|e| VmmError::Config(format!("vhost-user fs set_owner failed: {e}")))?;
        let mut features = client
            .get_features()
            .map_err(|e| VmmError::Config(format!("vhost-user fs get_features failed: {e}")))?;
        let protocol_features = (features & VHOST_USER_F_PROTOCOL_FEATURES) != 0;
        if protocol_features && let Ok(proto) = client.get_protocol_features() {
            let supported = proto
                & (VhostUserProtocolFeatures::MQ
                    | VhostUserProtocolFeatures::CONFIG
                    | VhostUserProtocolFeatures::STATUS);
            let _ = client.set_protocol_features(supported);
        }
        features = (features & !VHOST_USER_F_PROTOCOL_FEATURES) | VIRTIO_F_VERSION_1;

        let mut tag = [0u8; 36];
        let src = tag_str.as_bytes();
        let copy_len = src.len().min(tag.len());
        tag[..copy_len].copy_from_slice(&src[..copy_len]);

        Ok(Self::build(
            slot,
            bar_base,
            irq,
            0x01,
            0x80,
            VIRTIO_DEVICE_FS,
            features,
            &[128, 128],
            2,
            VhostBackendKind::UserFs {
                client,
                tag,
                num_request_queues: 1,
                protocol_features,
            },
        ))
    }

    /// Opens kernel `/dev/vhost-vsock` and binds `guest_cid` (must be >= 3).
    pub fn new_vhost_vsock(
        slot: u8,
        bar_base: u64,
        irq: u32,
        mem: Arc<GuestMemoryMmap>,
        guest_cid: u64,
    ) -> Result<Self> {
        let vsock = KernVsock::new(mem)
            .map_err(|e| VmmError::Config(format!("open /dev/vhost-vsock failed: {e}")))?;
        vsock
            .set_owner()
            .map_err(|e| VmmError::Config(format!("vhost-vsock set_owner failed: {e}")))?;
        let features = vsock
            .get_features()
            .map_err(|e| VmmError::Config(format!("vhost-vsock get_features failed: {e}")))?
            | VIRTIO_F_VERSION_1;
        vsock.set_guest_cid(guest_cid).map_err(|e| {
            VmmError::Config(format!("vhost-vsock set_guest_cid({guest_cid}): {e}"))
        })?;

        Ok(Self::build(
            slot,
            bar_base,
            irq,
            0x02,
            0x80,
            VIRTIO_DEVICE_VSOCK,
            features,
            &[128, 128, 128],
            2, // kernel vhost-vsock handles queue 0 (rx) and queue 1 (tx)
            VhostBackendKind::KernVsock { vsock, guest_cid },
        ))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal constructor consolidating PCI slot/BAR/IRQ and vhost backend config"
    )]
    fn build(
        slot: u8,
        bar_base: u64,
        irq: u32,
        class: u8,
        subclass: u8,
        device_id: u32,
        device_features: u64,
        queue_sizes: &[u16],
        vhost_queue_count: usize,
        backend: VhostBackendKind,
    ) -> Self {
        let virtio_id = device_id as u16;
        let mut func = PciFunction::new(0, slot, 0, 0x1af4, 0x1040 + virtio_id);
        func.set_class(class, subclass, 0x00, 0x01);
        func.set_subsystem(0x1af4, 0x0040 + virtio_id);
        func.set_interrupt(irq as u8, 1);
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

        let queues: Vec<VirtQueue> = queue_sizes.iter().map(|&s| VirtQueue::new(s)).collect();
        let nq = queues.len();
        let mut msix_table = [MsixEntry::default(); MSIX_MAX_VECTORS];
        for e in &mut msix_table {
            e.vector_ctrl = 1;
        }
        let mut ioevents = Vec::with_capacity(nq);
        ioevents.resize_with(nq, || None);
        let mut call_fds = Vec::with_capacity(nq);
        call_fds.resize_with(nq, || None);

        Self {
            func,
            msix_cap_offset,
            backend,
            device_features,
            driver_features: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            queues,
            vhost_queue_count,
            queue_msix_vectors: vec![VIRTIO_MSI_NO_VECTOR; nq],
            msix_config_vector: VIRTIO_MSI_NO_VECTOR,
            queue_select: 0,
            device_status: 0,
            isr_status: 0,
            msix_table,
            msix_pba: 0,
            activated: false,
            ioevents,
            call_fds,
            irqs: None,
        }
    }

    fn read_device_cfg(&mut self, offset: u64, data: &mut [u8]) {
        match &mut self.backend {
            VhostBackendKind::UserNet { mac, .. } => {
                // virtio_net_config: mac[6], status: u16 (1 = link up), max_virtqueue_pairs: u16 (1), mtu: u16 (1500)
                let mut cfg = [0u8; 16];
                cfg[0..6].copy_from_slice(mac);
                cfg[6..8].copy_from_slice(&1u16.to_le_bytes());
                cfg[8..10].copy_from_slice(&1u16.to_le_bytes());
                cfg[10..12].copy_from_slice(&1500u16.to_le_bytes());
                copy_cfg(&cfg, offset, data);
            }
            VhostBackendKind::UserFs {
                tag,
                num_request_queues,
                ..
            } => {
                let mut cfg = [0u8; 40];
                cfg[0..36].copy_from_slice(tag);
                cfg[36..40].copy_from_slice(&num_request_queues.to_le_bytes());
                copy_cfg(&cfg, offset, data);
            }
            VhostBackendKind::KernVsock { guest_cid, .. } => {
                let cfg = guest_cid.to_le_bytes();
                copy_cfg(&cfg, offset, data);
            }
        }
    }

    fn activate(&mut self, mem: &Arc<GuestMemory>, irqs: &Arc<IrqRouter>) {
        if self.activated {
            return;
        }
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 {
            return;
        }

        let mut regions = Vec::new();
        for region in mem.mmap().iter() {
            if let Ok(info) = VhostUserMemoryRegionInfo::from_guest_region(region) {
                regions.push(info);
            }
        }
        if regions.is_empty() {
            return;
        }

        let acked_guest = self.driver_features & self.device_features;
        let setup_res = match &mut self.backend {
            VhostBackendKind::UserNet {
                client,
                protocol_features,
                ..
            }
            | VhostBackendKind::UserFs {
                client,
                protocol_features,
                ..
            } => {
                // Preserve VHOST_USER_F_PROTOCOL_FEATURES for the vhost-user backend so
                // `SET_VRING_ENABLE` and protocol-feature commands remain valid.
                let backend_acked = if *protocol_features {
                    acked_guest | VHOST_USER_F_PROTOCOL_FEATURES
                } else {
                    acked_guest
                };
                client
                    .set_features(backend_acked)
                    .and_then(|()| client.set_mem_table(&regions))
            }
            VhostBackendKind::KernVsock { vsock, .. } => vsock
                .set_features(acked_guest)
                .and_then(|()| vsock.set_mem_table(&regions)),
        };
        if setup_res.is_err() {
            return;
        }

        self.irqs = Some(Arc::clone(irqs));
        let mut all_ok = true;
        let mut activated_any = false;

        for qidx in 0..self.vhost_queue_count.min(self.queues.len()) {
            let q = &self.queues[qidx];
            if !q.ready || q.size == 0 {
                continue;
            }
            // Translate GPA ring addresses into frontend userspace virtual addresses (HVA)
            // as required by vhost-user SET_VRING_ADDR and Linux VHOST_SET_VRING_ADDR.
            let (Ok(desc_hva), Ok(avail_hva), Ok(used_hva)) = (
                mem.mmap().get_host_address(GuestAddress(q.desc_addr)),
                mem.mmap().get_host_address(GuestAddress(q.avail_addr)),
                mem.mmap().get_host_address(GuestAddress(q.used_addr)),
            ) else {
                all_ok = false;
                break;
            };

            let Ok(kick_fd) = EventFd::new(libc::EFD_NONBLOCK) else {
                all_ok = false;
                break;
            };
            let mmio_addr = bar_base
                + u64::from(NOTIFY_CFG_OFFSET)
                + (qidx as u64) * u64::from(NOTIFY_OFF_MULTIPLIER);
            if irqs.register_ioeventfd(&kick_fd, mmio_addr).is_err() {
                all_ok = false;
                break;
            }

            let Some(call_binding) = self.allocate_call_fd(qidx, irqs) else {
                let _ = irqs.unregister_ioeventfd(&kick_fd, mmio_addr);
                all_ok = false;
                break;
            };

            let vring_cfg = VringConfigData {
                queue_max_size: q.max_size,
                queue_size: q.size,
                flags: 0,
                desc_table_addr: desc_hva as u64,
                used_ring_addr: used_hva as u64,
                avail_ring_addr: avail_hva as u64,
                log_addr: None,
            };

            let q_res = match &mut self.backend {
                VhostBackendKind::UserNet {
                    client,
                    protocol_features,
                    ..
                }
                | VhostBackendKind::UserFs {
                    client,
                    protocol_features,
                    ..
                } => {
                    let r = client
                        .set_vring_num(qidx, q.size)
                        .and_then(|()| client.set_vring_base(qidx, 0))
                        .and_then(|()| client.set_vring_addr(qidx, &vring_cfg))
                        .and_then(|()| client.set_vring_kick(qidx, &kick_fd))
                        .and_then(|()| client.set_vring_call(qidx, &call_binding.evt));
                    if *protocol_features {
                        r.and_then(|()| client.set_vring_enable(qidx, true))
                    } else {
                        r
                    }
                }
                VhostBackendKind::KernVsock { vsock, .. } => vsock
                    .set_vring_num(qidx, q.size)
                    .and_then(|()| vsock.set_vring_base(qidx, 0))
                    .and_then(|()| vsock.set_vring_addr(qidx, &vring_cfg))
                    .and_then(|()| vsock.set_vring_kick(qidx, &kick_fd))
                    .and_then(|()| vsock.set_vring_call(qidx, &call_binding.evt)),
            };

            if q_res.is_ok() {
                self.ioevents[qidx] = Some(RegisteredIoevent {
                    mmio_addr,
                    evt: kick_fd,
                });
                self.call_fds[qidx] = Some(call_binding);
                activated_any = true;
            } else {
                let _ = irqs.unregister_ioeventfd(&kick_fd, mmio_addr);
                if let Some(gsi) = call_binding.gsi {
                    irqs.release_msi_gsi(gsi, Some(&call_binding.evt));
                }
                all_ok = false;
                break;
            }
        }

        if !all_ok || !activated_any {
            self.deactivate();
            return;
        }

        if let VhostBackendKind::KernVsock { vsock, .. } = &self.backend
            && vsock.start().is_err()
        {
            self.deactivate();
            return;
        }
        self.activated = true;
    }

    fn allocate_call_fd(&self, qidx: usize, irqs: &IrqRouter) -> Option<CallFdBinding> {
        let (msix_enabled, _) = self.func.msix_control(self.msix_cap_offset);
        if msix_enabled {
            let vec = self
                .queue_msix_vectors
                .get(qidx)
                .copied()
                .unwrap_or(VIRTIO_MSI_NO_VECTOR);
            if vec != VIRTIO_MSI_NO_VECTOR && usize::from(vec) < MSIX_MAX_VECTORS {
                let entry = self.msix_table[usize::from(vec)];
                let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
                if addr != 0
                    && let Ok((gsi, irqfd)) = irqs.allocate_msi_irqfd(addr, entry.msg_data)
                {
                    return Some(CallFdBinding {
                        gsi: Some(gsi),
                        evt: irqfd,
                    });
                }
            }
        }
        EventFd::new(libc::EFD_NONBLOCK)
            .ok()
            .map(|evt| CallFdBinding { gsi: None, evt })
    }

    fn deactivate(&mut self) {
        if self.activated {
            match &mut self.backend {
                VhostBackendKind::UserNet {
                    client,
                    protocol_features,
                    ..
                }
                | VhostBackendKind::UserFs {
                    client,
                    protocol_features,
                    ..
                } => {
                    if *protocol_features {
                        for qidx in 0..self.vhost_queue_count {
                            let _ = client.set_vring_enable(qidx, false);
                        }
                    }
                }
                VhostBackendKind::KernVsock { vsock, .. } => {
                    let _ = vsock.stop();
                }
            }
            self.activated = false;
        }
        for slot in &mut self.ioevents {
            if let Some(reg) = slot.take()
                && let Some(irqs) = &self.irqs
            {
                let _ = irqs.unregister_ioeventfd(&reg.evt, reg.mmio_addr);
            }
        }
        for slot in &mut self.call_fds {
            if let Some(binding) = slot.take()
                && let (Some(gsi), Some(irqs)) = (binding.gsi, &self.irqs)
            {
                irqs.release_msi_gsi(gsi, Some(&binding.evt));
            }
        }
    }
}

impl PciEndpoint for VhostPciDevice {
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
            self.deactivate();
        }
    }

    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> bool {
        let bar_base = self.func.bar64_addr(VIRTIO_PCI_BAR_INDEX);
        if bar_base == 0 || addr < bar_base || addr >= bar_base + VIRTIO_PCI_BAR_SIZE {
            return false;
        }
        let offset = addr - bar_base;
        if offset < u64::from(COMMON_CFG_OFFSET + COMMON_CFG_LEN) {
            let qidx = usize::from(self.queue_select);
            let q = self.queues.get(qidx);
            let val_u64: u64 = match offset {
                0x00 => u64::from(self.device_feature_select),
                0x04 => {
                    if self.device_feature_select == 0 {
                        self.device_features & 0xffff_ffff
                    } else {
                        self.device_features >> 32
                    }
                }
                0x08 => u64::from(self.driver_feature_select),
                0x0c => {
                    if self.driver_feature_select == 0 {
                        self.driver_features & 0xffff_ffff
                    } else {
                        self.driver_features >> 32
                    }
                }
                0x10 => u64::from(self.msix_config_vector),
                0x12 => self.queues.len() as u64,
                0x14 => u64::from(self.device_status),
                0x15 => 0, // config_generation
                0x16 => u64::from(self.queue_select),
                0x18 => q.map_or(0, |q| u64::from(q.size)),
                0x1a => self
                    .queue_msix_vectors
                    .get(qidx)
                    .copied()
                    .map_or(u64::from(VIRTIO_MSI_NO_VECTOR), u64::from),
                0x1c => q.map_or(0, |q| u64::from(q.ready)),
                0x1e => u64::from(self.queue_select),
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
        } else if (u64::from(ISR_CFG_OFFSET)..u64::from(ISR_CFG_OFFSET + ISR_CFG_LEN))
            .contains(&offset)
        {
            if let Some(first) = data.first_mut() {
                *first = self.isr_status;
                self.isr_status = 0;
            }
            for b in data.iter_mut().skip(1) {
                *b = 0;
            }
        } else if (u64::from(DEVICE_CFG_OFFSET)..u64::from(DEVICE_CFG_OFFSET + DEVICE_CFG_LEN))
            .contains(&offset)
        {
            self.read_device_cfg(offset - u64::from(DEVICE_CFG_OFFSET), data);
        } else if (u64::from(MSIX_TABLE_OFFSET)..u64::from(MSIX_TABLE_OFFSET + 0x1000))
            .contains(&offset)
        {
            let rel = offset - u64::from(MSIX_TABLE_OFFSET);
            let idx = (rel / 16) as usize;
            let field = (rel % 16) as usize;
            if let Some(entry) = self.msix_table.get(idx) {
                let mut raw = [0u8; 16];
                raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
                raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
                raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
                raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
                copy_cfg(&raw, field as u64, data);
            } else {
                data.fill(0);
            }
        } else if (u64::from(MSIX_PBA_OFFSET)..u64::from(MSIX_PBA_OFFSET + 0x1000))
            .contains(&offset)
        {
            copy_cfg(
                &self.msix_pba.to_le_bytes(),
                offset - u64::from(MSIX_PBA_OFFSET),
                data,
            );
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
            let mut buf = [0u8; 8];
            let n = data.len().min(8);
            buf[..n].copy_from_slice(&data[..n]);
            let val = u64::from_le_bytes(buf);
            let qidx = usize::from(self.queue_select);

            match offset {
                0x00 => self.device_feature_select = val as u32,
                0x08 => self.driver_feature_select = val as u32,
                0x0c => {
                    if self.driver_feature_select == 0 {
                        self.driver_features =
                            (self.driver_features & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                    } else {
                        self.driver_features = (self.driver_features & 0x0000_0000_ffff_ffff)
                            | ((val & 0xffff_ffff) << 32);
                    }
                }
                0x10 => self.msix_config_vector = val as u16,
                0x14 => {
                    self.device_status = val as u8;
                    if self.device_status == 0 {
                        self.deactivate();
                        for q in &mut self.queues {
                            q.ready = false;
                            q.size = q.max_size;
                            q.next_avail = 0;
                            q.next_used = 0;
                        }
                    } else if (self.device_status & VIRTIO_STATUS_DRIVER_OK) != 0
                        && let Some(irqs) = irqs
                    {
                        self.activate(mem, irqs);
                    }
                }
                0x16 => self.queue_select = val as u16,
                0x18 => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        q.size = (val as u16).min(q.max_size);
                    }
                }
                0x1a => {
                    if let Some(v) = self.queue_msix_vectors.get_mut(qidx) {
                        *v = val as u16;
                    }
                }
                0x1c => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        q.ready = (val as u16) != 0;
                    }
                }
                0x20 => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        if data.len() == 8 {
                            q.desc_addr = val;
                        } else {
                            q.desc_addr =
                                (q.desc_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                        }
                    }
                }
                0x24 => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        q.desc_addr =
                            (q.desc_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                    }
                }
                0x28 => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        if data.len() == 8 {
                            q.avail_addr = val;
                        } else {
                            q.avail_addr =
                                (q.avail_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                        }
                    }
                }
                0x2c => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        q.avail_addr =
                            (q.avail_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                    }
                }
                0x30 => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        if data.len() == 8 {
                            q.used_addr = val;
                        } else {
                            q.used_addr =
                                (q.used_addr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff);
                        }
                    }
                }
                0x34 => {
                    if let Some(q) = self.queues.get_mut(qidx) {
                        q.used_addr =
                            (q.used_addr & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
                    }
                }
                _ => {}
            }
            return Ok(true);
        }

        if (u64::from(DEVICE_CFG_OFFSET)..u64::from(DEVICE_CFG_OFFSET + DEVICE_CFG_LEN))
            .contains(&offset)
        {
            if let VhostBackendKind::UserNet { client, .. } = &mut self.backend {
                let _ = client.set_config(
                    (offset - u64::from(DEVICE_CFG_OFFSET)) as u32,
                    VhostUserConfigFlags::WRITABLE,
                    data,
                );
            }
            return Ok(true);
        }

        if (u64::from(MSIX_TABLE_OFFSET)..u64::from(MSIX_TABLE_OFFSET + 0x1000)).contains(&offset) {
            let rel = offset - u64::from(MSIX_TABLE_OFFSET);
            let idx = (rel / 16) as usize;
            let field = (rel % 16) as usize;
            if let Some(entry) = self.msix_table.get_mut(idx) {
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
                let new_addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
                let new_data = entry.msg_data;
                if new_addr != 0
                    && let Some(irqs) = irqs
                {
                    for (qidx, &vec) in self.queue_msix_vectors.iter().enumerate() {
                        if usize::from(vec) == idx
                            && let Some(Some(binding)) = self.call_fds.get(qidx)
                            && let Some(gsi) = binding.gsi
                        {
                            let _ = irqs.update_msi_route(gsi, new_addr, new_data);
                        }
                    }
                }
            }
        }
        Ok(true)
    }
}

fn copy_cfg(cfg: &[u8], offset: u64, data: &mut [u8]) {
    let off = offset as usize;
    for (i, dst) in data.iter_mut().enumerate() {
        *dst = cfg.get(off + i).copied().unwrap_or(0);
    }
}

fn build_virtio_cap(cfg_type: u8, bar: u8, offset: u32, length: u32) -> [u8; 16] {
    let mut cap = [0u8; 16];
    cap[0] = 0x09;
    cap[2] = 16;
    cap[3] = cfg_type;
    cap[4] = bar;
    cap[8..12].copy_from_slice(&offset.to_le_bytes());
    cap[12..16].copy_from_slice(&length.to_le_bytes());
    cap
}

/// Derives a deterministic locally-administered unicast MAC (`52:54:00:xx:xx:xx`) from a VM name.
pub fn derive_vm_mac(vm_name: &str) -> [u8; 6] {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in vm_name.as_bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    [
        0x52,
        0x54,
        0x00,
        ((hash >> 16) & 0xff) as u8,
        ((hash >> 8) & 0xff) as u8,
        (hash & 0xff) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vhost_vsock_device_opens_kernel_backend_when_available() {
        if !Path::new("/dev/vhost-vsock").exists() {
            return;
        }
        let mem = GuestMemory::new(2 * 1024 * 1024).unwrap();
        let mmap = Arc::new(
            GuestMemoryMmap::from_ranges(&[(vm_memory::GuestAddress(0), 1024 * 1024)]).unwrap(),
        );
        let _ = mem;
        if let Ok(dev) = VhostPciDevice::new_vhost_vsock(5, 0x8004_0000, 12, mmap, 42) {
            assert_eq!(dev.bdf(), (0, 5, 0));
            // Device ID = 0x1040 + 19 (vsock) = 0x1053
            assert_eq!(dev.config_read(0x00), 0x1053_1af4);
        }
    }
}
