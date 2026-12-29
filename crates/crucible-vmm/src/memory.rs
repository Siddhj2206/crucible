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

/// Start of the 32-bit PCI MMIO hole (2 GiB).
///
/// Leaving `0x8000_0000..0xE000_0000` (1.5 GiB) open gives ample room for 32-bit PCIe BARs
/// before PCIe ECAM (`0xE000_0000..0xF000_0000`), while the top 32 MiB of Low RAM
/// (`0x7E00_0000..0x8000_0000`) can be carved out as TSEG SMRAM for UEFI Secure Boot.
pub const PCI_MMIO_HOLE_START: u64 = 0x8000_0000;

/// Start of high guest RAM above the 32-bit PCI MMIO hole (4 GiB).
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;

/// `memfd`-backed guest physical RAM wrapped in `rust-vmm`'s `GuestMemoryMmap`.
///
/// Using `memfd_create` + `MAP_SHARED` + `MADV_HUGEPAGE` makes guest RAM immediately
/// shareable with `vhost-user` backends (`passt`, `virtiofsd`, GPU workers) with zero
/// extra copies and 2 MiB Transparent Huge Page backing.
///
/// For VMs with more than 2 GiB of RAM, the single backing `memfd` is split into two
/// `GuestMemoryMmap` regions around the 32-bit PCI MMIO hole:
/// - Low RAM:  GPA `0x0000_0000 .. low_ram_size()` (memfd offset `0`)
/// - High RAM: GPA `0x1_0000_0000 .. 0x1_0000_0000 + high_ram_size()` (memfd offset `low_ram_size()`)
pub struct GuestMemory {
    fd: OwnedFd,
    mmap: Arc<GuestMemoryMmap>,
    size: usize,
    /// Size in bytes of the active protected TSEG SMRAM region at the top of Low RAM
    /// (`[low_ram_size - protected_tseg_size, low_ram_size)`). Zero means TSEG is not
    /// currently protected from device DMA.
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

        // SAFETY: `name` is a valid NUL-terminated C string; `MFD_CLOEXEC | MFD_ALLOW_SEALING`
        // are standard Linux flags.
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
        let trunc = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
        if trunc < 0 {
            return Err(VmmError::Memory(format!(
                "ftruncate({size}) failed: {}",
                io::Error::last_os_error()
            )));
        }

        let low_size = size.min(PCI_MMIO_HOLE_START as usize);
        let high_size = size.saturating_sub(PCI_MMIO_HOLE_START as usize);

        let mut ranges: Vec<(GuestAddress, usize, Option<FileOffset>)> = Vec::with_capacity(2);
        let low_file = File::from(fd.try_clone()?);
        ranges.push((
            GuestAddress(0),
            low_size,
            Some(FileOffset::new(low_file, 0)),
        ));
        if high_size > 0 {
            let high_file = File::from(fd.try_clone()?);
            ranges.push((
                GuestAddress(HIGH_RAM_START),
                high_size,
                Some(FileOffset::new(high_file, low_size as u64)),
            ));
        }

        let mmap = GuestMemoryMmap::from_ranges_with_files(ranges)
            .map_err(|err| VmmError::Memory(format!("GuestMemoryMmap init failed: {err}")))?;

        // Hint 2 MiB Transparent Huge Pages on every mapped guest RAM region (best-effort).
        for region in mmap.iter() {
            // SAFETY: `region.as_ptr()` and `region.len()` describe a valid `mmap` range.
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

    /// Updates the protected TSEG SMRAM region size at the top of Low RAM.
    ///
    /// When `tseg_size > 0`, `[low_ram_size - tseg_size, low_ram_size)` is hidden from
    /// all device DMA (`DmaMemory`) and vhost memory tables.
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
        let base = low.saturating_sub(sz);
        Some((base, low))
    }

    /// Creates a restricted device-DMA view over this guest RAM.
    pub fn dma_view(self: &Arc<Self>) -> DmaMemory {
        DmaMemory {
            mem: Arc::clone(self),
        }
    }

    /// Enables or disables tracking of host userspace writes (e.g. VirtIO DMA)
    /// into guest RAM so CoW checkpoints/rewinds never miss device-written pages.
    pub fn set_userspace_dirty_tracking(&self, enabled: bool) {
        self.track_userspace_dirty.store(enabled, Ordering::Release);
        if !enabled {
            self.userspace_dirty_pages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    /// Drains all 4 KiB-aligned GPAs dirtied by host userspace writes since the last drain.
    pub fn take_userspace_dirty_pages(&self) -> Vec<u64> {
        let mut set = self
            .userspace_dirty_pages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set.drain().collect()
    }

    /// Writes `data` directly without recording a userspace dirty page (used by rewind).
    pub fn write_slice_untracked(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.mmap
            .write_slice(data, GuestAddress(gpa))
            .map_err(|err| {
                VmmError::Memory(format!("write_slice({gpa:#x}, {}): {err}", data.len()))
            })
    }

    /// Returns the underlying `rust-vmm` `GuestMemoryMmap` for `virtio-queue` & `vhost`.
    pub fn mmap(&self) -> &GuestMemoryMmap {
        &self.mmap
    }

    /// Returns a cloned `Arc<GuestMemoryMmap>` for `vhost-kern` backends (`vhost-vsock`).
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

    /// Returns `(gpa, size, host_ptr)` for each contiguous guest RAM region to register with KVM.
    pub fn kvm_regions(&self) -> Vec<(u64, u64, u64)> {
        self.mmap
            .iter()
            .map(|r| (r.start_addr().raw_value(), r.len(), r.as_ptr() as u64))
            .collect()
    }

    /// Returns allocated (non-hole) `(gpa, len)` byte extents in the backing `memfd`
    /// using `SEEK_DATA` / `SEEK_HOLE`, skipping untouched zero pages in O(extents)
    /// without faulting them into the page table.
    ///
    /// Falls back to full `kvm_regions()` if `SEEK_DATA` is unsupported.
    pub fn allocated_data_ranges(&self) -> Vec<(u64, u64)> {
        let fd = self.fd.as_raw_fd();
        let low_size = self.low_ram_size() as u64;
        let total_size = self.size as u64;
        let mut out = Vec::new();
        let mut off: u64 = 0;

        while off < total_size {
            // SAFETY: `fd` is a valid open `memfd` owned by `self`; `SEEK_DATA` only queries
            // extent metadata and does not mutate file contents.
            let data_start = unsafe { libc::lseek(fd, off as libc::off_t, libc::SEEK_DATA) };
            if data_start < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENXIO) {
                    // No more data extents before EOF.
                    break;
                }
                // `SEEK_DATA` unsupported: fall back to full regions.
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
            // SAFETY: `fd` is a valid open `memfd`; `SEEK_HOLE` finds the end of the data extent.
            let data_end = unsafe { libc::lseek(fd, data_start as libc::off_t, libc::SEEK_HOLE) };
            let data_end = if data_end < 0 {
                total_size
            } else {
                (data_end as u64).min(total_size)
            };
            if data_end <= data_start {
                break;
            }

            // Map memfd `[data_start, data_end)` back to Low RAM (`0..low_size`) and
            // High RAM (`HIGH_RAM_START..`).
            if data_start < low_size {
                let low_end = data_end.min(low_size);
                out.push((data_start, low_end - data_start));
            }
            if data_end > low_size {
                let high_start = data_start.max(low_size);
                let gpa = HIGH_RAM_START + (high_start - low_size);
                out.push((gpa, data_end - high_start));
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

    /// Writes `data` into guest physical memory at `gpa`.
    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.mmap
            .write_slice(data, GuestAddress(gpa))
            .map_err(|err| {
                VmmError::Memory(format!("write_slice({gpa:#x}, {}): {err}", data.len()))
            })?;
        if self.track_userspace_dirty.load(Ordering::Acquire) && !data.is_empty() {
            let start_page = gpa & !0xfff;
            let end_page = gpa.saturating_add(data.len() as u64 - 1) & !0xfff;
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
        Ok(())
    }

    /// Reads `buf.len()` bytes from guest physical memory starting at `gpa`.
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
        let mut buf = [0u8; 2];
        self.read_slice(gpa, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    pub fn read_u32(&self, gpa: u64) -> Result<u32> {
        let mut buf = [0u8; 4];
        self.read_slice(gpa, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub fn read_u64(&self, gpa: u64) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read_slice(gpa, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }
}

/// Restricted device-DMA view over [`GuestMemory`].
///
/// Every VirtIO device, firmware DMA path, and vhost backend accesses guest RAM through
/// `DmaMemory` rather than raw [`GuestMemory`]. When UEFI Secure Boot / SMM closes TSEG,
/// `DmaMemory` rejects any read, write, host-slice translation, or vhost memory-table
/// entry overlapping `[tseg_base, low_ram_size)`.
#[derive(Clone)]
pub struct DmaMemory {
    mem: Arc<GuestMemory>,
}

impl DmaMemory {
    pub fn new(mem: Arc<GuestMemory>) -> Self {
        Self { mem }
    }

    /// Validates that `[gpa, gpa + len)` is within mapped guest RAM and does not overlap
    /// any protected TSEG SMRAM region.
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

    /// Reads `buf.len()` bytes from DMA-accessible guest memory starting at `gpa`.
    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        self.check_range(gpa, buf.len())?;
        self.mem.read_slice(gpa, buf)
    }

    /// Writes `data` into DMA-accessible guest memory starting at `gpa`.
    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        self.check_range(gpa, data.len())?;
        self.mem.write_slice(gpa, data)
    }

    pub fn read_u16(&self, gpa: u64) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_slice(gpa, &mut buf)?;
        Ok(u16::from_le_bytes(buf))
    }

    pub fn read_u32(&self, gpa: u64) -> Result<u32> {
        let mut buf = [0u8; 4];
        self.read_slice(gpa, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    pub fn read_u64(&self, gpa: u64) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read_slice(gpa, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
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

    /// Returns a host `VolatileSlice` for `[gpa, gpa + len)` after verifying DMA policy.
    pub fn get_host_slice(&self, gpa: u64, len: usize) -> Result<VolatileSlice<'_, ()>> {
        self.check_range(gpa, len)?;
        self.mem
            .mmap()
            .get_slice(GuestAddress(gpa), len)
            .map_err(|err| VmmError::Memory(format!("DMA get_host_slice({gpa:#x}, {len}): {err}")))
    }

    /// Translates `[gpa, gpa + len)` to a host virtual address after verifying DMA policy.
    pub fn get_host_address(&self, gpa: u64, len: usize) -> Result<u64> {
        self.check_range(gpa, len)?;
        let ptr = self
            .mem
            .mmap()
            .get_host_address(GuestAddress(gpa))
            .map_err(|err| VmmError::Memory(format!("DMA get_host_address({gpa:#x}): {err}")))?;
        Ok(ptr as u64)
    }

    /// Builds `vhost` memory regions excluding any active protected TSEG SMRAM range.
    pub fn vhost_memory_regions(&self) -> Vec<VhostUserMemoryRegionInfo> {
        let protected = self.mem.protected_tseg_range();
        let mut regions = Vec::new();
        for region in self.mem.mmap().iter() {
            let Ok(mut info) = VhostUserMemoryRegionInfo::from_guest_region(region) else {
                continue;
            };
            if let Some((tseg_base, tseg_end)) = protected {
                let reg_start = info.guest_phys_addr;
                let reg_end = reg_start.saturating_add(info.memory_size);
                if reg_start < tseg_end && reg_end > tseg_base {
                    // TSEG sits at the top of Low RAM; clamp the advertised region to `tseg_base`.
                    let clamped_size = tseg_base.saturating_sub(reg_start);
                    if clamped_size == 0 {
                        continue;
                    }
                    info.memory_size = clamped_size;
                }
            }
            regions.push(info);
        }
        regions
    }

    /// Returns the underlying `GuestMemoryMmap` for `virtio-queue` ring access after
    /// the caller has validated ring and descriptor ranges via [`Self::check_range`].
    pub(crate) fn raw_mmap(&self) -> &GuestMemoryMmap {
        self.mem.mmap()
    }

    /// Marks `[gpa, gpa + len)` as dirtied by host userspace writes (for direct `vm-memory`
    /// ring updates performed by `virtio-queue`).
    pub(crate) fn mark_dirty_range(&self, gpa: u64, len: usize) {
        if self.mem.track_userspace_dirty.load(Ordering::Acquire) && len > 0 {
            let start_page = gpa & !0xfff;
            let end_page = gpa.saturating_add(len as u64 - 1) & !0xfff;
            let mut set = self
                .mem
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_memory_blocks_protected_tseg_and_clamps_vhost_regions() {
        let mem = Arc::new(GuestMemory::new(4 * 1024 * 1024).unwrap());
        let dma = mem.dma_view();

        // Initially TSEG is open: DMA at top 1 MiB succeeds.
        assert!(dma.write_u32(0x30_0000, 0xdead_beef).is_ok());
        assert_eq!(dma.read_u32(0x30_0000).unwrap(), 0xdead_beef);
        assert_eq!(dma.vhost_memory_regions()[0].memory_size, 4 * 1024 * 1024);

        // Close top 1 MiB as TSEG: [0x30_0000, 0x40_0000).
        mem.set_protected_tseg_size(1024 * 1024);

        // Reads, writes, boundary-straddling accesses, and host slices into TSEG must fail.
        assert!(dma.read_u32(0x30_0000).is_err());
        assert!(dma.write_u32(0x30_0000, 0x1234).is_err());
        assert!(dma.check_range(0x2f_fff0, 32).is_err());
        assert!(dma.get_host_slice(0x30_0000, 64).is_err());
        assert!(dma.get_host_address(0x30_0000, 64).is_err());

        // Normal RAM below TSEG remains accessible.
        assert!(dma.write_u32(0x2f_fff0, 0x42).is_ok());
        assert_eq!(dma.read_u32(0x2f_fff0).unwrap(), 0x42);

        // vhost memory regions must exclude TSEG.
        let regions = dma.vhost_memory_regions();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].guest_phys_addr, 0);
        assert_eq!(regions[0].memory_size, 3 * 1024 * 1024);

        // Re-opening TSEG restores access.
        mem.set_protected_tseg_size(0);
        assert_eq!(dma.read_u32(0x30_0000).unwrap(), 0xdead_beef);
    }
}
