//! Validated split-virtqueue wrapper built on `rust-vmm`'s `virtio-queue`.
//!
//! Enforces:
//! - Validated ring alignment, power-of-two sizing, and [`DmaMemory`] bounds (blocking TSEG SMRAM).
//! - Explicit feature gating for `VIRTIO_F_RING_INDIRECT_DESC` and `VIRTIO_F_RING_EVENT_IDX`.
//! - Detection of cyclic, truncated, or out-of-bounds descriptor chains.
//! - Per-request descriptor count, readable byte, and writable byte budgets.

use virtio_queue::{Queue, QueueState, QueueT};
use vm_memory::GuestAddress;

use crate::error::{Result, VmmError};
use crate::memory::DmaMemory;
use crate::virtio::{VIRTIO_F_RING_EVENT_IDX, VIRTIO_F_RING_INDIRECT_DESC, VIRTQ_DESC_F_INDIRECT};

/// Per-request validation limits enforced before a device processes a descriptor chain.
#[derive(Debug, Clone, Copy)]
pub struct QueueLimits {
    /// Maximum number of descriptors allowed in a single chain.
    pub max_descs: usize,
    /// Maximum total device-readable (guest -> device) bytes in a single chain.
    pub max_readable_bytes: usize,
    /// Maximum total device-writable (device -> guest) bytes in a single chain.
    pub max_writable_bytes: usize,
}

impl QueueLimits {
    /// Default conservative limits for control / small queues (64 KiB each way).
    pub const CONTROL: Self = Self {
        max_descs: 128,
        max_readable_bytes: 64 * 1024,
        max_writable_bytes: 64 * 1024,
    };

    /// Limits for high-throughput data queues (up to 16 MiB per request).
    pub const DATA_16M: Self = Self {
        max_descs: 1024,
        max_readable_bytes: 16 * 1024 * 1024,
        max_writable_bytes: 16 * 1024 * 1024,
    };
}

/// A single validated descriptor buffer whose `[addr, addr + len)` range has already
/// passed [`DmaMemory::check_range`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedDesc {
    pub addr: u64,
    pub len: u32,
}

/// A validated, bounded split-virtqueue descriptor chain.
#[derive(Debug, Clone)]
pub struct ValidatedChain {
    pub head: u16,
    pub readable: Vec<ValidatedDesc>,
    pub writable: Vec<ValidatedDesc>,
    pub total_readable: usize,
    pub total_writable: usize,
}

impl ValidatedChain {
    /// Reads all device-readable descriptors into a contiguous `Vec<u8>`.
    ///
    /// Allocation is bounded by `QueueLimits::max_readable_bytes`.
    pub fn read_all(&self, mem: &DmaMemory) -> Result<Vec<u8>> {
        let mut out = vec![0u8; self.total_readable];
        let mut off = 0usize;
        for desc in &self.readable {
            let len = desc.len as usize;
            if len == 0 {
                continue;
            }
            mem.read_slice(desc.addr, &mut out[off..off + len])?;
            off += len;
        }
        Ok(out)
    }

    /// Reads up to `max_bytes` from the device-readable descriptors.
    pub fn read_prefix(&self, mem: &DmaMemory, max_bytes: usize) -> Result<Vec<u8>> {
        let target = self.total_readable.min(max_bytes);
        let mut out = vec![0u8; target];
        let mut off = 0usize;
        for desc in &self.readable {
            if off >= target {
                break;
            }
            let take = (desc.len as usize).min(target - off);
            if take == 0 {
                continue;
            }
            mem.read_slice(desc.addr, &mut out[off..off + take])?;
            off += take;
        }
        Ok(out)
    }

    /// Writes `data` sequentially across the device-writable descriptors, returning
    /// the number of bytes written.
    pub fn write_all(&self, mem: &DmaMemory, data: &[u8]) -> Result<u32> {
        write_to_descs(&self.writable, data, mem)
    }
}

/// Writes `data` sequentially across `descs` through [`DmaMemory`], returning bytes written.
pub fn write_to_descs(descs: &[ValidatedDesc], data: &[u8], mem: &DmaMemory) -> Result<u32> {
    let mut written = 0usize;
    for desc in descs {
        if written >= data.len() {
            break;
        }
        let n = (desc.len as usize).min(data.len() - written);
        if n > 0 {
            mem.write_slice(desc.addr, &data[written..written + n])?;
            written += n;
        }
    }
    Ok(u32::try_from(written).unwrap_or(u32::MAX))
}

/// Serializable snapshot of a split-virtqueue's configuration and ring indices.
#[derive(Debug, Clone)]
pub struct VirtQueueSnapshot {
    pub state: QueueState,
    pub allow_indirect: bool,
    pub event_idx: bool,
}

/// Split-virtqueue backed by `virtio_queue::Queue` with strict [`DmaMemory`] validation.
#[derive(Debug)]
pub struct VirtQueue {
    inner: Queue,
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    allow_indirect: bool,
    event_idx: bool,
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        let clamped = if max_size == 0 {
            1
        } else if max_size.is_power_of_two() {
            max_size
        } else {
            max_size.next_power_of_two().min(32768)
        };
        let inner = Queue::new(clamped).expect("clamped max_size is a valid power of two");
        Self {
            inner,
            max_size: clamped,
            size: clamped,
            ready: false,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            allow_indirect: false,
            event_idx: false,
        }
    }

    /// Resets queue state to unconfigured defaults (on VirtIO device reset).
    pub fn reset(&mut self) {
        self.inner.reset();
        self.size = self.max_size;
        self.ready = false;
        self.desc_addr = 0;
        self.avail_addr = 0;
        self.used_addr = 0;
        self.allow_indirect = false;
        self.event_idx = false;
    }

    /// Applies negotiated VirtIO transport features (`INDIRECT_DESC`, `EVENT_IDX`).
    pub fn apply_features(&mut self, negotiated_features: u64) {
        self.allow_indirect = (negotiated_features & VIRTIO_F_RING_INDIRECT_DESC) != 0;
        self.event_idx = (negotiated_features & VIRTIO_F_RING_EVENT_IDX) != 0;
        self.inner.set_event_idx(self.event_idx);
    }

    /// Configures queue size if it is a non-zero power of two `<= max_size`.
    pub fn set_size(&mut self, size: u16) {
        if size > 0 && size <= self.max_size && size.is_power_of_two() {
            self.size = size;
            self.inner.set_size(size);
        }
    }

    pub fn set_ready(&mut self, ready: bool) {
        self.ready = ready;
        self.inner.set_ready(ready);
        if ready {
            // Sync ring addresses into `virtio_queue::Queue` upon activation.
            self.inner.set_size(self.size);
            self.inner.set_desc_table_address(
                Some(self.desc_addr as u32),
                Some((self.desc_addr >> 32) as u32),
            );
            self.inner.set_avail_ring_address(
                Some(self.avail_addr as u32),
                Some((self.avail_addr >> 32) as u32),
            );
            self.inner.set_used_ring_address(
                Some(self.used_addr as u32),
                Some((self.used_addr >> 32) as u32),
            );
            self.inner.set_event_idx(self.event_idx);
        }
    }

    pub fn set_desc_addr(&mut self, addr: u64) {
        self.desc_addr = addr;
        self.inner
            .set_desc_table_address(Some(addr as u32), Some((addr >> 32) as u32));
    }

    pub fn set_avail_addr(&mut self, addr: u64) {
        self.avail_addr = addr;
        self.inner
            .set_avail_ring_address(Some(addr as u32), Some((addr >> 32) as u32));
    }

    pub fn set_used_addr(&mut self, addr: u64) {
        self.used_addr = addr;
        self.inner
            .set_used_ring_address(Some(addr as u32), Some((addr >> 32) as u32));
    }

    pub fn snapshot(&self) -> VirtQueueSnapshot {
        VirtQueueSnapshot {
            state: self.inner.state(),
            allow_indirect: self.allow_indirect,
            event_idx: self.event_idx,
        }
    }

    pub fn restore(&mut self, snap: &VirtQueueSnapshot) -> Result<()> {
        let restored = Queue::try_from(snap.state)
            .map_err(|e| VmmError::Config(format!("invalid virtqueue snapshot state: {e}")))?;
        self.inner = restored;
        self.max_size = snap.state.max_size;
        self.size = snap.state.size;
        self.ready = snap.state.ready;
        self.desc_addr = snap.state.desc_table;
        self.avail_addr = snap.state.avail_ring;
        self.used_addr = snap.state.used_ring;
        self.allow_indirect = snap.allow_indirect;
        self.event_idx = snap.event_idx;
        Ok(())
    }

    /// Validates that the configured descriptor table, avail ring, and used ring
    /// are aligned, properly sized, and lie entirely within DMA-accessible guest RAM.
    pub fn validate_rings(&self, mem: &DmaMemory) -> Result<()> {
        if !self.ready
            || self.size == 0
            || !self.size.is_power_of_two()
            || self.size > self.max_size
        {
            return Err(VmmError::Memory(
                "virtqueue is not ready or has invalid size".into(),
            ));
        }
        let qsize = usize::from(self.size);
        let desc_bytes = qsize * 16;
        let avail_bytes = 6 + qsize * 2;
        let used_bytes = 6 + qsize * 8;
        mem.check_range(self.desc_addr, desc_bytes)?;
        mem.check_range(self.avail_addr, avail_bytes)?;
        mem.check_range(self.used_addr, used_bytes)?;
        if !self.inner.is_valid(mem.raw_mmap()) {
            return Err(VmmError::Memory(format!(
                "virtqueue rings failed alignment/bounds validation: desc={:#x} avail={:#x} used={:#x} size={}",
                self.desc_addr, self.avail_addr, self.used_addr, self.size
            )));
        }
        Ok(())
    }

    /// Pops and validates the next available descriptor chain from the guest's avail ring.
    ///
    /// Malformed chains (cycles, out-of-bounds indices, unnegotiated indirect descriptors,
    /// DMA into protected TSEG, or chains exceeding `limits`) are rejected and completed
    /// with 0 written bytes so a malicious or buggy guest can never hang or OOM a device worker.
    pub fn pop_validated(
        &mut self,
        mem: &DmaMemory,
        limits: QueueLimits,
    ) -> Result<Option<ValidatedChain>> {
        if !self.ready || self.size == 0 {
            return Ok(None);
        }
        if self.validate_rings(mem).is_err() {
            return Ok(None);
        }

        loop {
            let Some(mut chain) = self.inner.pop_descriptor_chain(mem.raw_mmap()) else {
                return Ok(None);
            };
            let head = chain.head_index();

            // Verify head index is within active queue size and check indirect descriptor policy.
            if head >= self.size {
                let _ = self.push_used(mem, head, 0);
                continue;
            }
            let head_desc_addr = self.desc_addr + u64::from(head) * 16;
            let head_flags = match mem.read_u16(head_desc_addr + 12) {
                Ok(f) => f,
                Err(_) => {
                    let _ = self.push_used(mem, head, 0);
                    continue;
                }
            };
            if (head_flags & VIRTQ_DESC_F_INDIRECT) != 0 {
                if !self.allow_indirect {
                    // Reject indirect descriptors when VIRTIO_F_RING_INDIRECT_DESC was not negotiated.
                    let _ = self.push_used(mem, head, 0);
                    continue;
                }
                // Validate the indirect descriptor table's DMA range before `virtio-queue` reads it.
                let ind_addr = match mem.read_u64(head_desc_addr) {
                    Ok(a) => a,
                    Err(_) => {
                        let _ = self.push_used(mem, head, 0);
                        continue;
                    }
                };
                let ind_len = match mem.read_u32(head_desc_addr + 8) {
                    Ok(l) => l as usize,
                    Err(_) => {
                        let _ = self.push_used(mem, head, 0);
                        continue;
                    }
                };
                if ind_len == 0
                    || !ind_len.is_multiple_of(16)
                    || (ind_len / 16) > limits.max_descs
                    || mem.check_range(ind_addr, ind_len).is_err()
                {
                    let _ = self.push_used(mem, head, 0);
                    continue;
                }
            }

            let mut readable = Vec::new();
            let mut writable = Vec::new();
            let mut total_readable = 0usize;
            let mut total_writable = 0usize;
            let mut desc_count = 0usize;
            let mut last_had_next = false;
            let mut valid = true;

            for desc in &mut chain {
                desc_count += 1;
                if desc_count > limits.max_descs {
                    valid = false;
                    break;
                }
                let addr = desc.addr().0;
                let len = desc.len();
                if mem.check_range(addr, len as usize).is_err() {
                    valid = false;
                    break;
                }
                if desc.is_write_only() {
                    match total_writable.checked_add(len as usize) {
                        Some(n) if n <= limits.max_writable_bytes => total_writable = n,
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                    writable.push(ValidatedDesc { addr, len });
                } else {
                    match total_readable.checked_add(len as usize) {
                        Some(n) if n <= limits.max_readable_bytes => total_readable = n,
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                    readable.push(ValidatedDesc { addr, len });
                }
                last_had_next = desc.has_next();
            }

            // If `last_had_next` is still true when the iterator stopped, `virtio-queue`
            // terminated early due to a cycle (ttl == 0), out-of-bounds `next`, nested
            // indirect descriptor, or >4 GiB chain length. Reject it instead of accepting
            // a silently truncated request.
            if !valid || last_had_next || desc_count == 0 {
                let _ = self.push_used(mem, head, 0);
                continue;
            }

            return Ok(Some(ValidatedChain {
                head,
                readable,
                writable,
                total_readable,
                total_writable,
            }));
        }
    }

    /// Publishes a completed descriptor chain into the guest's used ring and returns
    /// whether the guest should be notified (respecting `VIRTIO_F_RING_EVENT_IDX`).
    pub fn push_used(&mut self, mem: &DmaMemory, head: u16, written_len: u32) -> Result<bool> {
        self.validate_rings(mem)?;
        self.inner
            .add_used(mem.raw_mmap(), head, written_len)
            .map_err(|err| VmmError::Memory(format!("virtqueue add_used failed: {err}")))?;
        let used_bytes = 6 + usize::from(self.size) * 8;
        mem.mark_dirty_range(self.used_addr, used_bytes);
        let notify = self
            .inner
            .needs_notification(mem.raw_mmap())
            .unwrap_or(true);
        Ok(notify)
    }

    /// Returns the guest address of the descriptor table (for diagnostics/tests).
    pub fn desc_table_addr(&self) -> GuestAddress {
        GuestAddress(self.desc_addr)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::memory::GuestMemory;
    use crate::virtio::{VIRTIO_F_RING_INDIRECT_DESC, VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};

    use super::*;

    fn setup_queue(
        mem: &GuestMemory,
        size: u16,
        allow_indirect: bool,
    ) -> (VirtQueue, u64, u64, u64) {
        let desc_addr = 0x1000u64;
        let avail_addr = 0x2000u64;
        let used_addr = 0x3000u64;
        // Zero ring memory.
        mem.write_slice(desc_addr, &vec![0u8; 0x3000]).unwrap();
        let mut q = VirtQueue::new(size);
        if allow_indirect {
            q.apply_features(VIRTIO_F_RING_INDIRECT_DESC);
        }
        q.set_size(size);
        q.set_desc_addr(desc_addr);
        q.set_avail_addr(avail_addr);
        q.set_used_addr(used_addr);
        q.set_ready(true);
        (q, desc_addr, avail_addr, used_addr)
    }

    fn write_desc(
        mem: &GuestMemory,
        desc_base: u64,
        idx: u16,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let off = desc_base + u64::from(idx) * 16;
        mem.write_u64(off, addr).unwrap();
        mem.write_u32(off + 8, len).unwrap();
        mem.write_u16(off + 12, flags).unwrap();
        mem.write_u16(off + 14, next).unwrap();
    }

    fn push_avail(mem: &GuestMemory, avail_base: u64, size: u16, slot: u16, head: u16) {
        mem.write_u16(avail_base + 4 + u64::from(slot % size) * 2, head)
            .unwrap();
        mem.write_u16(avail_base + 2, slot.wrapping_add(1)).unwrap();
    }

    #[test]
    fn rejects_cyclic_descriptor_chain() {
        let mem = Arc::new(GuestMemory::new(2 * 1024 * 1024).unwrap());
        let dma = mem.dma_view();
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);

        // Descriptor 0 -> 1 -> 0 (cycle!)
        write_desc(&mem, desc, 0, 0x10000, 64, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, desc, 1, 0x10040, 64, VIRTQ_DESC_F_NEXT, 0);
        push_avail(&mem, avail, 16, 0, 0);

        // Must reject the cyclic chain and complete it with 0 bytes written instead of hanging.
        assert!(
            q.pop_validated(&dma, QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);
    }

    #[test]
    fn rejects_unnegotiated_indirect_descriptor() {
        let mem = Arc::new(GuestMemory::new(2 * 1024 * 1024).unwrap());
        let dma = mem.dma_view();
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);

        let ind_table = 0x20000u64;
        write_desc(&mem, ind_table, 0, 0x30000, 64, 0, 0);
        write_desc(&mem, desc, 0, ind_table, 16, VIRTQ_DESC_F_INDIRECT, 0);
        push_avail(&mem, avail, 16, 0, 0);

        assert!(
            q.pop_validated(&dma, QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);
    }

    #[test]
    fn rejects_descriptor_targeting_protected_tseg() {
        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        // Protect top 1 MiB as TSEG: [0x30_0000, 0x40_0000).
        mem.set_protected_tseg_size(1024 * 1024);
        let dma = mem.dma_view();
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);

        // Descriptor pointing into protected TSEG must be rejected.
        write_desc(&mem, desc, 0, 0x30_1000, 64, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, avail, 16, 0, 0);

        assert!(
            q.pop_validated(&dma, QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);

        // Descriptor in normal RAM below TSEG succeeds.
        write_desc(&mem, desc, 1, 0x10_0000, 64, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, avail, 16, 1, 1);
        let chain = q
            .pop_validated(&dma, QueueLimits::CONTROL)
            .unwrap()
            .expect("valid chain in normal RAM");
        assert_eq!(chain.head, 1);
        assert_eq!(chain.total_writable, 64);
    }

    #[test]
    fn enforces_readable_and_writable_byte_budgets() {
        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        let dma = mem.dma_view();
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);

        // 128 KiB readable descriptor exceeds QueueLimits::CONTROL (64 KiB).
        write_desc(&mem, desc, 0, 0x10_0000, 128 * 1024, 0, 0);
        push_avail(&mem, avail, 16, 0, 0);

        assert!(
            q.pop_validated(&dma, QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);
    }
}
