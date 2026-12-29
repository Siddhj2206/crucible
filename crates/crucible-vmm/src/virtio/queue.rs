//! Validated split-virtqueue wrapper built on `rust-vmm`'s `virtio-queue`.

use virtio_queue::{Queue, QueueState, QueueT};

use crate::error::{Result, VmmError};
use crate::memory::DmaMemory;
use crate::virtio::{VIRTIO_F_RING_EVENT_IDX, VIRTIO_F_RING_INDIRECT_DESC, VIRTQ_DESC_F_INDIRECT};

#[derive(Debug, Clone, Copy)]
pub struct QueueLimits {
    pub max_descs: usize,
    pub max_readable_bytes: usize,
    pub max_writable_bytes: usize,
}

impl QueueLimits {
    pub const CONTROL: Self = Self {
        max_descs: 128,
        max_readable_bytes: 64 * 1024,
        max_writable_bytes: 64 * 1024,
    };
    pub const DATA_16M: Self = Self {
        max_descs: 1024,
        max_readable_bytes: 16 * 1024 * 1024,
        max_writable_bytes: 16 * 1024 * 1024,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedDesc {
    pub addr: u64,
    pub len: u32,
}

#[derive(Debug, Clone)]
pub struct ValidatedChain {
    pub head: u16,
    pub readable: Vec<ValidatedDesc>,
    pub writable: Vec<ValidatedDesc>,
    pub total_readable: usize,
    pub total_writable: usize,
}

impl ValidatedChain {
    pub fn read_all(&self, mem: &DmaMemory) -> Result<Vec<u8>> {
        self.read_prefix(mem, self.total_readable)
    }

    pub fn read_prefix(&self, mem: &DmaMemory, max_bytes: usize) -> Result<Vec<u8>> {
        let target = self.total_readable.min(max_bytes);
        let mut out = vec![0u8; target];
        let mut off = 0usize;
        for desc in &self.readable {
            if off >= target {
                break;
            }
            let take = (desc.len as usize).min(target - off);
            if take > 0 {
                mem.read_slice(desc.addr, &mut out[off..off + take])?;
                off += take;
            }
        }
        Ok(out)
    }

    pub fn write_all(&self, mem: &DmaMemory, data: &[u8]) -> Result<u32> {
        write_to_descs(&self.writable, data, mem)
    }
}

pub fn write_to_descs(descs: &[ValidatedDesc], data: &[u8], mem: &DmaMemory) -> Result<u32> {
    write_slices_to_descs(descs, &[data], mem)
}

/// Writes multiple sequential slices across `descs` through [`DmaMemory`], returning bytes written.
pub fn write_slices_to_descs(
    descs: &[ValidatedDesc],
    slices: &[&[u8]],
    mem: &DmaMemory,
) -> Result<u32> {
    let mut written = 0usize;
    let (mut si, mut so) = (0usize, 0usize);
    for desc in descs {
        let (mut addr, mut rem) = (desc.addr, desc.len as usize);
        while rem > 0 && si < slices.len() {
            let s = slices[si];
            if so >= s.len() {
                si += 1;
                so = 0;
                continue;
            }
            let n = rem.min(s.len() - so);
            mem.write_slice(addr, &s[so..so + n])?;
            addr += n as u64;
            rem -= n;
            so += n;
            written += n;
        }
    }
    Ok(u32::try_from(written).unwrap_or(u32::MAX))
}

#[derive(Debug, Clone)]
pub struct VirtQueueSnapshot {
    pub state: QueueState,
    pub allow_indirect: bool,
    pub event_idx: bool,
}

#[derive(Debug)]
pub struct VirtQueue {
    inner: Queue,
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
        Self {
            inner: Queue::new(clamped).expect("clamped max_size is a valid power of two"),
            allow_indirect: false,
            event_idx: false,
        }
    }

    pub fn max_size(&self) -> u16 {
        self.inner.max_size()
    }
    pub fn size(&self) -> u16 {
        self.inner.size()
    }
    pub fn ready(&self) -> bool {
        self.inner.ready()
    }
    pub fn desc_addr(&self) -> u64 {
        self.inner.desc_table()
    }
    pub fn avail_addr(&self) -> u64 {
        self.inner.avail_ring()
    }
    pub fn used_addr(&self) -> u64 {
        self.inner.used_ring()
    }

    pub fn reset(&mut self) {
        self.inner.reset();
        self.allow_indirect = false;
        self.event_idx = false;
    }

    pub fn apply_features(&mut self, negotiated_features: u64) {
        self.allow_indirect = (negotiated_features & VIRTIO_F_RING_INDIRECT_DESC) != 0;
        self.event_idx = (negotiated_features & VIRTIO_F_RING_EVENT_IDX) != 0;
        self.inner.set_event_idx(self.event_idx);
    }

    pub fn set_size(&mut self, size: u16) {
        if size > 0 && size <= self.max_size() && size.is_power_of_two() {
            self.inner.set_size(size);
        }
    }

    pub fn set_ready(&mut self, ready: bool) {
        self.inner.set_ready(ready);
        if ready {
            self.inner.set_event_idx(self.event_idx);
        }
    }

    pub fn set_desc_addr(&mut self, addr: u64) {
        self.inner
            .set_desc_table_address(Some(addr as u32), Some((addr >> 32) as u32));
    }

    pub fn set_avail_addr(&mut self, addr: u64) {
        self.inner
            .set_avail_ring_address(Some(addr as u32), Some((addr >> 32) as u32));
    }

    pub fn set_used_addr(&mut self, addr: u64) {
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
        self.inner = Queue::try_from(snap.state)
            .map_err(|e| VmmError::Config(format!("invalid virtqueue snapshot state: {e}")))?;
        self.allow_indirect = snap.allow_indirect;
        self.event_idx = snap.event_idx;
        Ok(())
    }

    pub fn validate_rings(&self, mem: &DmaMemory) -> Result<()> {
        let sz = self.size();
        if !self.ready() || sz == 0 || !sz.is_power_of_two() || sz > self.max_size() {
            return Err(VmmError::Memory(
                "virtqueue is not ready or has invalid size".into(),
            ));
        }
        let qsize = usize::from(sz);
        mem.check_range(self.desc_addr(), qsize * 16)?;
        mem.check_range(self.avail_addr(), 6 + qsize * 2)?;
        mem.check_range(self.used_addr(), 6 + qsize * 8)?;
        if !self.inner.is_valid(mem.raw_mmap()) {
            return Err(VmmError::Memory(format!(
                "virtqueue rings failed alignment/bounds validation: desc={:#x} avail={:#x} used={:#x} size={sz}",
                self.desc_addr(),
                self.avail_addr(),
                self.used_addr()
            )));
        }
        Ok(())
    }

    fn validate_chain(
        &self,
        head: u16,
        chain: &mut virtio_queue::DescriptorChain<&vm_memory::GuestMemoryMmap>,
        mem: &DmaMemory,
        limits: QueueLimits,
    ) -> Option<ValidatedChain> {
        if head >= self.size() {
            return None;
        }
        let head_desc_addr = self.desc_addr() + u64::from(head) * 16;
        let head_flags = mem.read_u16(head_desc_addr + 12).ok()?;
        if (head_flags & VIRTQ_DESC_F_INDIRECT) != 0 {
            if !self.allow_indirect {
                return None;
            }
            let ind_addr = mem.read_u64(head_desc_addr).ok()?;
            let ind_len = mem.read_u32(head_desc_addr + 8).ok()? as usize;
            if ind_len == 0
                || !ind_len.is_multiple_of(16)
                || (ind_len / 16) > limits.max_descs
                || mem.check_range(ind_addr, ind_len).is_err()
            {
                return None;
            }
        }
        let (mut readable, mut writable) = (Vec::new(), Vec::new());
        let (mut total_readable, mut total_writable, mut count) = (0usize, 0usize, 0usize);
        let mut last_had_next = false;
        for desc in chain {
            count += 1;
            if count > limits.max_descs {
                return None;
            }
            let (addr, len) = (desc.addr().0, desc.len());
            mem.check_range(addr, len as usize).ok()?;
            if desc.is_write_only() {
                total_writable = total_writable
                    .checked_add(len as usize)
                    .filter(|&n| n <= limits.max_writable_bytes)?;
                writable.push(ValidatedDesc { addr, len });
            } else {
                total_readable = total_readable
                    .checked_add(len as usize)
                    .filter(|&n| n <= limits.max_readable_bytes)?;
                readable.push(ValidatedDesc { addr, len });
            }
            last_had_next = desc.has_next();
        }
        (!last_had_next && count > 0).then_some(ValidatedChain {
            head,
            readable,
            writable,
            total_readable,
            total_writable,
        })
    }

    pub fn pop_validated(
        &mut self,
        mem: &DmaMemory,
        limits: QueueLimits,
    ) -> Result<Option<ValidatedChain>> {
        if !self.ready() || self.size() == 0 || self.validate_rings(mem).is_err() {
            return Ok(None);
        }
        loop {
            let Some(mut chain) = self.inner.pop_descriptor_chain(mem.raw_mmap()) else {
                return Ok(None);
            };
            let head = chain.head_index();
            if let Some(validated) = self.validate_chain(head, &mut chain, mem, limits) {
                return Ok(Some(validated));
            }
            let _ = self.push_used(mem, head, 0);
        }
    }

    pub fn push_used(&mut self, mem: &DmaMemory, head: u16, written_len: u32) -> Result<bool> {
        self.validate_rings(mem)?;
        self.inner
            .add_used(mem.raw_mmap(), head, written_len)
            .map_err(|err| VmmError::Memory(format!("virtqueue add_used failed: {err}")))?;
        mem.mark_dirty_range(self.used_addr(), 6 + usize::from(self.size()) * 8);
        Ok(self
            .inner
            .needs_notification(mem.raw_mmap())
            .unwrap_or(true))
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
        let (desc, avail, used) = (0x1000u64, 0x2000u64, 0x3000u64);
        mem.write_slice(desc, &vec![0u8; 0x3000]).unwrap();
        let mut q = VirtQueue::new(size);
        if allow_indirect {
            q.apply_features(VIRTIO_F_RING_INDIRECT_DESC);
        }
        q.set_size(size);
        q.set_desc_addr(desc);
        q.set_avail_addr(avail);
        q.set_used_addr(used);
        q.set_ready(true);
        (q, desc, avail, used)
    }

    fn write_desc(
        mem: &GuestMemory,
        base: u64,
        idx: u16,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let off = base + u64::from(idx) * 16;
        mem.write_u64(off, addr).unwrap();
        mem.write_u32(off + 8, len).unwrap();
        mem.write_u16(off + 12, flags).unwrap();
        mem.write_u16(off + 14, next).unwrap();
    }

    fn push_avail(mem: &GuestMemory, avail: u64, size: u16, slot: u16, head: u16) {
        mem.write_u16(avail + 4 + u64::from(slot % size) * 2, head)
            .unwrap();
        mem.write_u16(avail + 2, slot.wrapping_add(1)).unwrap();
    }

    #[test]
    fn rejects_cyclic_descriptor_chain() {
        let mem = Arc::new(GuestMemory::new(2 * 1024 * 1024).unwrap());
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);
        write_desc(&mem, desc, 0, 0x10000, 64, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, desc, 1, 0x10040, 64, VIRTQ_DESC_F_NEXT, 0);
        push_avail(&mem, avail, 16, 0, 0);
        assert!(
            q.pop_validated(&mem.dma_view(), QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);
    }

    #[test]
    fn rejects_unnegotiated_indirect_descriptor() {
        let mem = Arc::new(GuestMemory::new(2 * 1024 * 1024).unwrap());
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);
        write_desc(&mem, 0x20000, 0, 0x30000, 64, 0, 0);
        write_desc(&mem, desc, 0, 0x20000, 16, VIRTQ_DESC_F_INDIRECT, 0);
        push_avail(&mem, avail, 16, 0, 0);
        assert!(
            q.pop_validated(&mem.dma_view(), QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);
    }

    #[test]
    fn rejects_descriptor_targeting_protected_tseg() {
        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        mem.set_protected_tseg_size(1024 * 1024);
        let dma = mem.dma_view();
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);
        write_desc(&mem, desc, 0, 0x30_1000, 64, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, avail, 16, 0, 0);
        assert!(
            q.pop_validated(&dma, QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);

        write_desc(&mem, desc, 1, 0x10_0000, 64, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, avail, 16, 1, 1);
        let chain = q
            .pop_validated(&dma, QueueLimits::CONTROL)
            .unwrap()
            .expect("valid");
        assert_eq!((chain.head, chain.total_writable), (1, 64));
    }

    #[test]
    fn enforces_readable_and_writable_byte_budgets() {
        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        let (mut q, desc, avail, used) = setup_queue(&mem, 16, false);
        write_desc(&mem, desc, 0, 0x10_0000, 128 * 1024, 0, 0);
        push_avail(&mem, avail, 16, 0, 0);
        assert!(
            q.pop_validated(&mem.dma_view(), QueueLimits::CONTROL)
                .unwrap()
                .is_none()
        );
        assert_eq!(mem.read_u16(used + 2).unwrap(), 1);
    }
}
