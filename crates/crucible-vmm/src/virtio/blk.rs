//! Modern VirtIO 1.1+ Block device (`virtio-blk`, device ID 2).
//!
//! Supports both read-only bootable ISOs (`VIRTIO_BLK_F_RO`) and read-write raw disks
//! using stateless positional I/O (`pread`/`pwrite` via `FileExt`).

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::error::Result;
use crate::memory::GuestMemory;
use crate::virtio::{
    VIRTIO_DEVICE_BLK, VIRTIO_F_VERSION_1, VIRTQ_DESC_F_WRITE, VirtQueue, VirtioDevice,
};

const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const SECTOR_SIZE: u64 = 512;

/// VirtIO Block device backed by a host file (raw disk image or ISO).
pub struct VirtioBlk {
    file: File,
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
            file,
            capacity_sectors,
            read_only,
            serial_id: serial_id.into(),
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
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

        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(
        &mut self,
        _queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &GuestMemory,
    ) -> Result<bool> {
        let mut notified = false;

        while let Some((head, chain)) = queue.pop_avail(mem)? {
            if chain.len() < 2 {
                queue.push_used(mem, head, 0)?;
                notified = true;
                continue;
            }

            let hdr_desc = chain[0];
            let status_desc = chain[chain.len() - 1];
            let data_descs = &chain[1..chain.len() - 1];

            let mut hdr = [0u8; 16];
            if hdr_desc.len < 16 || mem.read_slice(hdr_desc.addr, &mut hdr).is_err() {
                let _ = mem.write_slice(status_desc.addr, &[VIRTIO_BLK_S_IOERR]);
                queue.push_used(mem, head, 1)?;
                notified = true;
                continue;
            }

            let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let sector = u64::from_le_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);

            let mut status = VIRTIO_BLK_S_OK;
            let mut total_written = 0u32;

            match req_type {
                VIRTIO_BLK_T_IN => {
                    let mut file_offset = sector.saturating_mul(SECTOR_SIZE);
                    for desc in data_descs {
                        if (desc.flags & VIRTQ_DESC_F_WRITE) == 0 || desc.len == 0 {
                            continue;
                        }
                        let mut buf = vec![0u8; desc.len as usize];
                        if self.file.read_exact_at(&mut buf, file_offset).is_err() {
                            // Partial read at EOF is zero-padded; real I/O error fails.
                            match self.file.read_at(&mut buf, file_offset) {
                                Ok(n) => buf[n..].fill(0),
                                Err(_) => {
                                    status = VIRTIO_BLK_S_IOERR;
                                    break;
                                }
                            }
                        }
                        if mem.write_slice(desc.addr, &buf).is_err() {
                            status = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        file_offset = file_offset.saturating_add(u64::from(desc.len));
                        total_written = total_written.saturating_add(desc.len);
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    if self.read_only {
                        status = VIRTIO_BLK_S_IOERR;
                    } else {
                        let mut file_offset = sector.saturating_mul(SECTOR_SIZE);
                        for desc in data_descs {
                            if desc.len == 0 {
                                continue;
                            }
                            let mut buf = vec![0u8; desc.len as usize];
                            if mem.read_slice(desc.addr, &mut buf).is_err()
                                || self.file.write_all_at(&buf, file_offset).is_err()
                            {
                                status = VIRTIO_BLK_S_IOERR;
                                break;
                            }
                            file_offset = file_offset.saturating_add(u64::from(desc.len));
                        }
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if !self.read_only && self.file.sync_data().is_err() {
                        status = VIRTIO_BLK_S_IOERR;
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    let mut id_bytes = [0u8; 20];
                    let raw = self.serial_id.as_bytes();
                    let n = raw.len().min(20);
                    id_bytes[..n].copy_from_slice(&raw[..n]);
                    if let Some(desc) = data_descs.first() {
                        let write_len = (desc.len as usize).min(20);
                        if mem.write_slice(desc.addr, &id_bytes[..write_len]).is_ok() {
                            total_written = total_written.saturating_add(write_len as u32);
                        } else {
                            status = VIRTIO_BLK_S_IOERR;
                        }
                    }
                }
                _ => {
                    status = VIRTIO_BLK_S_UNSUPP;
                }
            }

            let _ = mem.write_slice(status_desc.addr, &[status]);
            queue.push_used(mem, head, total_written.saturating_add(1))?;
            notified = true;
        }

        Ok(notified)
    }
}
