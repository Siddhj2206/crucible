//! Modern VirtIO 1.1+ Block device (`virtio-blk`, device ID 2).
//!
//! Supports sparse raw disks and read-only images using stateless positional I/O
//! (`pread`/`pwrite` via `FileExt`), `VIRTIO_BLK_F_DISCARD` / `VIRTIO_BLK_F_WRITE_ZEROES`
//! (`fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` so guest `fstrim` frees host
//! disk space live), and zero-copy Btrfs/XFS `FICLONE` reflink snapshots.

#![allow(
    unsafe_code,
    reason = "Audited Linux fallocate(FALLOC_FL_PUNCH_HOLE) and FICLONE reflink ioctl"
)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{QueueLimits, VIRTIO_DEVICE_BLK, VIRTIO_F_VERSION_1, VirtQueue, VirtioDevice};

const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_DISCARD: u64 = 1 << 13;
const VIRTIO_BLK_F_WRITE_ZEROES: u64 = 1 << 14;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_T_DISCARD: u32 = 11;
const VIRTIO_BLK_T_WRITE_ZEROES: u32 = 13;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const SECTOR_SIZE: u64 = 512;

/// Linux `FICLONE` ioctl number (`_IOW(0x94, 9, int)`).
const FICLONE: libc::c_ulong = 0x4004_9409;

/// Creates an instant copy-on-write clone of `src` at `dst` using Linux `FICLONE`
/// (Btrfs/XFS), falling back to a sparse file copy on filesystems without reflink support.
pub fn clone_disk_reflink(src: &Path, dst: &Path) -> Result<bool> {
    let src_file = File::open(src)?;
    let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;

    // SAFETY: `dst_file` and `src_file` are valid open file descriptors; `FICLONE` takes `src_fd`.
    let ret = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
    if ret == 0 {
        return Ok(true);
    }
    drop(dst_file);
    std::fs::copy(src, dst)?;
    Ok(false)
}

/// Restores `dst_file` in-place from a snapshot at `snap_path` using Linux `FICLONE`
/// (O(1) extent replacement on Btrfs/XFS), falling back to positional byte copy.
pub fn restore_disk_reflink(snap_path: &Path, dst_file: &File) -> Result<bool> {
    let snap_file = File::open(snap_path)?;
    // SAFETY: `dst_file` and `snap_file` are valid open file descriptors; `FICLONE`
    // atomically replaces `dst_file`'s extents with `snap_file`'s on CoW filesystems.
    let ret = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, snap_file.as_raw_fd()) };
    if ret == 0 {
        let _ = dst_file.sync_data();
        return Ok(true);
    }
    let len = snap_file.metadata()?.len();
    dst_file.set_len(len)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut off = 0u64;
    while off < len {
        let to_read = ((len - off) as usize).min(buf.len());
        snap_file.read_exact_at(&mut buf[..to_read], off)?;
        dst_file.write_all_at(&buf[..to_read], off)?;
        off += to_read as u64;
    }
    let _ = dst_file.sync_data();
    Ok(false)
}

/// Thread-safe handle to a writable `VirtioBlk` backing file for instant CoW checkpoints.
#[derive(Clone)]
pub struct DiskCheckpointHandle {
    path: PathBuf,
    file: Arc<Mutex<File>>,
}

impl DiskCheckpointHandle {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Flushes pending writes and creates an instant `FICLONE` reflink snapshot at `dst`.
    pub fn snapshot_to(&self, dst: &Path) -> Result<bool> {
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.sync_data();
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _ = std::fs::remove_file(dst);
        let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
        // SAFETY: Both `dst_file` and `guard` are valid open file descriptors.
        let ret = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, guard.as_raw_fd()) };
        if ret == 0 {
            return Ok(true);
        }
        drop(dst_file);
        drop(guard);
        std::fs::copy(&self.path, dst)?;
        Ok(false)
    }

    /// Restores the active disk file in-place from a previously taken snapshot at `snap`.
    pub fn restore_from(&self, snap: &Path) -> Result<bool> {
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        restore_disk_reflink(snap, &guard)
    }
}

/// VirtIO Block device backed by a host file (sparse raw disk image or ISO).
pub struct VirtioBlk {
    path: PathBuf,
    file: Arc<Mutex<File>>,
    capacity_sectors: u64,
    read_only: bool,
    serial_id: String,
}

impl VirtioBlk {
    /// Opens a host file as a VirtIO block device.
    pub fn open(path: &Path, read_only: bool, serial_id: impl Into<String>) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        let capacity_sectors = len / SECTOR_SIZE;
        Ok(Self {
            path: path.to_path_buf(),
            file: Arc::new(Mutex::new(file)),
            capacity_sectors,
            read_only,
            serial_id: serial_id.into(),
        })
    }

    /// Returns a checkpoint handle if this block device is writable.
    pub fn checkpoint_handle(&self) -> Option<DiskCheckpointHandle> {
        (!self.read_only).then(|| DiskCheckpointHandle {
            path: self.path.clone(),
            file: Arc::clone(&self.file),
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `guard` is a valid writable fd; `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`
        // zeroes the range and releases backing blocks on sparse/CoW filesystems.
        let ret = unsafe {
            libc::fallocate(
                guard.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                offset as libc::off_t,
                len as libc::off_t,
            )
        };
        if ret < 0 {
            let err = io::Error::last_os_error();
            // EOPNOTSUPP is harmless for DISCARD; WRITE_ZEROES falls back to explicit zero write.
            return Err(err);
        }
        Ok(())
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_BLK
    }

    fn features(&self) -> u64 {
        let mut f = VIRTIO_F_VERSION_1
            | VIRTIO_BLK_F_SIZE_MAX
            | VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            f |= VIRTIO_BLK_F_RO;
        } else {
            f |= VIRTIO_BLK_F_DISCARD | VIRTIO_BLK_F_WRITE_ZEROES;
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[256]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 64];
        cfg[0..8].copy_from_slice(&self.capacity_sectors.to_le_bytes());
        cfg[8..12].copy_from_slice(&(1024u32 * 1024).to_le_bytes()); // size_max = 1 MiB
        cfg[12..16].copy_from_slice(&128u32.to_le_bytes()); // seg_max = 128
        cfg[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes()); // blk_size = 512
        // Discard & write-zeroes limits (offsets 36..56 per VirtIO 1.2)
        cfg[36..40].copy_from_slice(&0x10_0000u32.to_le_bytes()); // max_discard_sectors (512 MiB)
        cfg[40..44].copy_from_slice(&1u32.to_le_bytes()); // max_discard_seg
        cfg[44..48].copy_from_slice(&8u32.to_le_bytes()); // discard_sector_alignment (4 KiB)
        cfg[48..52].copy_from_slice(&0x10_0000u32.to_le_bytes()); // max_write_zeroes_sectors
        cfg[52..56].copy_from_slice(&1u32.to_le_bytes()); // max_write_zeroes_seg
        cfg[56] = 1; // write_zeroes_may_unmap = true

        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(
        &mut self,
        _queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        let mut notified = false;
        const BLK_LIMITS: QueueLimits = QueueLimits {
            max_descs: 130, // header + seg_max (128) + status
            max_readable_bytes: 16 * 1024 * 1024,
            max_writable_bytes: 16 * 1024 * 1024,
        };

        while let Some(chain) = queue.pop_validated(mem, BLK_LIMITS)? {
            // VirtIO block requests require at least one readable header (>= 16 bytes)
            // and one writable status byte at the end of the writable descriptors.
            let Some(hdr_desc) = chain.readable.first() else {
                if queue.push_used(mem, chain.head, 0)? {
                    notified = true;
                }
                continue;
            };
            let Some(status_desc) = chain.writable.last() else {
                if queue.push_used(mem, chain.head, 0)? {
                    notified = true;
                }
                continue;
            };
            if status_desc.len < 1 {
                if queue.push_used(mem, chain.head, 0)? {
                    notified = true;
                }
                continue;
            }

            let mut hdr = [0u8; 16];
            if hdr_desc.len < 16 || mem.read_slice(hdr_desc.addr, &mut hdr).is_err() {
                let _ = mem.write_slice(status_desc.addr, &[VIRTIO_BLK_S_IOERR]);
                if queue.push_used(mem, chain.head, 1)? {
                    notified = true;
                }
                continue;
            }

            let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let sector = u64::from_le_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);

            let data_in_descs = &chain.writable[..chain.writable.len() - 1];
            let data_out_descs = &chain.readable[1..];

            let mut status = VIRTIO_BLK_S_OK;
            let mut total_written = 0u32;

            let capacity_bytes = self.capacity_sectors.saturating_mul(SECTOR_SIZE);
            const MAX_CHUNK_BYTES: usize = 1024 * 1024; // 1 MiB bounded I/O staging buffer

            match req_type {
                VIRTIO_BLK_T_IN => {
                    let Some(mut file_offset) = sector.checked_mul(SECTOR_SIZE) else {
                        status = VIRTIO_BLK_S_IOERR;
                        let _ = mem.write_slice(status_desc.addr, &[status]);
                        if queue.push_used(mem, chain.head, 1)? {
                            notified = true;
                        }
                        continue;
                    };
                    let mut buf = Vec::new();
                    for desc in data_in_descs {
                        if desc.len == 0 {
                            continue;
                        }
                        let Some(end_off) = file_offset.checked_add(u64::from(desc.len)) else {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        };
                        if end_off > capacity_bytes {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        let mut rem = desc.len as usize;
                        let mut gpa = desc.addr;
                        while rem > 0 {
                            let chunk_len = rem.min(MAX_CHUNK_BYTES);
                            buf.resize(chunk_len, 0);
                            let file_guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
                            let read_res = file_guard.read_exact_at(&mut buf, file_offset);
                            drop(file_guard);
                            if read_res.is_err() {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                            if mem.write_slice(gpa, &buf).is_err() {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                            file_offset += chunk_len as u64;
                            gpa = gpa.saturating_add(chunk_len as u64);
                            total_written = total_written.saturating_add(chunk_len as u32);
                            rem -= chunk_len;
                        }
                        if status != VIRTIO_BLK_S_OK {
                            break;
                        }
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    if self.read_only {
                        status = VIRTIO_BLK_S_IOERR;
                    } else if let Some(mut file_offset) = sector.checked_mul(SECTOR_SIZE) {
                        let mut buf = Vec::new();
                        for desc in data_out_descs {
                            if desc.len == 0 {
                                continue;
                            }
                            let Some(end_off) = file_offset.checked_add(u64::from(desc.len)) else {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            };
                            if end_off > capacity_bytes {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                            let mut rem = desc.len as usize;
                            let mut gpa = desc.addr;
                            while rem > 0 {
                                let chunk_len = rem.min(MAX_CHUNK_BYTES);
                                buf.resize(chunk_len, 0);
                                let write_ok = mem.read_slice(gpa, &mut buf).is_ok()
                                    && self
                                        .file
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .write_all_at(&buf, file_offset)
                                        .is_ok();
                                if !write_ok {
                                    status = VIRTIO_BLK_S_IOERR;
                                    break;
                                }
                                file_offset += chunk_len as u64;
                                gpa = gpa.saturating_add(chunk_len as u64);
                                rem -= chunk_len;
                            }
                            if status != VIRTIO_BLK_S_OK {
                                break;
                            }
                        }
                    } else {
                        status = VIRTIO_BLK_S_IOERR;
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if !self.read_only
                        && self
                            .file
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .sync_data()
                            .is_err()
                    {
                        status = VIRTIO_BLK_S_IOERR;
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    let mut id_bytes = [0u8; 20];
                    let raw = self.serial_id.as_bytes();
                    let n = raw.len().min(20);
                    id_bytes[..n].copy_from_slice(&raw[..n]);
                    if let Some(desc) = data_in_descs.first() {
                        let write_len = (desc.len as usize).min(20);
                        if mem.write_slice(desc.addr, &id_bytes[..write_len]).is_ok() {
                            total_written = total_written.saturating_add(write_len as u32);
                        } else {
                            status = VIRTIO_BLK_S_IOERR;
                        }
                    }
                }
                VIRTIO_BLK_T_DISCARD | VIRTIO_BLK_T_WRITE_ZEROES => {
                    if self.read_only {
                        status = VIRTIO_BLK_S_IOERR;
                    } else {
                        for desc in data_out_descs {
                            if desc.len < 16 {
                                continue;
                            }
                            let mut seg = [0u8; 16];
                            if mem.read_slice(desc.addr, &mut seg).is_err() {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                            let seg_sector = u64::from_le_bytes([
                                seg[0], seg[1], seg[2], seg[3], seg[4], seg[5], seg[6], seg[7],
                            ]);
                            let num_sectors =
                                u64::from(u32::from_le_bytes([seg[8], seg[9], seg[10], seg[11]]));
                            let (Some(off), Some(len)) = (
                                seg_sector.checked_mul(SECTOR_SIZE),
                                num_sectors.checked_mul(SECTOR_SIZE),
                            ) else {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            };
                            if off.checked_add(len).is_none_or(|end| end > capacity_bytes) {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                            if self.punch_hole(off, len).is_err()
                                && req_type == VIRTIO_BLK_T_WRITE_ZEROES
                            {
                                // Fallback: explicitly zero-fill if FS doesn't support hole punch.
                                let chunk = vec![0u8; (len as usize).min(65536)];
                                let mut rem = len;
                                let mut cur = off;
                                while rem > 0 {
                                    let n = (rem as usize).min(chunk.len());
                                    if self
                                        .file
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .write_all_at(&chunk[..n], cur)
                                        .is_err()
                                    {
                                        status = VIRTIO_BLK_S_IOERR;
                                        break;
                                    }
                                    cur += n as u64;
                                    rem -= n as u64;
                                }
                            }
                        }
                    }
                }
                _ => {
                    status = VIRTIO_BLK_S_UNSUPP;
                }
            }

            let _ = mem.write_slice(status_desc.addr, &[status]);
            if queue.push_used(mem, chain.head, total_written.saturating_add(1))? {
                notified = true;
            }
        }

        Ok(notified)
    }
}
