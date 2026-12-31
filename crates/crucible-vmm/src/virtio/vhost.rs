//! Lean `rust-vmm/vhost` backend implementation plugged into [`VirtioPciDevice`].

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
    copy_cfg,
};

const VHOST_F_LOG_ALL: u64 = 1 << 26;
const VHOST_USER_F_PROTOCOL_FEATURES: u64 = 1 << 30;
const VIRTIO_F_ACCESS_PLATFORM: u64 = 1 << 33;
const UNSUPPORTED_VHOST_FEATURES: u64 =
    VHOST_F_LOG_ALL | VHOST_USER_F_PROTOCOL_FEATURES | VIRTIO_F_ACCESS_PLATFORM;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

struct RegisteredKick {
    mmio_addr: u64,
    evt: EventFd,
}

struct VhostUserState {
    client: VhostUserClient,
    backend_features: u64,
    protocol_features: bool,
    supports_config: bool,
}

enum VhostKind {
    User {
        user: VhostUserState,
        cfg: Vec<u8>,
    },
    KernVsock {
        vsock: KernVsock<Arc<GuestMemoryMmap>>,
        guest_cid: u64,
    },
}

pub struct VhostBackend {
    kind: VhostKind,
    device_id: u32,
    pci_class: (u8, u8),
    device_features: u64,
    queue_sizes: &'static [u16],
    vhost_queue_count: usize,
    activated: bool,
    kicks: Vec<Option<RegisteredKick>>,
    fallback_calls: Vec<Option<EventFd>>,
}

impl VhostBackend {
    pub fn connect_user_net(socket_path: &Path, mac: [u8; 6]) -> Result<Self> {
        let user = connect_vhost_user(socket_path, "net")?;
        let features = (user.backend_features & !UNSUPPORTED_VHOST_FEATURES)
            | VIRTIO_F_VERSION_1
            | VIRTIO_NET_F_MAC
            | VIRTIO_NET_F_STATUS;
        let mut cfg = vec![0u8; 16];
        cfg[0..6].copy_from_slice(&mac);
        cfg[6..8].copy_from_slice(&1u16.to_le_bytes());
        cfg[8..10].copy_from_slice(&1u16.to_le_bytes());
        cfg[10..12].copy_from_slice(&1500u16.to_le_bytes());
        Ok(Self::new(
            VhostKind::User { user, cfg },
            VIRTIO_DEVICE_NET,
            (0x02, 0x00),
            features,
            &[256, 256],
            2,
        ))
    }

    pub fn connect_user_fs(socket_path: &Path, tag_str: &str) -> Result<Self> {
        let user = connect_vhost_user(socket_path, "fs")?;
        let features = (user.backend_features & !UNSUPPORTED_VHOST_FEATURES) | VIRTIO_F_VERSION_1;
        let mut cfg = vec![0u8; 40];
        let src = tag_str.as_bytes();
        cfg[..src.len().min(36)].copy_from_slice(&src[..src.len().min(36)]);
        cfg[36..40].copy_from_slice(&1u32.to_le_bytes());
        Ok(Self::new(
            VhostKind::User { user, cfg },
            VIRTIO_DEVICE_FS,
            (0x01, 0x80),
            features,
            &[128, 128],
            2,
        ))
    }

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
            2,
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
            VhostKind::User { cfg, .. } => copy_cfg(cfg, offset, data),
            VhostKind::KernVsock { guest_cid, .. } => {
                copy_cfg(&guest_cid.to_le_bytes(), offset, data)
            }
        }
    }

    pub(crate) fn config_write(&mut self, offset: u64, data: &[u8]) {
        if let VhostKind::User { user, .. } = &mut self.kind
            && user.supports_config
        {
            let _ = user
                .client
                .set_config(offset as u32, VhostUserConfigFlags::WRITABLE, data);
        }
    }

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
            VhostKind::User { user, .. } => {
                let mut acked = negotiated_features & user.backend_features;
                if user.protocol_features {
                    acked |= VHOST_USER_F_PROTOCOL_FEATURES;
                }
                user.client
                    .set_features(acked)
                    .and_then(|()| user.client.set_mem_table(&regions))
            }
            VhostKind::KernVsock { vsock, .. } => vsock
                .set_features(negotiated_features)
                .and_then(|()| vsock.set_mem_table(&regions)),
        };
        setup_res.map_err(|e| {
            VmmError::Config(format!("vhost set_features/set_mem_table failed: {e}"))
        })?;

        let (mut activated_any, mut relays) = (false, Vec::new());
        for (qidx, q) in queues
            .iter()
            .enumerate()
            .take(self.vhost_queue_count.min(queues.len()))
        {
            if !q.ready() {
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
        let kick_fd = EventFd::new(libc::EFD_NONBLOCK)?;
        let mmio_addr = bar_base
            + u64::from(NOTIFY_CFG_OFFSET)
            + (qidx as u64) * u64::from(NOTIFY_OFF_MULTIPLIER);
        irqs.register_ioeventfd(&kick_fd, mmio_addr)?;
        self.kicks[qidx] = Some(RegisteredKick {
            mmio_addr,
            evt: kick_fd,
        });

        let call_fd = if let Some(direct) = intr.clone_queue_irqfd(qidx, irqs) {
            direct
        } else {
            let fb = EventFd::new(libc::EFD_NONBLOCK)?;
            relays.push((qidx, fb.try_clone()?));
            let cloned = fb.try_clone()?;
            self.fallback_calls[qidx] = Some(fb);
            cloned
        };
        let kick_ref = &self.kicks[qidx].as_ref().expect("just inserted").evt;
        let qsize = usize::from(q.size());

        let res = match &mut self.kind {
            VhostKind::User { user, .. } => {
                let vring = VringConfigData {
                    queue_max_size: q.max_size(),
                    queue_size: q.size(),
                    flags: 0,
                    desc_table_addr: dma.get_host_address(q.desc_addr(), qsize * 16)?,
                    used_ring_addr: dma.get_host_address(q.used_addr(), 6 + qsize * 8)?,
                    avail_ring_addr: dma.get_host_address(q.avail_addr(), 6 + qsize * 2)?,
                    log_addr: None,
                };
                configure_vring(&mut user.client, qidx, q.size(), &vring, kick_ref, &call_fd)
                    .and_then(|()| {
                        if user.protocol_features {
                            user.client.set_vring_enable(qidx, true)
                        } else {
                            Ok(())
                        }
                    })
            }
            VhostKind::KernVsock { vsock, .. } => {
                let vring = VringConfigData {
                    queue_max_size: q.max_size(),
                    queue_size: q.size(),
                    flags: 0,
                    desc_table_addr: q.desc_addr(),
                    used_ring_addr: q.used_addr(),
                    avail_ring_addr: q.avail_addr(),
                    log_addr: None,
                };
                configure_vring(vsock, qidx, q.size(), &vring, kick_ref, &call_fd)
            }
        };
        res.map_err(|e| VmmError::Config(format!("vhost queue {qidx} setup failed: {e}")))
    }

    pub(crate) fn deactivate(&mut self, irqs: Option<&Arc<IrqRouter>>) {
        if self.activated || self.kicks.iter().any(Option::is_some) {
            match &mut self.kind {
                VhostKind::User { user, .. } if user.protocol_features => {
                    for qidx in 0..self.vhost_queue_count {
                        let _ = user.client.set_vring_enable(qidx, false);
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

fn configure_vring<B: VhostTrait>(
    backend: &mut B,
    qidx: usize,
    qsize: u16,
    vring: &VringConfigData,
    kick: &EventFd,
    call: &EventFd,
) -> std::result::Result<(), vhost::Error> {
    backend
        .set_vring_num(qidx, qsize)
        .and_then(|()| backend.set_vring_base(qidx, 0))
        .and_then(|()| backend.set_vring_addr(qidx, vring))
        .and_then(|()| backend.set_vring_kick(qidx, kick))
        .and_then(|()| backend.set_vring_call(qidx, call))
}

fn connect_vhost_user(socket_path: &Path, label: &str) -> Result<VhostUserState> {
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
    Ok(VhostUserState {
        client,
        backend_features,
        protocol_features,
        supports_config,
    })
}

pub fn derive_vm_mac(vm_name: &str) -> [u8; 6] {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in vm_name.as_bytes() {
        hash = (hash ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    [
        0x52,
        0x54,
        0x00,
        (hash >> 16) as u8,
        (hash >> 8) as u8,
        hash as u8,
    ]
}
