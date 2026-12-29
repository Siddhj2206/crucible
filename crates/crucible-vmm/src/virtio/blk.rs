//! Modern VirtIO 1.1+ Block device (`virtio-blk`, device ID 2).

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use rustix::fs::{FallocateFlags, fallocate, ioctl_ficlone};

use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{
    QueueLimits, VIRTIO_DEVICE_BLK, VIRTIO_F_VERSION_1, ValidatedDesc, VirtQueue, VirtioDevice,
    copy_cfg,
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
        let n = ((len - off) as usize).min(buf.len());
        snap_file.read_exact_at(&mut buf[..n], off)?;
        dst_file.write_all_at(&buf[..n], off)?;
        off += n as u64;
    }
    dst_file.sync_data()?;
    Ok(false)
}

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
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn snapshot_to(&self, dst: &Path) -> Result<bool> {
        let guard = self.file.lock();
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

    pub fn restore_from(&self, snap: &Path) -> Result<bool> {
        restore_disk_reflink(snap, &self.file.lock())
    }
}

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
    descs
        .iter()
        .try_fold(offset, |cur, d| {
            (d.len <= SIZE_MAX_BYTES)
                .then(|| cur.checked_add(u64::from(d.len)))
                .flatten()
                .filter(|&end| end <= capacity_bytes)
        })
        .is_some()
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
    let mut hdr = [0u8; 16];
    if readable
        .first()
        .is_none_or(|d| d.len < 16 || mem.read_slice(d.addr, &mut hdr).is_err())
    {
        return Err(Some(status_desc));
    }
    let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let sector = u64::from_le_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);
    let (data_in, data_out) = (&writable[..writable.len() - 1], &readable[1..]);

    let op = match req_type {
        VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => {
            let offset = sector.checked_mul(SECTOR_SIZE).ok_or(Some(status_desc))?;
            let (used, unused) = if req_type == VIRTIO_BLK_T_IN {
                (data_in, data_out)
            } else {
                (data_out, data_in)
            };
            if !unused.is_empty() || !validate_data_segments(used, offset, capacity_bytes) {
                return Err(Some(status_desc));
            }
            if req_type == VIRTIO_BLK_T_IN {
                BlockOp::Read {
                    offset,
                    descs: used,
                }
            } else {
                BlockOp::Write {
                    offset,
                    descs: used,
                }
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

pub struct VirtioBlk {
    path: PathBuf,
    file: Arc<Mutex<File>>,
    capacity_sectors: u64,
    capacity_bytes: u64,
    read_only: bool,
    serial_id: String,
    in_flight: Arc<AtomicUsize>,
    scratch: Vec<u8>,
}

impl VirtioBlk {
    pub fn open(path: &Path, read_only: bool, serial_id: impl Into<String>) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let capacity_sectors = file.metadata()?.len() / SECTOR_SIZE;
        Ok(Self {
            path: path.to_path_buf(),
            file: Arc::new(Mutex::new(file)),
            capacity_sectors,
            capacity_bytes: capacity_sectors.saturating_mul(SECTOR_SIZE),
            read_only,
            serial_id: serial_id.into(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            scratch: Vec::new(),
        })
    }

    pub fn checkpoint_handle(&self) -> Option<DiskCheckpointHandle> {
        (!self.read_only).then(|| DiskCheckpointHandle {
            path: self.path.clone(),
            file: Arc::clone(&self.file),
            in_flight: Arc::clone(&self.in_flight),
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    fn execute_op(&mut self, op: BlockOp<'_>, mem: &DmaMemory) -> (u8, u32) {
        match op {
            BlockOp::Read { mut offset, descs } => {
                let mut written = 0u32;
                let file = self.file.lock();
                for d in descs {
                    if d.len == 0 {
                        continue;
                    }
                    self.scratch.resize(d.len as usize, 0);
                    if file.read_exact_at(&mut self.scratch, offset).is_err()
                        || mem.write_slice(d.addr, &self.scratch).is_err()
                    {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    offset += u64::from(d.len);
                    written = written.saturating_add(d.len);
                }
                (VIRTIO_BLK_S_OK, written)
            }
            BlockOp::Write { mut offset, descs } => {
                if self.read_only {
                    return (VIRTIO_BLK_S_IOERR, 0);
                }
                let file = self.file.lock();
                for d in descs {
                    if d.len == 0 {
                        continue;
                    }
                    self.scratch.resize(d.len as usize, 0);
                    if mem.read_slice(d.addr, &mut self.scratch).is_err()
                        || file.write_all_at(&self.scratch, offset).is_err()
                    {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    offset += u64::from(d.len);
                }
                (VIRTIO_BLK_S_OK, 0)
            }
            BlockOp::Flush => {
                if !self.read_only && self.file.lock().sync_data().is_err() {
                    (VIRTIO_BLK_S_IOERR, 0)
                } else {
                    (VIRTIO_BLK_S_OK, 0)
                }
            }
            BlockOp::GetId { desc } => {
                let mut id = [0u8; 20];
                let raw = self.serial_id.as_bytes();
                id[..raw.len().min(20)].copy_from_slice(&raw[..raw.len().min(20)]);
                if let Some(d) = desc {
                    let n = (d.len as usize).min(20);
                    if mem.write_slice(d.addr, &id[..n]).is_ok() {
                        (VIRTIO_BLK_S_OK, n as u32)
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
                if self.read_only {
                    return (VIRTIO_BLK_S_IOERR, 0);
                }
                let file = self.file.lock();
                for d in descs {
                    let mut seg = [0u8; 16];
                    if d.len < 16 || mem.read_slice(d.addr, &mut seg).is_err() {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    let seg_sec = u64::from_le_bytes([
                        seg[0], seg[1], seg[2], seg[3], seg[4], seg[5], seg[6], seg[7],
                    ]);
                    let num_sec = u64::from(u32::from_le_bytes([seg[8], seg[9], seg[10], seg[11]]));
                    let (Some(off), Some(len)) = (
                        seg_sec.checked_mul(SECTOR_SIZE),
                        num_sec.checked_mul(SECTOR_SIZE),
                    ) else {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    };
                    if off.checked_add(len).is_none_or(|e| e > self.capacity_bytes) {
                        return (VIRTIO_BLK_S_IOERR, 0);
                    }
                    if len > 0
                        && fallocate(
                            &*file,
                            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
                            off,
                            len,
                        )
                        .is_err()
                        && write_zeroes
                    {
                        let zeros = vec![0u8; (len as usize).min(65_536)];
                        let (mut rem, mut cur) = (len, off);
                        while rem > 0 {
                            let n = (rem as usize).min(zeros.len());
                            if file.write_all_at(&zeros[..n], cur).is_err() {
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
        cfg[8..12].copy_from_slice(&SIZE_MAX_BYTES.to_le_bytes());
        cfg[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        cfg[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());
        cfg[36..40].copy_from_slice(&0x10_0000u32.to_le_bytes());
        cfg[40..44].copy_from_slice(&1u32.to_le_bytes());
        cfg[44..48].copy_from_slice(&8u32.to_le_bytes());
        cfg[48..52].copy_from_slice(&0x10_0000u32.to_le_bytes());
        cfg[52..56].copy_from_slice(&1u32.to_le_bytes());
        cfg[56] = 1;
        copy_cfg(&cfg, offset, data);
    }

    fn reset(&mut self) {
        if !self.read_only {
            let _ = self.file.lock().sync_data();
        }
    }

    fn process_queue(
        &mut self,
        _queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        const BLK_LIMITS: QueueLimits = QueueLimits {
            max_descs: (SEG_MAX as usize) + 2,
            max_readable_bytes: 16 * 1024 * 1024,
            max_writable_bytes: 16 * 1024 * 1024,
        };
        let mut notified = false;
        while let Some(chain) = queue.pop_validated(mem, BLK_LIMITS)? {
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            let _guard = InFlightGuard(Arc::clone(&self.in_flight));
            let (status, written, status_desc) =
                match parse_request(&chain.readable, &chain.writable, mem, self.capacity_bytes) {
                    Ok((op, st_desc)) => {
                        let (st, n) = self.execute_op(op, mem);
                        (st, n, Some(st_desc))
                    }
                    Err(st_desc) => (VIRTIO_BLK_S_IOERR, 0, st_desc),
                };
            let used_len = status_desc.map_or(0, |d| {
                let _ = mem.write_slice(d.addr, &[status]);
                written.saturating_add(1)
            });
            notified |= queue.push_used(mem, chain.head, used_len)?;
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
        assert!(!validate_data_segments(
            &[ValidatedDesc {
                addr: 0x1000,
                len: SIZE_MAX_BYTES + 1
            }],
            0,
            16 * 1024 * 1024
        ));
        assert!(!validate_data_segments(
            &vec![
                ValidatedDesc {
                    addr: 0x1000,
                    len: 512
                };
                (SEG_MAX as usize) + 1
            ],
            0,
            16 * 1024 * 1024
        ));
    }

    #[test]
    fn snapshot_and_restore_round_trip_without_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let (disk, snap) = (dir.path().join("disk.img"), dir.path().join("snap.img"));
        std::fs::write(&disk, vec![0xAAu8; 4096]).unwrap();
        let blk = VirtioBlk::open(&disk, false, "test-blk").unwrap();
        let handle = blk.checkpoint_handle().unwrap();
        assert_eq!(handle.in_flight(), 0);
        handle.snapshot_to(&snap).unwrap();
        std::fs::write(&disk, vec![0x55u8; 4096]).unwrap();
        handle.restore_from(&snap).unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(), vec![0xAAu8; 4096]);
    }
}
