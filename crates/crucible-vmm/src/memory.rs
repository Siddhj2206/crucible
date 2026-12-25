#![allow(
    unsafe_code,
    reason = "Audited memfd + mmap guest physical memory backing"
)]

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use crate::error::{Result, VmmError};

/// `memfd`-backed guest physical RAM.
///
/// Using `memfd_create` + `MAP_SHARED` instead of anonymous private memory makes guest RAM
/// immediately shareable with `vhost-user` backends (`passt`, `virtiofsd`, GPU workers)
/// with zero extra copies.
pub struct GuestMemory {
    fd: OwnedFd,
    ptr: *mut u8,
    size: usize,
}

// SAFETY: `GuestMemory` owns an immutable mapping pointer and size; concurrent reads/writes
// are synchronized at the VMM / guest-memory protocol layer (just like KVM guest RAM).
unsafe impl Send for GuestMemory {}
// SAFETY: Shared read/write access across vCPU & device worker threads matches KVM's memory model.
unsafe impl Sync for GuestMemory {}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was mmapped with `self.size` bytes in `GuestMemory::new`.
        unsafe {
            let _ = libc::munmap(self.ptr.cast::<libc::c_void>(), self.size);
        }
    }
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

        // SAFETY: `name` is a valid NUL-terminated C string; `MFD_CLOEXEC` is a standard Linux flag.
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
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

        // SAFETY: `fd` is a valid `size`-byte memfd; mapping `MAP_SHARED` allows vhost-user sharing.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(VmmError::Memory(format!(
                "mmap({size}) failed: {}",
                io::Error::last_os_error()
            )));
        }

        Ok(Self {
            fd,
            ptr: ptr.cast::<u8>(),
            size,
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn host_addr(&self) -> u64 {
        self.ptr as u64
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn check_bounds(&self, gpa: u64, len: usize) -> Result<usize> {
        let start = usize::try_from(gpa)
            .map_err(|_| VmmError::Memory(format!("guest address out of range: {gpa:#x}")))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| VmmError::Memory(format!("guest range overflow at {gpa:#x} + {len}")))?;
        if end > self.size {
            return Err(VmmError::Memory(format!(
                "guest access {gpa:#x}..{end:#x} exceeds RAM size {:#x}",
                self.size
            )));
        }
        Ok(start)
    }

    /// Writes `data` into guest physical memory at `gpa`.
    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        let start = self.check_bounds(gpa, data.len())?;
        // SAFETY: Bounds were verified against `self.size`; `data` does not overlap `self.ptr`.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(start), data.len());
        }
        Ok(())
    }

    /// Reads `buf.len()` bytes from guest physical memory starting at `gpa`.
    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        let start = self.check_bounds(gpa, buf.len())?;
        // SAFETY: Bounds were verified against `self.size`; `buf` does not overlap `self.ptr`.
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.add(start), buf.as_mut_ptr(), buf.len());
        }
        Ok(())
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
