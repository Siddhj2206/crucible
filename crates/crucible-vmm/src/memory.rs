#![allow(
    unsafe_code,
    reason = "Single audited madvise(MADV_HUGEPAGE) hint on GuestMemoryMmap regions"
)]

use std::collections::HashSet;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::Mutex;
use rustix::fs::{MemfdFlags, SeekFrom, ftruncate, memfd_create, seek};
use vhost::VhostUserMemoryRegionInfo;
use vm_memory::{
    Address, Bytes, FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap,
    GuestMemoryRegion, VolatileSlice,
};

use crate::error::{Result, VmmError};
pub use crate::layout::{HIGH_RAM_START, PCI_MMIO_HOLE_START};

macro_rules! impl_le_rw {
    ($ty:ty) => {
        impl $ty {
            pub fn write_u16(&self, gpa: u64, val: u16) -> Result<()> {
                self.write_slice(gpa, &val.to_le_bytes())
            }
            pub fn write_u32(&self, gpa: u64, val: u32) -> Result<()> {
                self.write_slice(gpa, &val.to_le_bytes())
            }
            pub fn write_u64(&self, gpa: u64, val: u64) -> Result<()> {
                self.write_slice(gpa, &val.to_le_bytes())
            }
            pub fn read_u16(&self, gpa: u64) -> Result<u16> {
                let mut b = [0u8; 2];
                self.read_slice(gpa, &mut b)?;
                Ok(u16::from_le_bytes(b))
            }
            pub fn read_u32(&self, gpa: u64) -> Result<u32> {
                let mut b = [0u8; 4];
                self.read_slice(gpa, &mut b)?;
                Ok(u32::from_le_bytes(b))
            }
            pub fn read_u64(&self, gpa: u64) -> Result<u64> {
                let mut b = [0u8; 8];
                self.read_slice(gpa, &mut b)?;
                Ok(u64::from_le_bytes(b))
            }
        }
    };
}

/// `memfd`-backed guest physical RAM wrapped in `rust-vmm`'s `GuestMemoryMmap`.
/// Above 2 GiB, the backing `memfd` is split into Low RAM (`0..2 GiB`) and High RAM (`4 GiB..`).
pub struct GuestMemory {
    fd: OwnedFd,
    mmap: Arc<GuestMemoryMmap>,
    size: usize,
    protected_tseg_size: AtomicU64,
    track_userspace_dirty: AtomicBool,
    userspace_dirty_pages: Mutex<HashSet<u64>>,
}

impl GuestMemory {
    pub fn new(size: usize) -> Result<Self> {
        if size == 0 || !size.is_multiple_of(4096) {
            return Err(VmmError::Memory(format!(
                "guest RAM size ({size}) must be a non-zero multiple of 4096"
            )));
        }
        let fd = memfd_create(
            c"crucible-guest-ram",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )
        .map_err(|e| VmmError::Memory(format!("memfd_create failed: {e}")))?;
        ftruncate(&fd, size as u64)
            .map_err(|e| VmmError::Memory(format!("ftruncate({size}) failed: {e}")))?;

        let low_size = size.min(PCI_MMIO_HOLE_START as usize);
        let high_size = size.saturating_sub(PCI_MMIO_HOLE_START as usize);
        let mut ranges = vec![(
            GuestAddress(0),
            low_size,
            Some(FileOffset::new(File::from(fd.try_clone()?), 0)),
        )];
        if high_size > 0 {
            ranges.push((
                GuestAddress(HIGH_RAM_START),
                high_size,
                Some(FileOffset::new(
                    File::from(fd.try_clone()?),
                    low_size as u64,
                )),
            ));
        }

        let mmap = GuestMemoryMmap::from_ranges_with_files(ranges)
            .map_err(|e| VmmError::Memory(format!("GuestMemoryMmap init failed: {e}")))?;
        for r in mmap.iter() {
            // SAFETY: `r` describes a valid `mmap` range.
            unsafe {
                let _ = libc::madvise(
                    r.as_ptr().cast::<libc::c_void>(),
                    r.len() as usize,
                    libc::MADV_HUGEPAGE,
                );
            }
        }
        Ok(Self {
            fd,
            mmap: Arc::new(mmap),
            size,
            protected_tseg_size: AtomicU64::new(0),
            track_userspace_dirty: AtomicBool::new(false),
            userspace_dirty_pages: Mutex::new(HashSet::new()),
        })
    }

    pub fn set_protected_tseg_size(&self, tseg_size: u64) {
        self.protected_tseg_size
            .store(tseg_size.min(self.low_ram_size() as u64), Ordering::Release);
    }

    pub fn protected_tseg_range(&self) -> Option<(u64, u64)> {
        let sz = self.protected_tseg_size.load(Ordering::Acquire);
        let low = self.low_ram_size() as u64;
        (sz > 0).then(|| (low.saturating_sub(sz), low))
    }

    pub fn dma_view(self: &Arc<Self>) -> DmaMemory {
        DmaMemory {
            mem: Arc::clone(self),
        }
    }

    pub fn set_userspace_dirty_tracking(&self, enabled: bool) {
        self.track_userspace_dirty.store(enabled, Ordering::Release);
        if !enabled {
            self.userspace_dirty_pages.lock().clear();
        }
    }

    pub fn take_userspace_dirty_pages(&self) -> Vec<u64> {
        self.userspace_dirty_pages.lock().drain().collect()
    }

    pub(crate) fn mark_dirty_range(&self, gpa: u64, len: usize) {
        if self.track_userspace_dirty.load(Ordering::Acquire) && len > 0 {
            let mut p = gpa & !0xfff;
            let end_page = gpa.saturating_add(len as u64 - 1) & !0xfff;
            let mut set = self.userspace_dirty_pages.lock();
            loop {
                set.insert(p);
                if p >= end_page {
                    break;
                }
                p = p.saturating_add(4096);
            }
        }
    }

    pub fn write_slice_untracked(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.mmap
            .write_slice(data, GuestAddress(gpa))
            .map_err(|e| VmmError::Memory(format!("write_slice({gpa:#x}, {}): {e}", data.len())))
    }

    pub fn mmap(&self) -> &GuestMemoryMmap {
        &self.mmap
    }
    pub fn mmap_arc(&self) -> Arc<GuestMemoryMmap> {
        Arc::clone(&self.mmap)
    }
    pub fn size(&self) -> usize {
        self.size
    }
    pub fn low_ram_size(&self) -> usize {
        self.size.min(PCI_MMIO_HOLE_START as usize)
    }
    pub fn high_ram_size(&self) -> usize {
        self.size.saturating_sub(PCI_MMIO_HOLE_START as usize)
    }
    pub fn host_addr(&self) -> u64 {
        self.mmap
            .find_region(GuestAddress(0))
            .map_or(0, |r| r.as_ptr() as u64)
    }
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn kvm_regions(&self) -> Vec<(u64, u64, u64)> {
        self.mmap
            .iter()
            .map(|r| (r.start_addr().raw_value(), r.len(), r.as_ptr() as u64))
            .collect()
    }

    pub fn allocated_data_ranges(&self) -> Vec<(u64, u64)> {
        let (low_size, total_size) = (self.low_ram_size() as u64, self.size as u64);
        let (mut out, mut off) = (Vec::new(), 0u64);
        while off < total_size {
            let data_start = match seek(&self.fd, SeekFrom::Data(off)) {
                Ok(pos) if pos < total_size => pos,
                Err(rustix::io::Errno::NXIO) | Ok(_) => break,
                Err(_) => {
                    return self
                        .kvm_regions()
                        .into_iter()
                        .map(|(g, l, _)| (g, l))
                        .collect();
                }
            };
            let data_end = seek(&self.fd, SeekFrom::Hole(data_start))
                .map_or(total_size, |p| p.min(total_size));
            if data_end <= data_start {
                break;
            }
            if data_start < low_size {
                out.push((data_start, data_end.min(low_size) - data_start));
            }
            if data_end > low_size {
                let hs = data_start.max(low_size);
                out.push((HIGH_RAM_START + (hs - low_size), data_end - hs));
            }
            off = data_end;
        }
        out
    }

    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.write_slice_untracked(gpa, data)?;
        self.mark_dirty_range(gpa, data.len());
        Ok(())
    }

    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        self.mmap
            .read_slice(buf, GuestAddress(gpa))
            .map_err(|e| VmmError::Memory(format!("read_slice({gpa:#x}, {}): {e}", buf.len())))
    }
}
impl_le_rw!(GuestMemory);

/// Restricted device-DMA view over [`GuestMemory`] blocking protected TSEG SMRAM access.
#[derive(Clone)]
pub struct DmaMemory {
    mem: Arc<GuestMemory>,
}

impl DmaMemory {
    pub fn new(mem: Arc<GuestMemory>) -> Self {
        Self { mem }
    }

    pub fn check_range(&self, gpa: u64, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = gpa.checked_add(len as u64).ok_or_else(|| {
            VmmError::Memory(format!("DMA address overflow: gpa={gpa:#x} len={len:#x}"))
        })?;
        if let Some((tseg_base, tseg_end)) = self.mem.protected_tseg_range()
            && gpa < tseg_end
            && end > tseg_base
        {
            return Err(VmmError::Memory(format!(
                "DMA access to protected TSEG SMRAM denied: [{gpa:#x}, {end:#x}) overlaps [{tseg_base:#x}, {tseg_end:#x})"
            )));
        }
        if !self.mem.mmap().check_range(GuestAddress(gpa), len) {
            return Err(VmmError::Memory(format!(
                "DMA range outside mapped guest RAM: [{gpa:#x}, {end:#x})"
            )));
        }
        Ok(())
    }

    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        self.check_range(gpa, buf.len())?;
        self.mem.read_slice(gpa, buf)
    }

    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.check_range(gpa, data.len())?;
        self.mem.write_slice(gpa, data)
    }

    pub fn get_host_slice(&self, gpa: u64, len: usize) -> Result<VolatileSlice<'_, ()>> {
        self.check_range(gpa, len)?;
        self.mem
            .mmap()
            .get_slice(GuestAddress(gpa), len)
            .map_err(|e| VmmError::Memory(format!("DMA get_host_slice({gpa:#x}, {len}): {e}")))
    }

    pub fn get_host_address(&self, gpa: u64, len: usize) -> Result<u64> {
        self.check_range(gpa, len)?;
        self.mem
            .mmap()
            .get_host_address(GuestAddress(gpa))
            .map(|p| p as u64)
            .map_err(|e| VmmError::Memory(format!("DMA get_host_address({gpa:#x}): {e}")))
    }

    /// Builds `vhost` memory regions excluding any active protected TSEG SMRAM range.
    pub fn vhost_memory_regions(&self) -> Vec<VhostUserMemoryRegionInfo> {
        let protected = self.mem.protected_tseg_range();
        self.mem
            .mmap()
            .iter()
            .filter_map(|r| VhostUserMemoryRegionInfo::from_guest_region(r).ok())
            .filter_map(|mut info| {
                if let Some((tseg_base, tseg_end)) = protected {
                    let start = info.guest_phys_addr;
                    if start < tseg_end && start.saturating_add(info.memory_size) > tseg_base {
                        info.memory_size = tseg_base.saturating_sub(start);
                        if info.memory_size == 0 {
                            return None;
                        }
                    }
                }
                Some(info)
            })
            .collect()
    }

    pub(crate) fn raw_mmap(&self) -> &GuestMemoryMmap {
        self.mem.mmap()
    }
    pub(crate) fn mark_dirty_range(&self, gpa: u64, len: usize) {
        self.mem.mark_dirty_range(gpa, len);
    }
}
impl_le_rw!(DmaMemory);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_memory_blocks_protected_tseg_and_clamps_vhost_regions() {
        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        let dma = mem.dma_view();
        assert!(dma.write_u32(0x30_0000, 0xdead_beef).is_ok());
        assert_eq!(dma.read_u32(0x30_0000).unwrap(), 0xdead_beef);
        assert_eq!(dma.vhost_memory_regions()[0].memory_size, 4 * 1024 * 1024);

        mem.set_protected_tseg_size(1024 * 1024);
        assert!(dma.read_u32(0x30_0000).is_err());
        assert!(dma.write_u32(0x30_0000, 0x1234).is_err());
        assert!(dma.check_range(0x2f_fff0, 32).is_err());
        assert!(dma.get_host_slice(0x30_0000, 64).is_err());
        assert!(dma.get_host_address(0x30_0000, 64).is_err());

        assert!(dma.write_u32(0x2f_fff0, 0x42).is_ok());
        assert_eq!(dma.read_u32(0x2f_fff0).unwrap(), 0x42);
        let regions = dma.vhost_memory_regions();
        assert_eq!(regions.len(), 1);
        assert_eq!(
            (regions[0].guest_phys_addr, regions[0].memory_size),
            (0, 3 * 1024 * 1024)
        );

        mem.set_protected_tseg_size(0);
        assert_eq!(dma.read_u32(0x30_0000).unwrap(), 0xdead_beef);
    }
}
