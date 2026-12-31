pub mod blk;
pub mod gpu;
pub mod input;
pub mod interrupt;
pub mod pci;
pub mod queue;
pub mod scsi;
pub mod snd;
pub mod vhost;
pub mod virgl;

use std::fs::File;
use std::io::Read;
use std::os::fd::RawFd;

use crate::checkpoint::SnapshotSupport;
use crate::error::Result;
use crate::memory::DmaMemory;

pub use queue::{
    QueueLimits, ValidatedChain, ValidatedDesc, VirtQueue, write_slices_to_descs, write_to_descs,
};

pub const VIRTIO_DEVICE_NET: u32 = 1;
pub const VIRTIO_DEVICE_BLK: u32 = 2;
pub const VIRTIO_DEVICE_RNG: u32 = 4;
pub const VIRTIO_DEVICE_SCSI: u32 = 8;
pub const VIRTIO_DEVICE_GPU: u32 = 16;
pub const VIRTIO_DEVICE_INPUT: u32 = 18;
pub const VIRTIO_DEVICE_VSOCK: u32 = 19;
pub const VIRTIO_DEVICE_SND: u32 = 25;
pub const VIRTIO_DEVICE_FS: u32 = 26;

pub const VIRTIO_F_RING_INDIRECT_DESC: u64 = 1 << 28;
pub const VIRTIO_F_RING_EVENT_IDX: u64 = 1 << 29;
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

/// Copies a slice of a device's little-endian config space into `data`, zero-padding OOB reads.
pub(crate) fn copy_cfg(cfg: &[u8], offset: u64, data: &mut [u8]) {
    let off = offset as usize;
    for (i, dst) in data.iter_mut().enumerate() {
        *dst = cfg.get(off + i).copied().unwrap_or(0);
    }
}

/// Signals returned by [`VirtioDevice::poll_host_events`] after handling a host wake.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostEventWake {
    pub queue_irqs: u8,
    pub config_changed: bool,
}

/// Trait implemented by in-process VirtIO 1.2 devices plugged into [`pci::VirtioPciDevice`].
pub trait VirtioDevice: Send {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }
    fn queue_max_sizes(&self) -> &[u16];
    fn config_read(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }
    fn config_write(&mut self, _offset: u64, _data: &[u8]) {}
    fn reset(&mut self) {}
    fn snapshot_support(&self) -> SnapshotSupport {
        SnapshotSupport::Full
    }
    fn host_wake_fd(&self) -> Option<RawFd> {
        None
    }
    fn extra_poll_fds(&self) -> Vec<RawFd> {
        Vec::new()
    }
    fn poll_host_events(
        &mut self,
        _queues: &mut [VirtQueue],
        _mem: &DmaMemory,
    ) -> Result<HostEventWake> {
        Ok(HostEventWake::default())
    }
    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool>;
}

/// VirtIO Entropy (`virtio-rng`, device ID 4) backed by host `/dev/urandom`.
pub struct VirtioRng {
    urandom: File,
}

impl VirtioRng {
    pub fn new() -> Result<Self> {
        Ok(Self {
            urandom: File::open("/dev/urandom")?,
        })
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
        mem: &DmaMemory,
    ) -> Result<bool> {
        let mut notified = false;
        while let Some(chain) = queue.pop_validated(mem, QueueLimits::CONTROL)? {
            let mut total_written = 0u32;
            for desc in &chain.writable {
                let len = (desc.len as usize).min(4096);
                if len > 0 {
                    let mut buf = vec![0u8; len];
                    self.urandom.read_exact(&mut buf)?;
                    mem.write_slice(desc.addr, &buf)?;
                    total_written = total_written.saturating_add(len as u32);
                }
            }
            if queue.push_used(mem, chain.head, total_written)? {
                notified = true;
            }
        }
        Ok(notified)
    }
}
