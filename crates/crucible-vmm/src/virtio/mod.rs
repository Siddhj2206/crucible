pub mod blk;
pub mod gpu;
pub mod input;
pub mod pci;
pub mod scsi;
pub mod snd;
pub mod vhost_pci;
pub mod virgl;

use std::fs::File;
use std::io::Read;
use std::os::fd::RawFd;

use crate::error::Result;
use crate::memory::GuestMemory;

/// Base guest physical address for VirtIO-MMIO v2 devices (4 KiB per slot).
pub const VIRTIO_MMIO_BASE: u64 = 0xd000_0000;
pub const VIRTIO_MMIO_STRIDE: u64 = 0x1000;
pub const VIRTIO_MMIO_IRQ_BASE: u32 = 5;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION: u32 = 2; // Modern VirtIO 1.1+
const VIRTIO_VENDOR_CRUCIBLE: u32 = 0x4352_5543; // "CRUC"

pub const VIRTIO_DEVICE_NET: u32 = 1;
pub const VIRTIO_DEVICE_BLK: u32 = 2;
pub const VIRTIO_DEVICE_CONSOLE: u32 = 3;
pub const VIRTIO_DEVICE_RNG: u32 = 4;
pub const VIRTIO_DEVICE_SCSI: u32 = 8;
pub const VIRTIO_DEVICE_GPU: u32 = 16;
pub const VIRTIO_DEVICE_INPUT: u32 = 18;
pub const VIRTIO_DEVICE_VSOCK: u32 = 19;
pub const VIRTIO_DEVICE_SND: u32 = 25;
pub const VIRTIO_DEVICE_FS: u32 = 26;

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

/// A single split-virtqueue descriptor chain entry.
#[derive(Debug, Clone, Copy)]
pub struct VirtqDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

/// Split-virtqueue state tracked by the MMIO transport.
#[derive(Debug, Default)]
pub struct VirtQueue {
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    pub next_avail: u16,
    pub next_used: u16,
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ..Default::default()
        }
    }

    /// Pops the next available descriptor chain head from the guest's avail ring.
    pub fn pop_avail(&mut self, mem: &GuestMemory) -> Result<Option<(u16, Vec<VirtqDesc>)>> {
        if !self.ready || self.size == 0 {
            return Ok(None);
        }
        let avail_idx = mem.read_u16(self.avail_addr + 2)?;
        if avail_idx == self.next_avail {
            return Ok(None);
        }

        let ring_slot = u64::from(self.next_avail % self.size);
        let head = mem.read_u16(self.avail_addr + 4 + ring_slot * 2)?;
        self.next_avail = self.next_avail.wrapping_add(1);

        let mut chain = Vec::new();
        let mut table_addr = self.desc_addr;
        let mut max_steps = self.size;
        let mut steps = 0u16;
        let mut idx = head;
        while steps < max_steps {
            steps += 1;
            let base = table_addr + u64::from(idx) * 16;
            let desc = VirtqDesc {
                addr: mem.read_u64(base)?,
                len: mem.read_u32(base + 8)?,
                flags: mem.read_u16(base + 12)?,
                next: mem.read_u16(base + 14)?,
            };
            if (desc.flags & VIRTQ_DESC_F_INDIRECT) != 0 && table_addr == self.desc_addr {
                // Follow indirect descriptor table once.
                table_addr = desc.addr;
                max_steps = (desc.len / 16).min(1024) as u16;
                steps = 0;
                idx = 0;
                continue;
            }
            let has_next = (desc.flags & VIRTQ_DESC_F_NEXT) != 0;
            let next_idx = desc.next;
            chain.push(desc);
            if !has_next {
                break;
            }
            idx = next_idx;
        }
        Ok(Some((head, chain)))
    }

    /// Publishes a completed descriptor chain into the guest's used ring.
    pub fn push_used(&mut self, mem: &GuestMemory, head: u16, written_len: u32) -> Result<()> {
        let ring_slot = u64::from(self.next_used % self.size);
        let elem_addr = self.used_addr + 4 + ring_slot * 8;
        mem.write_u32(elem_addr, u32::from(head))?;
        mem.write_u32(elem_addr + 4, written_len)?;
        self.next_used = self.next_used.wrapping_add(1);
        mem.write_u16(self.used_addr + 2, self.next_used)?;
        Ok(())
    }
}

/// Signals returned by [`VirtioDevice::poll_host_events`] after handling a host wake.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostEventWake {
    /// Bitmask of virtqueue indices that need an interrupt (`1 << qidx`).
    pub queue_irqs: u8,
    /// Set to `true` to bump `config_generation` and fire a config-change IRQ.
    pub config_changed: bool,
}

/// Trait implemented by VirtIO 1.1+ devices plugged into MMIO or PCI transports.
pub trait VirtioDevice: Send {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }
    fn queue_max_sizes(&self) -> &[u16];
    /// Reads device-specific configuration space bytes starting at `offset`.
    fn config_read(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }
    /// Writes device-specific configuration space bytes starting at `offset`.
    fn config_write(&mut self, _offset: u64, _data: &[u8]) {}
    /// Resets device state when the guest writes 0 to `device_status`.
    fn reset(&mut self) {}
    /// Optional non-blocking `EventFd` raw descriptor that wakes the PCI worker
    /// thread when host-side events (input, display resize) need guest delivery.
    fn host_wake_fd(&self) -> Option<RawFd> {
        None
    }
    /// Optional external non-`EventFd` poll descriptors (such as `virgl_renderer_get_poll_fd()`)
    /// monitored by the PCI worker epoll loop without `read(8)` draining; readiness invokes
    /// [`Self::poll_host_events`].
    fn extra_poll_fds(&self) -> Vec<RawFd> {
        Vec::new()
    }
    /// Handles a host-side wake event from [`Self::host_wake_fd`].
    fn poll_host_events(
        &mut self,
        _queues: &mut [VirtQueue],
        _mem: &GuestMemory,
    ) -> Result<HostEventWake> {
        Ok(HostEventWake::default())
    }
    /// Processes newly queued descriptors on `queue_idx`. Returns `true` if an IRQ should fire.
    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &GuestMemory,
    ) -> Result<bool>;
}

/// Modern VirtIO-MMIO v2 transport wrapping any `VirtioDevice`.
pub struct VirtioMmioTransport {
    device: Box<dyn VirtioDevice>,
    queues: Vec<VirtQueue>,
    queue_sel: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    status: u32,
    interrupt_status: u32,
    pub base_addr: u64,
    pub irq: u32,
}

impl VirtioMmioTransport {
    pub fn new(device: Box<dyn VirtioDevice>, base_addr: u64, irq: u32) -> Self {
        let queues = device
            .queue_max_sizes()
            .iter()
            .map(|&max| VirtQueue::new(max))
            .collect();
        Self {
            device,
            queues,
            queue_sel: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            status: 0,
            interrupt_status: 0,
            base_addr,
            irq,
        }
    }

    /// Formats the Linux `virtio_mmio.device=` kernel command-line parameter for this slot.
    pub fn kernel_cmdline_arg(&self) -> String {
        format!("virtio_mmio.device=4K@{:#x}:{}", self.base_addr, self.irq)
    }

    pub fn read(&self, offset: u64) -> u32 {
        match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => self.device.device_id(),
            0x00c => VIRTIO_VENDOR_CRUCIBLE,
            0x010 => {
                let features = self.device.features();
                if self.device_features_sel == 0 {
                    features as u32
                } else {
                    (features >> 32) as u32
                }
            }
            0x034 => self
                .queues
                .get(self.queue_sel as usize)
                .map_or(0, |q| u32::from(q.max_size)),
            0x044 => self
                .queues
                .get(self.queue_sel as usize)
                .map_or(0, |q| u32::from(q.ready)),
            0x060 => self.interrupt_status,
            0x070 => self.status,
            0x0fc => 0, // ConfigGeneration
            _ => 0,
        }
    }

    /// Handles a 32-bit MMIO register write. Returns `true` if `self.irq` should be pulsed.
    pub fn write(&mut self, offset: u64, val: u32, mem: &GuestMemory) -> Result<bool> {
        let mut raise_irq = false;
        match offset {
            0x014 => self.device_features_sel = val,
            0x020 => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff_0000_0000) | u64::from(val);
                } else {
                    self.driver_features =
                        (self.driver_features & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x024 => self.driver_features_sel = val,
            0x030 => self.queue_sel = val,
            0x038 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.size = (val as u16).min(q.max_size);
                }
            }
            0x044 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.ready = val != 0;
                }
            }
            0x050 => {
                // QueueNotify
                let qidx = val as usize;
                if let Some(q) = self.queues.get_mut(qidx)
                    && self.device.process_queue(qidx, q, mem)?
                {
                    self.interrupt_status |= 0x01; // Used buffer notification
                    raise_irq = true;
                }
            }
            0x064 => self.interrupt_status &= !val,
            0x070 => {
                self.status = val;
                if val == 0 {
                    self.interrupt_status = 0;
                    for q in &mut self.queues {
                        q.ready = false;
                        q.next_avail = 0;
                        q.next_used = 0;
                    }
                }
            }
            0x080 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.desc_addr = (q.desc_addr & 0xffff_ffff_0000_0000) | u64::from(val);
                }
            }
            0x084 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.desc_addr = (q.desc_addr & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x090 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.avail_addr = (q.avail_addr & 0xffff_ffff_0000_0000) | u64::from(val);
                }
            }
            0x094 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.avail_addr = (q.avail_addr & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
                }
            }
            0x0a0 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.used_addr = (q.used_addr & 0xffff_ffff_0000_0000) | u64::from(val);
                }
            }
            0x0a4 => {
                if let Some(q) = self.queues.get_mut(self.queue_sel as usize) {
                    q.used_addr = (q.used_addr & 0x0000_0000_ffff_ffff) | (u64::from(val) << 32);
                }
            }
            _ => {}
        }
        Ok(raise_irq)
    }
}

/// VirtIO Entropy (`virtio-rng`, device ID 4) backed by host `/dev/urandom`.
pub struct VirtioRng {
    urandom: File,
}

impl VirtioRng {
    pub fn new() -> Result<Self> {
        let urandom = File::open("/dev/urandom")?;
        Ok(Self { urandom })
    }
}

impl VirtioDevice for VirtioRng {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_RNG
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[64]
    }

    fn process_queue(
        &mut self,
        _queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &GuestMemory,
    ) -> Result<bool> {
        let mut notified = false;
        while let Some((head, chain)) = queue.pop_avail(mem)? {
            let mut total_written = 0u32;
            for desc in chain {
                if (desc.flags & VIRTQ_DESC_F_WRITE) != 0 && desc.len > 0 {
                    let len = (desc.len as usize).min(4096);
                    let mut buf = vec![0u8; len];
                    self.urandom.read_exact(&mut buf)?;
                    mem.write_slice(desc.addr, &buf)?;
                    total_written = total_written.saturating_add(len as u32);
                }
            }
            queue.push_used(mem, head, total_written)?;
            notified = true;
        }
        Ok(notified)
    }
}

/// Manages a bank of VirtIO-MMIO v2 devices mapped at `VIRTIO_MMIO_BASE`.
#[derive(Default)]
pub struct VirtioMmioBus {
    devices: Vec<VirtioMmioTransport>,
}

impl VirtioMmioBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_device(&mut self, device: Box<dyn VirtioDevice>) -> (u64, u32) {
        let idx = self.devices.len() as u64;
        let base_addr = VIRTIO_MMIO_BASE + idx * VIRTIO_MMIO_STRIDE;
        let irq = VIRTIO_MMIO_IRQ_BASE + (idx as u32);
        self.devices
            .push(VirtioMmioTransport::new(device, base_addr, irq));
        (base_addr, irq)
    }

    pub fn kernel_cmdline_args(&self) -> Vec<String> {
        self.devices
            .iter()
            .map(VirtioMmioTransport::kernel_cmdline_arg)
            .collect()
    }

    pub fn read(&self, addr: u64, data: &mut [u8]) -> bool {
        for dev in &self.devices {
            if addr >= dev.base_addr && addr < dev.base_addr + VIRTIO_MMIO_STRIDE {
                let val = dev.read(addr - dev.base_addr).to_le_bytes();
                let n = data.len().min(4);
                data[..n].copy_from_slice(&val[..n]);
                return true;
            }
        }
        false
    }

    /// Dispatches an MMIO write. Returns `Ok(Some(irq))` if a device raised an interrupt.
    pub fn write(&mut self, addr: u64, data: &[u8], mem: &GuestMemory) -> Result<Option<u32>> {
        for dev in &mut self.devices {
            if addr >= dev.base_addr && addr < dev.base_addr + VIRTIO_MMIO_STRIDE {
                let mut bytes = [0u8; 4];
                let n = data.len().min(4);
                bytes[..n].copy_from_slice(&data[..n]);
                let val = u32::from_le_bytes(bytes);
                let irq = dev.irq;
                if dev.write(addr - dev.base_addr, val, mem)? {
                    return Ok(Some(irq));
                }
                return Ok(None);
            }
        }
        Ok(None)
    }
}
