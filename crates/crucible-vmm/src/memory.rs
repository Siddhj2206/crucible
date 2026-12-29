#![allow(
    unsafe_code,
    reason = "Audited memfd_create + ftruncate + madvise(MADV_HUGEPAGE) for guest RAM"
)]

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use vhost::VhostUserMemoryRegionInfo;
use vm_memory::{
    Address, Bytes, FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap,
    GuestMemoryRegion, VolatileSlice,
};

use crate::error::{Result, VmmError};

/// Start of the 32-bit PCI MMIO hole (2 GiB; leaves `0x8000_0000..0xE000_0000` for PCI BARs).
pub const PCI_MMIO_HOLE_START: u64 = 0x8000_0000;

/// Start of high guest RAM above the 32-bit PCI MMIO hole (4 GiB).
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;

/// `memfd`-backed guest physical RAM wrapped in `rust-vmm`'s `GuestMemoryMmap`.
///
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
    /// Allocates `size` bytes of page-aligned, zero-initialized guest RAM backed by a `memfd`.
    pub fn new(size: usize) -> Result<Self> {
        if size == 0 || !size.is_multiple_of(4096) {
            return Err(VmmError::Memory(format!(
                "guest RAM size ({size}) must be a non-zero multiple of 4096"
            )));
        }

        let name = CString::new("crucible-guest-ram")
            .map_err(|err| VmmError::Memory(format!("invalid memfd name: {err}")))?;
        // SAFETY: Valid NUL-terminated name and standard Linux `memfd_create` flags.
        let raw_fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        if raw_fd < 0 {
            return Err(VmmError::Memory(format!(
                "memfd_create failed: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: `raw_fd` is a valid newly created file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        // SAFETY: `fd` is a valid memfd descriptor; `size` fits in `off_t` on 64-bit Linux.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } < 0 {
            return Err(VmmError::Memory(format!(
                "ftruncate({size}) failed: {}",
                io::Error::last_os_error()
            )));
        }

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
            .map_err(|err| VmmError::Memory(format!("GuestMemoryMmap init failed: {err}")))?;

        for region in mmap.iter() {
            // SAFETY: `region` describes a valid `mmap` range.
            unsafe {
                let _ = libc::madvise(
                    region.as_ptr().cast::<libc::c_void>(),
                    region.len() as usize,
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

    /// Sets the protected TSEG SMRAM size at the top of Low RAM (`0` = unprotected).
    pub fn set_protected_tseg_size(&self, tseg_size: u64) {
        let clamped = tseg_size.min(self.low_ram_size() as u64);
        self.protected_tseg_size.store(clamped, Ordering::Release);
    }

    /// Returns the currently protected TSEG SMRAM GPA range `[base, end)`, if active.
    pub fn protected_tseg_range(&self) -> Option<(u64, u64)> {
        let sz = self.protected_tseg_size.load(Ordering::Acquire);
        if sz == 0 {
            return None;
        }
        let low = self.low_ram_size() as u64;
        Some((low.saturating_sub(sz), low))
    }

    /// Creates a restricted device-DMA view over this guest RAM.
    pub fn dma_view(self: &Arc<Self>) -> DmaMemory {
        DmaMemory {
            mem: Arc::clone(self),
        }
    }

    pub fn set_userspace_dirty_tracking(&self, enabled: bool) {
        self.track_userspace_dirty.store(enabled, Ordering::Release);
        if !enabled {
            self.userspace_dirty_pages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    pub fn take_userspace_dirty_pages(&self) -> Vec<u64> {
        self.userspace_dirty_pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect()
    }

    pub(crate) fn mark_dirty_range(&self, gpa: u64, len: usize) {
        if self.track_userspace_dirty.load(Ordering::Acquire) && len > 0 {
            let start_page = gpa & !0xfff;
            let end_page = gpa.saturating_add(len as u64 - 1) & !0xfff;
            let mut set = self
                .userspace_dirty_pages
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut p = start_page;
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
            .map_err(|err| {
                VmmError::Memory(format!("write_slice({gpa:#x}, {}): {err}", data.len()))
            })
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

    pub fn kvm_regions(&self) -> Vec<(u64, u64, u64)> {
        self.mmap
            .iter()
            .map(|r| (r.start_addr().raw_value(), r.len(), r.as_ptr() as u64))
            .collect()
    }

    /// Returns allocated `(gpa, len)` extents in the backing `memfd` via `SEEK_DATA`/`SEEK_HOLE`.
    pub fn allocated_data_ranges(&self) -> Vec<(u64, u64)> {
        let fd = self.fd.as_raw_fd();
        let low_size = self.low_ram_size() as u64;
        let total_size = self.size as u64;
        let mut out = Vec::new();
        let mut off = 0u64;

        while off < total_size {
            // SAFETY: `fd` is a valid open `memfd`; `SEEK_DATA` queries extent metadata.
            let data_start = unsafe { libc::lseek(fd, off as libc::off_t, libc::SEEK_DATA) };
            if data_start < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
                    break;
                }
                return self
                    .kvm_regions()
                    .into_iter()
                    .map(|(gpa, len, _)| (gpa, len))
                    .collect();
            }
            let data_start = data_start as u64;
            if data_start >= total_size {
                break;
            }
            // SAFETY: `fd` is a valid open `memfd`; `SEEK_HOLE` finds end of data extent.
            let end_raw = unsafe { libc::lseek(fd, data_start as libc::off_t, libc::SEEK_HOLE) };
            let data_end = if end_raw < 0 {
                total_size
            } else {
                (end_raw as u64).min(total_size)
            };
            if data_end <= data_start {
                break;
            }
            if data_start < low_size {
                out.push((data_start, data_end.min(low_size) - data_start));
            }
            if data_end > low_size {
                let high_start = data_start.max(low_size);
                out.push((
                    HIGH_RAM_START + (high_start - low_size),
                    data_end - high_start,
                ));
            }
            off = data_end;
        }
        out
    }

    pub fn host_addr(&self) -> u64 {
        self.mmap
            .find_region(GuestAddress(0))
            .map_or(0, |r| r.as_ptr() as u64)
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.write_slice_untracked(gpa, data)?;
        self.mark_dirty_range(gpa, data.len());
        Ok(())
    }

    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        self.mmap
            .read_slice(buf, GuestAddress(gpa))
            .map_err(|err| VmmError::Memory(format!("read_slice({gpa:#x}, {}): {err}", buf.len())))
    }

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
    pub fn write_u16(&self, gpa: u64, val: u16) -> Result<()> {
        self.write_slice(gpa, &val.to_le_bytes())
    }
    pub fn write_u32(&self, gpa: u64, val: u32) -> Result<()> {
        self.write_slice(gpa, &val.to_le_bytes())
    }
    pub fn write_u64(&self, gpa: u64, val: u64) -> Result<()> {
        self.write_slice(gpa, &val.to_le_bytes())
    }

    pub fn get_host_slice(&self, gpa: u64, len: usize) -> Result<VolatileSlice<'_, ()>> {
        self.check_range(gpa, len)?;
        self.mem
            .mmap()
            .get_slice(GuestAddress(gpa), len)
            .map_err(|err| VmmError::Memory(format!("DMA get_host_slice({gpa:#x}, {len}): {err}")))
    }

    pub fn get_host_address(&self, gpa: u64, len: usize) -> Result<u64> {
        self.check_range(gpa, len)?;
        self.mem
            .mmap()
            .get_host_address(GuestAddress(gpa))
            .map(|p| p as u64)
            .map_err(|err| VmmError::Memory(format!("DMA get_host_address({gpa:#x}): {err}")))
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
                    let end = start.saturating_add(info.memory_size);
                    if start < tseg_end && end > tseg_base {
                        let clamped = tseg_base.saturating_sub(start);
                        if clamped == 0 {
                            return None;
                        }
                        info.memory_size = clamped;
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
        assert_eq!(regions[0].guest_phys_addr, 0);
        assert_eq!(regions[0].memory_size, 3 * 1024 * 1024);

        mem.set_protected_tseg_size(0);
        assert_eq!(dma.read_u32(0x30_0000).unwrap(), 0xdead_beef);
    }
}
