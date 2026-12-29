//! Lean `rust-vmm/vhost` backend implementation plugged into [`VirtioPciDevice`].
//!
//! Supports:
//! - `vhost-user` `virtio-net` (`passt --vhost-user`)
//! - `vhost-user` `virtio-fs` (`virtiofsd`)
//! - Kernel `/dev/vhost-vsock` `virtio-vsock`
//!
//! Activation is transactional: any failure rolls back all partially registered
//! `ioeventfd`s and disables any configured vrings.

use std::path::Path;
use std::sync::Arc;

use vhost::vhost_kern::vsock::Vsock as KernVsock;
use vhost::vhost_user::message::{VhostUserConfigFlags, VhostUserProtocolFeatures};
use vhost::vhost_user::{Frontend as VhostUserClient, VhostUserFrontend};
use vhost::vsock::VhostVsock;
use vhost::{VhostBackend as VhostTrait, VringConfigData};
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::EventFd;

use crate::error::{Result, VmmError};
use crate::kvm::IrqRouter;
use crate::memory::DmaMemory;
use crate::virtio::interrupt::InterruptController;
use crate::virtio::pci::{NOTIFY_CFG_OFFSET, NOTIFY_OFF_MULTIPLIER};
use crate::virtio::{
    VIRTIO_DEVICE_FS, VIRTIO_DEVICE_NET, VIRTIO_DEVICE_VSOCK, VIRTIO_F_VERSION_1, VirtQueue,
};

const VHOST_F_LOG_ALL: u64 = 1 << 26;
const VHOST_USER_F_PROTOCOL_FEATURES: u64 = 1 << 30;
const VIRTIO_F_ACCESS_PLATFORM: u64 = 1 << 33;
/// Features that require vIOMMU or dirty-log infrastructure not exposed by Crucible's Q35 bus.
const UNSUPPORTED_VHOST_FEATURES: u64 =
    VHOST_F_LOG_ALL | VHOST_USER_F_PROTOCOL_FEATURES | VIRTIO_F_ACCESS_PLATFORM;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

struct RegisteredKick {
    mmio_addr: u64,
    evt: EventFd,
}

enum VhostKind {
    UserNet {
        client: VhostUserClient,
        mac: [u8; 6],
        backend_features: u64,
        protocol_features: bool,
        supports_config: bool,
    },
    UserFs {
        client: VhostUserClient,
        tag: [u8; 36],
        num_request_queues: u32,
        backend_features: u64,
        protocol_features: bool,
    },
    KernVsock {
        vsock: KernVsock<Arc<GuestMemoryMmap>>,
        guest_cid: u64,
    },
}

/// Out-of-process (`vhost-user`) or in-kernel (`/dev/vhost-vsock`) VirtIO backend.
pub struct VhostBackend {
    kind: VhostKind,
    device_id: u32,
    pci_class: (u8, u8),
    device_features: u64,
    queue_sizes: &'static [u16],
    vhost_queue_count: usize,
    activated: bool,
    kicks: Vec<Option<RegisteredKick>>,
    /// Non-MSI-X fallback `call_fd`s that must be relayed by the transport worker.
    fallback_calls: Vec<Option<EventFd>>,
}

impl VhostBackend {
    /// Connects a `vhost-user` `virtio-net` backend (`passt --vhost-user`).
    pub fn connect_user_net(socket_path: &Path, mac: [u8; 6]) -> Result<Self> {
        let (client, backend_features, protocol_features, supports_config) =
            connect_vhost_user(socket_path, "net")?;
        let features = (backend_features & !UNSUPPORTED_VHOST_FEATURES)
            | VIRTIO_F_VERSION_1
            | VIRTIO_NET_F_MAC
            | VIRTIO_NET_F_STATUS;
        Ok(Self::new(
            VhostKind::UserNet {
                client,
                mac,
                backend_features,
                protocol_features,
                supports_config,
            },
            VIRTIO_DEVICE_NET,
            (0x02, 0x00),
            features,
            &[256, 256],
            2,
        ))
    }

    /// Connects a `vhost-user` `virtio-fs` backend (`virtiofsd`).
    pub fn connect_user_fs(socket_path: &Path, tag_str: &str) -> Result<Self> {
        let (client, backend_features, protocol_features, _) =
            connect_vhost_user(socket_path, "fs")?;
        let features = (backend_features & !UNSUPPORTED_VHOST_FEATURES) | VIRTIO_F_VERSION_1;
        let mut tag = [0u8; 36];
        let src = tag_str.as_bytes();
        tag[..src.len().min(36)].copy_from_slice(&src[..src.len().min(36)]);
        Ok(Self::new(
            VhostKind::UserFs {
                client,
                tag,
                num_request_queues: 1,
                backend_features,
                protocol_features,
            },
            VIRTIO_DEVICE_FS,
            (0x01, 0x80),
            features,
            &[128, 128],
            2,
        ))
    }

    /// Opens kernel `/dev/vhost-vsock` and binds `guest_cid` (must be >= 3).
    pub fn open_kern_vsock(mem: Arc<GuestMemoryMmap>, guest_cid: u64) -> Result<Self> {
        let vsock = KernVsock::new(mem)
            .map_err(|e| VmmError::Config(format!("open /dev/vhost-vsock failed: {e}")))?;
        vsock
            .set_owner()
            .map_err(|e| VmmError::Config(format!("vhost-vsock set_owner failed: {e}")))?;
        let features = (vsock
            .get_features()
            .map_err(|e| VmmError::Config(format!("vhost-vsock get_features failed: {e}")))?
            & !UNSUPPORTED_VHOST_FEATURES)
            | VIRTIO_F_VERSION_1;
        vsock.set_guest_cid(guest_cid).map_err(|e| {
            VmmError::Config(format!("vhost-vsock set_guest_cid({guest_cid}): {e}"))
        })?;
        Ok(Self::new(
            VhostKind::KernVsock { vsock, guest_cid },
            VIRTIO_DEVICE_VSOCK,
            (0x02, 0x80),
            features,
            &[128, 128, 128],
            2, // kernel vhost-vsock handles rx (0) and tx (1); event (2) stays idle
        ))
    }

    fn new(
        kind: VhostKind,
        device_id: u32,
        pci_class: (u8, u8),
        device_features: u64,
        queue_sizes: &'static [u16],
        vhost_queue_count: usize,
    ) -> Self {
        let nq = queue_sizes.len();
        Self {
            kind,
            device_id,
            pci_class,
            device_features,
            queue_sizes,
            vhost_queue_count,
            activated: false,
            kicks: std::iter::repeat_with(|| None).take(nq).collect(),
            fallback_calls: std::iter::repeat_with(|| None).take(nq).collect(),
        }
    }

    pub(crate) fn device_id(&self) -> u32 {
        self.device_id
    }

    pub(crate) fn pci_class(&self) -> (u8, u8) {
        self.pci_class
    }

    pub(crate) fn features(&self) -> u64 {
        self.device_features
    }

    pub(crate) fn queue_max_sizes(&self) -> &[u16] {
        self.queue_sizes
    }

    pub(crate) fn is_activated(&self) -> bool {
        self.activated
    }

    pub(crate) fn config_read(&self, offset: u64, data: &mut [u8]) {
        match &self.kind {
            VhostKind::UserNet { mac, .. } => {
                let mut cfg = [0u8; 16];
                cfg[0..6].copy_from_slice(mac);
                cfg[6..8].copy_from_slice(&1u16.to_le_bytes()); // link up
                cfg[8..10].copy_from_slice(&1u16.to_le_bytes()); // max_virtqueue_pairs
                cfg[10..12].copy_from_slice(&1500u16.to_le_bytes()); // mtu
                copy_cfg(&cfg, offset, data);
            }
            VhostKind::UserFs {
                tag,
                num_request_queues,
                ..
            } => {
                let mut cfg = [0u8; 40];
                cfg[0..36].copy_from_slice(tag);
                cfg[36..40].copy_from_slice(&num_request_queues.to_le_bytes());
                copy_cfg(&cfg, offset, data);
            }
            VhostKind::KernVsock { guest_cid, .. } => {
                copy_cfg(&guest_cid.to_le_bytes(), offset, data);
            }
        }
    }

    pub(crate) fn config_write(&mut self, offset: u64, data: &[u8]) {
        if let VhostKind::UserNet {
            client,
            supports_config: true,
            ..
        } = &mut self.kind
        {
            let _ = client.set_config(offset as u32, VhostUserConfigFlags::WRITABLE, data);
        }
    }

    /// Transactionally activates all ready vhost queues. Returns cloned `(qidx, fallback_call_fd)`
    /// pairs for any queue that could not bind a direct MSI-X `irqfd`.
    pub(crate) fn activate(
        &mut self,
        queues: &[VirtQueue],
        dma: &DmaMemory,
        negotiated_features: u64,
        bar_base: u64,
        irqs: &Arc<IrqRouter>,
        intr: &mut InterruptController,
    ) -> Result<Vec<(usize, EventFd)>> {
        if self.activated {
            return Ok(Vec::new());
        }
        if bar_base == 0 {
            return Err(VmmError::Config("vhost BAR0 is unassigned".into()));
        }
        let regions = dma.vhost_memory_regions();
        if regions.is_empty() {
            return Err(VmmError::Memory("no DMA memory regions for vhost".into()));
        }

        let setup_res = match &mut self.kind {
            VhostKind::UserNet {
                client,
                backend_features,
                protocol_features,
                ..
            }
            | VhostKind::UserFs {
                client,
                backend_features,
                protocol_features,
                ..
            } => {
                let mut acked = negotiated_features & *backend_features;
                if *protocol_features {
                    acked |= VHOST_USER_F_PROTOCOL_FEATURES;
                }
                client
                    .set_features(acked)
                    .and_then(|()| client.set_mem_table(&regions))
            }
            VhostKind::KernVsock { vsock, .. } => vsock
                .set_features(negotiated_features)
                .and_then(|()| vsock.set_mem_table(&regions)),
        };
        if let Err(err) = setup_res {
            return Err(VmmError::Config(format!(
                "vhost set_features/set_mem_table failed: {err}"
            )));
        }

        let mut activated_any = false;
        let mut relays = Vec::new();
        let nq = self.vhost_queue_count.min(queues.len());

        for (qidx, q) in queues.iter().enumerate().take(nq) {
            if !q.ready {
                continue;
            }
            if let Err(err) = self.activate_queue(qidx, q, dma, bar_base, irqs, intr, &mut relays) {
                self.deactivate(Some(irqs));
                return Err(err);
            }
            activated_any = true;
        }

        if !activated_any {
            self.deactivate(Some(irqs));
            return Err(VmmError::Config(
                "vhost activated with no ready queues".into(),
            ));
        }

        if let VhostKind::KernVsock { vsock, .. } = &self.kind
            && let Err(err) = vsock.start()
        {
            self.deactivate(Some(irqs));
            return Err(VmmError::Config(format!("vhost-vsock start failed: {err}")));
        }

        self.activated = true;
        Ok(relays)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "transactional per-queue activation helper"
    )]
    fn activate_queue(
        &mut self,
        qidx: usize,
        q: &VirtQueue,
        dma: &DmaMemory,
        bar_base: u64,
        irqs: &Arc<IrqRouter>,
        intr: &mut InterruptController,
        relays: &mut Vec<(usize, EventFd)>,
    ) -> Result<()> {
        q.validate_rings(dma)?;
        let qsize = usize::from(q.size);
        let desc_hva = dma.get_host_address(q.desc_addr, qsize * 16)?;
        let avail_hva = dma.get_host_address(q.avail_addr, 6 + qsize * 2)?;
        let used_hva = dma.get_host_address(q.used_addr, 6 + qsize * 8)?;

        let kick_fd = EventFd::new(libc::EFD_NONBLOCK)?;
        let mmio_addr = bar_base
            + u64::from(NOTIFY_CFG_OFFSET)
            + (qidx as u64) * u64::from(NOTIFY_OFF_MULTIPLIER);
        irqs.register_ioeventfd(&kick_fd, mmio_addr)?;
        self.kicks[qidx] = Some(RegisteredKick {
            mmio_addr,
            evt: kick_fd,
        });

        let call_fd = if let Some(direct_irqfd) = intr.clone_queue_irqfd(qidx, irqs) {
            direct_irqfd
        } else {
            let fallback = EventFd::new(libc::EFD_NONBLOCK)?;
            relays.push((qidx, fallback.try_clone()?));
            let cloned = fallback.try_clone()?;
            self.fallback_calls[qidx] = Some(fallback);
            cloned
        };

        let kick_ref = &self.kicks[qidx].as_ref().expect("just inserted").evt;
        let vring_hva = VringConfigData {
            queue_max_size: q.max_size,
            queue_size: q.size,
            flags: 0,
            desc_table_addr: desc_hva,
            used_ring_addr: used_hva,
            avail_ring_addr: avail_hva,
            log_addr: None,
        };
        let vring_gpa = VringConfigData {
            queue_max_size: q.max_size,
            queue_size: q.size,
            flags: 0,
            desc_table_addr: q.desc_addr,
            used_ring_addr: q.used_addr,
            avail_ring_addr: q.avail_addr,
            log_addr: None,
        };

        let res = match &mut self.kind {
            VhostKind::UserNet {
                client,
                protocol_features,
                ..
            }
            | VhostKind::UserFs {
                client,
                protocol_features,
                ..
            } => {
                let r = client
                    .set_vring_num(qidx, q.size)
                    .and_then(|()| client.set_vring_base(qidx, 0))
                    .and_then(|()| client.set_vring_addr(qidx, &vring_hva))
                    .and_then(|()| client.set_vring_kick(qidx, kick_ref))
                    .and_then(|()| client.set_vring_call(qidx, &call_fd));
                if *protocol_features {
                    r.and_then(|()| client.set_vring_enable(qidx, true))
                } else {
                    r
                }
            }
            VhostKind::KernVsock { vsock, .. } => vsock
                .set_vring_num(qidx, q.size)
                .and_then(|()| vsock.set_vring_base(qidx, 0))
                .and_then(|()| vsock.set_vring_addr(qidx, &vring_gpa))
                .and_then(|()| vsock.set_vring_kick(qidx, kick_ref))
                .and_then(|()| vsock.set_vring_call(qidx, &call_fd)),
        };

        res.map_err(|e| VmmError::Config(format!("vhost queue {qidx} setup failed: {e}")))
    }

    /// Unconditionally unwinds vrings, `ioeventfd`s, and fallback `call_fd`s.
    pub(crate) fn deactivate(&mut self, irqs: Option<&Arc<IrqRouter>>) {
        let had_any = self.activated || self.kicks.iter().any(Option::is_some);
        if had_any {
            match &mut self.kind {
                VhostKind::UserNet {
                    client,
                    protocol_features: true,
                    ..
                }
                | VhostKind::UserFs {
                    client,
                    protocol_features: true,
                    ..
                } => {
                    for qidx in 0..self.vhost_queue_count {
                        let _ = client.set_vring_enable(qidx, false);
                    }
                }
                VhostKind::KernVsock { vsock, .. } if self.activated => {
                    let _ = vsock.stop();
                }
                _ => {}
            }
        }
        self.activated = false;
        for slot in &mut self.kicks {
            if let Some(reg) = slot.take()
                && let Some(r) = irqs
            {
                let _ = r.unregister_ioeventfd(&reg.evt, reg.mmio_addr);
            }
        }
        for slot in &mut self.fallback_calls {
            *slot = None;
        }
    }
}

fn connect_vhost_user(
    socket_path: &Path,
    label: &str,
) -> Result<(VhostUserClient, u64, bool, bool)> {
    let mut client = VhostUserClient::connect(socket_path, 2)
        .map_err(|e| VmmError::Config(format!("vhost-user {label} connect failed: {e}")))?;
    client
        .set_owner()
        .map_err(|e| VmmError::Config(format!("vhost-user {label} set_owner failed: {e}")))?;
    let backend_features = client
        .get_features()
        .map_err(|e| VmmError::Config(format!("vhost-user {label} get_features failed: {e}")))?;
    let protocol_features = (backend_features & VHOST_USER_F_PROTOCOL_FEATURES) != 0;
    let mut supports_config = false;
    if protocol_features && let Ok(proto) = client.get_protocol_features() {
        let supported = proto
            & (VhostUserProtocolFeatures::MQ
                | VhostUserProtocolFeatures::CONFIG
                | VhostUserProtocolFeatures::STATUS);
        supports_config = supported.contains(VhostUserProtocolFeatures::CONFIG);
        let _ = client.set_protocol_features(supported);
    }
    Ok((client, backend_features, protocol_features, supports_config))
}

fn copy_cfg(cfg: &[u8], offset: u64, data: &mut [u8]) {
    let off = offset as usize;
    for (i, dst) in data.iter_mut().enumerate() {
        *dst = cfg.get(off + i).copied().unwrap_or(0);
    }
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
