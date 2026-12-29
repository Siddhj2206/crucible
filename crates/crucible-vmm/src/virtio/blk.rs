//! Modern VirtIO 1.1+ Block device (`virtio-blk`, device ID 2).
//!
//! Zero `unsafe` code: uses `rustix::fs::fallocate` for `DISCARD`/`WRITE_ZEROES`
//! hole punching and `rustix::fs::ioctl_ficlone` for instant Btrfs/XFS reflink
//! snapshots, behind a validated [`BlockRequest`] + [`BlockBackend`] boundary.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rustix::fs::{FallocateFlags, fallocate, ioctl_ficlone};

use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{
    QueueLimits, VIRTIO_DEVICE_BLK, VIRTIO_F_VERSION_1, ValidatedDesc, VirtQueue, VirtioDevice,
};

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
const SIZE_MAX_BYTES: u32 = 1024 * 1024;
const SEG_MAX: u32 = 128;

/// Creates an instant copy-on-write clone of `src` at `dst` using Linux `FICLONE`
/// (Btrfs/XFS), falling back to a file copy on filesystems without reflink support.
pub fn clone_disk_reflink(src: &Path, dst: &Path) -> Result<bool> {
    let src_file = File::open(src)?;
    let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    if ioctl_ficlone(&dst_file, &src_file).is_ok() {
        return Ok(true);
    }
    drop(dst_file);
    std::fs::copy(src, dst)?;
    Ok(false)
}

/// Restores `dst_file` in-place from a snapshot at `snap_path` using Linux `FICLONE`
/// (O(1) atomic extent replacement on Btrfs/XFS), falling back to a full byte copy.
pub fn restore_disk_reflink(snap_path: &Path, dst_file: &File) -> Result<bool> {
    let snap_file = File::open(snap_path)?;
    if ioctl_ficlone(dst_file, &snap_file).is_ok() {
        dst_file.sync_data()?;
        return Ok(true);
    }
    let len = snap_file.metadata()?.len();
    dst_file.set_len(len)?;
    let mut buf = vec![0u8; SIZE_MAX_BYTES as usize];
    let mut off = 0u64;
    while off < len {
        let to_read = ((len - off) as usize).min(buf.len());
        snap_file.read_exact_at(&mut buf[..to_read], off)?;
        dst_file.write_all_at(&buf[..to_read], off)?;
        off += to_read as u64;
    }
    dst_file.sync_data()?;
    Ok(false)
}

/// Thread-safe handle to a writable `VirtioBlk` backing file for instant CoW checkpoints.
#[derive(Clone)]
pub struct DiskCheckpointHandle {
    path: PathBuf,
    file: Arc<Mutex<File>>,
    in_flight: Arc<AtomicUsize>,
}

impl DiskCheckpointHandle {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of currently executing block requests on this disk.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Flushes pending writes and creates an instant `FICLONE` reflink snapshot at `dst`.
    /// Propagates durability (`sync_data`) errors instead of silently ignoring them.
    pub fn snapshot_to(&self, dst: &Path) -> Result<bool> {
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        guard.sync_data()?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = dst.with_extension("tmp.snap");
        let _ = std::fs::remove_file(&tmp);
        let dst_file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let reflinked = if ioctl_ficlone(&dst_file, &*guard).is_ok() {
            dst_file.sync_data()?;
            true
        } else {
            drop(dst_file);
            std::fs::copy(&self.path, &tmp)?;
            false
        };
        std::fs::rename(&tmp, dst)?;
        Ok(reflinked)
    }

    /// Restores the active disk file in-place from a previously taken snapshot at `snap`.
    pub fn restore_from(&self, snap: &Path) -> Result<bool> {
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        restore_disk_reflink(snap, &guard)
    }
}

/// Storage backend abstraction for [`VirtioBlk`].
pub trait BlockBackend: Send {
    fn capacity_bytes(&self) -> u64;
    fn read_only(&self) -> bool;
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
    fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()>;
    fn drain(&self) -> io::Result<()> {
        self.flush()
    }
}

/// Synchronous positional-I/O file backend (`pread`/`pwrite`/`fallocate`).
struct FileBlockBackend {
    file: Arc<Mutex<File>>,
    capacity_bytes: u64,
    read_only: bool,
}

impl BlockBackend for FileBlockBackend {
    fn capacity_bytes(&self) -> u64 {
        self.capacity_bytes
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_exact_at(buf, offset)
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all_at(buf, offset)
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        self.file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync_data()
    }

    fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        fallocate(
            &*guard,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            offset,
            len,
        )
        .map_err(io::Error::from)
    }
}

/// Validated VirtIO block request parsed from a descriptor chain.
#[derive(Debug)]
enum BlockOp<'a> {
    Read {
        offset: u64,
        descs: &'a [ValidatedDesc],
    },
    Write {
        offset: u64,
        descs: &'a [ValidatedDesc],
    },
    Flush,
    GetId {
        desc: Option<ValidatedDesc>,
    },
    Discard {
        write_zeroes: bool,
        descs: &'a [ValidatedDesc],
    },
    Unsupported,
}

fn validate_data_segments(descs: &[ValidatedDesc], offset: u64, capacity_bytes: u64) -> bool {
    if descs.len() > SEG_MAX as usize {
        return false;
    }
    let mut cur = offset;
    for d in descs {
        if d.len > SIZE_MAX_BYTES {
            return false;
        }
        let Some(next) = cur.checked_add(u64::from(d.len)) else {
            return false;
        };
        if next > capacity_bytes {
            return false;
        }
        cur = next;
    }
    true
}

fn parse_request<'a>(
    readable: &'a [ValidatedDesc],
    writable: &'a [ValidatedDesc],
    mem: &DmaMemory,
    capacity_bytes: u64,
) -> std::result::Result<(BlockOp<'a>, ValidatedDesc), Option<ValidatedDesc>> {
    let status_desc = match writable.last().copied() {
        Some(d) if d.len >= 1 => d,
        _ => return Err(None),
    };
    let Some(hdr_desc) = readable.first() else {
        return Err(Some(status_desc));
    };
    let mut hdr = [0u8; 16];
    if hdr_desc.len < 16 || mem.read_slice(hdr_desc.addr, &mut hdr).is_err() {
        return Err(Some(status_desc));
    }

    let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let sector = u64::from_le_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);
    let data_in = &writable[..writable.len() - 1];
    let data_out = &readable[1..];

    let op = match req_type {
        VIRTIO_BLK_T_IN => {
            let Some(offset) = sector.checked_mul(SECTOR_SIZE) else {
                return Err(Some(status_desc));
            };
            if !data_out.is_empty() || !validate_data_segments(data_in, offset, capacity_bytes) {
                return Err(Some(status_desc));
            }
            BlockOp::Read {
                offset,
                descs: data_in,
            }
        }
        VIRTIO_BLK_T_OUT => {
            let Some(offset) = sector.checked_mul(SECTOR_SIZE) else {
                return Err(Some(status_desc));
            };
            if !data_in.is_empty() || !validate_data_segments(data_out, offset, capacity_bytes) {
                return Err(Some(status_desc));
            }
            BlockOp::Write {
                offset,
                descs: data_out,
            }
        }
        VIRTIO_BLK_T_FLUSH => BlockOp::Flush,
        VIRTIO_BLK_T_GET_ID => BlockOp::GetId {
            desc: data_in.first().copied(),
        },
        VIRTIO_BLK_T_DISCARD | VIRTIO_BLK_T_WRITE_ZEROES => {
            if !data_in.is_empty() || data_out.len() > SEG_MAX as usize {
                return Err(Some(status_desc));
            }
            BlockOp::Discard {
                write_zeroes: req_type == VIRTIO_BLK_T_WRITE_ZEROES,
                descs: data_out,
            }
        }
        _ => BlockOp::Unsupported,
    };

    Ok((op, status_desc))
}

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// VirtIO Block device backed by a host file (sparse raw disk image or ISO).
pub struct VirtioBlk {
    path: PathBuf,
    file: Arc<Mutex<File>>,
    backend: Box<dyn BlockBackend>,
    capacity_sectors: u64,
    serial_id: String,
    in_flight: Arc<AtomicUsize>,
    scratch: Vec<u8>,
}

impl VirtioBlk {
    /// Opens a host file as a VirtIO block device.
    pub fn open(path: &Path, read_only: bool, serial_id: impl Into<String>) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        let capacity_sectors = len / SECTOR_SIZE;
        let capacity_bytes = capacity_sectors.saturating_mul(SECTOR_SIZE);
        let shared = Arc::new(Mutex::new(file));
        let backend = Box::new(FileBlockBackend {
            file: Arc::clone(&shared),
            capacity_bytes,
            read_only,
        });
        Ok(Self {
            path: path.to_path_buf(),
            file: shared,
            backend,
            capacity_sectors,
            serial_id: serial_id.into(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            scratch: Vec::new(),
        })
    }

    /// Returns a checkpoint handle if this block device is writable.
    pub fn checkpoint_handle(&self) -> Option<DiskCheckpointHandle> {
        (!self.backend.read_only()).then(|| DiskCheckpointHandle {
            path: self.path.clone(),
            file: Arc::clone(&self.file),
            in_flight: Arc::clone(&self.in_flight),
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    fn execute_op(&mut self, op: BlockOp<'_>, mem: &DmaMemory) -> (u8, u32) {
        let capacity_bytes = self.backend.capacity_bytes();
        match op {
            BlockOp::Read { mut offset, descs } => {
                let mut total_written = 0u32;
                for desc in descs {
                    if desc.len == 0 {
                        continue;
                    }
                    let len = desc.len as usize;
                    self.scratch.resize(len, 0);
                    if self
                        .backend
                        .read_exact_at(offset, &mut self.scratch)
                        .is_err()
                        || mem.write_slice(desc.addr, &self.scratch).is_err()
                    {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    offset += desc.len as u64;
                    total_written = total_written.saturating_add(desc.len);
                }
                (VIRTIO_BLK_S_OK, total_written)
            }
            BlockOp::Write { mut offset, descs } => {
                if self.backend.read_only() {
                    return (VIRTIO_BLK_S_IOERR, 0);
                }
                for desc in descs {
                    if desc.len == 0 {
                        continue;
                    }
                    let len = desc.len as usize;
                    self.scratch.resize(len, 0);
                    if mem.read_slice(desc.addr, &mut self.scratch).is_err()
                        || self.backend.write_all_at(offset, &self.scratch).is_err()
                    {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    offset += desc.len as u64;
                }
                (VIRTIO_BLK_S_OK, 0)
            }
            BlockOp::Flush => {
                if self.backend.flush().is_err() {
                    (VIRTIO_BLK_S_IOERR, 0)
                } else {
                    (VIRTIO_BLK_S_OK, 0)
                }
            }
            BlockOp::GetId { desc } => {
                let mut id_bytes = [0u8; 20];
                let raw = self.serial_id.as_bytes();
                let n = raw.len().min(20);
                id_bytes[..n].copy_from_slice(&raw[..n]);
                if let Some(d) = desc {
                    let write_len = (d.len as usize).min(20);
                    if mem.write_slice(d.addr, &id_bytes[..write_len]).is_ok() {
                        (VIRTIO_BLK_S_OK, write_len as u32)
                    } else {
                        (VIRTIO_BLK_S_IOERR, 0)
                    }
                } else {
                    (VIRTIO_BLK_S_OK, 0)
                }
            }
            BlockOp::Discard {
                write_zeroes,
                descs,
            } => {
                if self.backend.read_only() {
                    return (VIRTIO_BLK_S_IOERR, 0);
                }
                for desc in descs {
                    if desc.len < 16 {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    let mut seg = [0u8; 16];
                    if mem.read_slice(desc.addr, &mut seg).is_err() {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    let seg_sector = u64::from_le_bytes(seg[0..8].try_into().unwrap_or([0; 8]));
                    let num_sectors =
                        u64::from(u32::from_le_bytes(seg[8..12].try_into().unwrap_or([0; 4])));
                    let (Some(off), Some(len)) = (
                        seg_sector.checked_mul(SECTOR_SIZE),
                        num_sectors.checked_mul(SECTOR_SIZE),
                    ) else {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    };
                    if off.checked_add(len).is_none_or(|end| end > capacity_bytes) {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    if self.backend.punch_hole(off, len).is_err() && write_zeroes {
                        let chunk = vec![0u8; (len as usize).min(65_536)];
                        let mut rem = len;
                        let mut cur = off;
                        while rem > 0 {
                            let n = (rem as usize).min(chunk.len());
                            if self.backend.write_all_at(cur, &chunk[..n]).is_err() {
                                return (VIRTIO_BLK_S_IOERR, 0);
                            }
                            cur += n as u64;
                            rem -= n as u64;
                        }
                    }
                }
                (VIRTIO_BLK_S_OK, 0)
            }
            BlockOp::Unsupported => (VIRTIO_BLK_S_UNSUPP, 0),
        }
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
        if self.backend.read_only() {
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
        cfg[8..12].copy_from_slice(&SIZE_MAX_BYTES.to_le_bytes());
        cfg[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        cfg[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());
        cfg[36..40].copy_from_slice(&0x10_0000u32.to_le_bytes()); // max_discard_sectors
        cfg[40..44].copy_from_slice(&1u32.to_le_bytes()); // max_discard_seg
        cfg[44..48].copy_from_slice(&8u32.to_le_bytes()); // discard_sector_alignment
        cfg[48..52].copy_from_slice(&0x10_0000u32.to_le_bytes()); // max_write_zeroes_sectors
        cfg[52..56].copy_from_slice(&1u32.to_le_bytes()); // max_write_zeroes_seg
        cfg[56] = 1; // write_zeroes_may_unmap = true

        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn reset(&mut self) {
        let _ = self.backend.drain();
    }

    fn process_queue(
        &mut self,
        _queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        let mut notified = false;
        const BLK_LIMITS: QueueLimits = QueueLimits {
            max_descs: (SEG_MAX as usize) + 2,
            max_readable_bytes: 16 * 1024 * 1024,
            max_writable_bytes: 16 * 1024 * 1024,
        };

        while let Some(chain) = queue.pop_validated(mem, BLK_LIMITS)? {
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            let _guard = InFlightGuard(Arc::clone(&self.in_flight));

            let (status, written, status_desc) = match parse_request(
                &chain.readable,
                &chain.writable,
                mem,
                self.backend.capacity_bytes(),
            ) {
                Ok((op, st_desc)) => {
                    let (st, n) = self.execute_op(op, mem);
                    (st, n, Some(st_desc))
                }
                Err(st_desc) => (VIRTIO_BLK_S_IOERR, 0, st_desc),
            };

            let used_len = if let Some(st_desc) = status_desc {
                let _ = mem.write_slice(st_desc.addr, &[status]);
                written.saturating_add(1)
            } else {
                0
            };
            if queue.push_used(mem, chain.head, used_len)? {
                notified = true;
            }
        }

        Ok(notified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_data_segments_enforces_seg_max_size_max_and_capacity() {
        let ok = [ValidatedDesc {
            addr: 0x1000,
            len: 4096,
        }];
        assert!(validate_data_segments(&ok, 0, 8192));
        assert!(!validate_data_segments(&ok, 4097, 8192));

        let too_big = [ValidatedDesc {
            addr: 0x1000,
            len: SIZE_MAX_BYTES + 1,
        }];
        assert!(!validate_data_segments(&too_big, 0, 16 * 1024 * 1024));

        let too_many = vec![
            ValidatedDesc {
                addr: 0x1000,
                len: 512,
            };
            (SEG_MAX as usize) + 1
        ];
        assert!(!validate_data_segments(&too_many, 0, 16 * 1024 * 1024));
    }

    #[test]
    fn snapshot_and_restore_round_trip_without_unsafe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let disk_path = dir.path().join("disk.img");
        let snap_path = dir.path().join("snap.img");
        std::fs::write(&disk_path, vec![0xAAu8; 4096]).expect("write disk");

        let blk = VirtioBlk::open(&disk_path, false, "test-blk").expect("open blk");
        let handle = blk.checkpoint_handle().expect("writable handle");
        assert_eq!(handle.in_flight(), 0);
        handle.snapshot_to(&snap_path).expect("snapshot");

        std::fs::write(&disk_path, vec![0x55u8; 4096]).expect("mutate disk");
        handle.restore_from(&snap_path).expect("restore");
        assert_eq!(std::fs::read(&disk_path).expect("read"), vec![0xAAu8; 4096]);
    }
}
