//! Modern VirtIO 1.2 SCSI CD-ROM target (`virtio-scsi`, device ID 8).

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use zerocopy::IntoBytes;

use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{
    QueueLimits, VIRTIO_DEVICE_SCSI, VIRTIO_F_VERSION_1, VirtQueue, VirtioDevice, copy_cfg,
    write_slices_to_descs,
};

const CDROM_SECTOR_SIZE: u32 = 2048;
const SCSI_SENSE_SIZE: usize = 96;
const SCSI_CDB_SIZE: usize = 32;
const SCSI_REQ_HDR_LEN: usize = 19 + SCSI_CDB_SIZE;
const SCSI_RESP_HDR_LEN: usize = 12 + SCSI_SENSE_SIZE;

const VIRTIO_SCSI_S_OK: u8 = 0;
const VIRTIO_SCSI_S_BAD_TARGET: u8 = 3;
const SAM_STAT_GOOD: u8 = 0x00;
const SAM_STAT_CHECK_CONDITION: u8 = 0x02;

pub struct VirtioScsiCdrom {
    file: File,
    sectors: u64,
    ejected: bool,
    serial: String,
}

impl VirtioScsiCdrom {
    pub fn open(path: &Path, serial: impl Into<String>) -> Result<Self> {
        let file = File::open(path)?;
        let sectors = file
            .metadata()?
            .len()
            .div_ceil(u64::from(CDROM_SECTOR_SIZE));
        Ok(Self {
            file,
            sectors,
            ejected: false,
            serial: serial.into(),
        })
    }

    pub fn is_ejected(&self) -> bool {
        self.ejected
    }

    fn execute_cdb(&mut self, cdb: &[u8]) -> std::result::Result<Vec<u8>, [u8; 18]> {
        let not_ready = || make_sense(0x02, 0x3a, 0x00);
        let alloc16 = |o: usize| u16::from_be_bytes([cdb[o], cdb[o + 1]]) as usize;
        match cdb[0] {
            0x00 => {
                if self.ejected {
                    Err(not_ready())
                } else {
                    Ok(Vec::new())
                }
            }
            0x12 => {
                let mut resp = if (cdb[1] & 0x01) != 0 {
                    match cdb[2] {
                        0x00 => vec![0x05, 0x00, 0x00, 0x02, 0x00, 0x80],
                        0x80 => {
                            let s = &self.serial.as_bytes()[..self.serial.len().min(32)];
                            let mut v = vec![0x05, 0x80, 0x00, s.len() as u8];
                            v.extend_from_slice(s);
                            v
                        }
                        _ => return Err(make_sense(0x05, 0x24, 0x00)),
                    }
                } else {
                    let mut v = vec![0u8; 36];
                    v[0..5].copy_from_slice(&[0x05, 0x80, 0x05, 0x02, 31]);
                    v[8..36].copy_from_slice(b"CRUCIBLEVirtIO CD-ROM   1.0 ");
                    v
                };
                resp.truncate(alloc16(3));
                Ok(resp)
            }
            0xa0 => {
                let mut resp = vec![0u8; 16];
                resp[0..4].copy_from_slice(&8u32.to_be_bytes());
                Ok(resp)
            }
            0x25 => {
                if self.ejected {
                    return Err(not_ready());
                }
                let last = self.sectors.saturating_sub(1).min(u64::from(u32::MAX)) as u32;
                let mut resp = vec![0u8; 8];
                resp[0..4].copy_from_slice(&last.to_be_bytes());
                resp[4..8].copy_from_slice(&CDROM_SECTOR_SIZE.to_be_bytes());
                Ok(resp)
            }
            0x9e if (cdb[1] & 0x1f) == 0x10 => {
                if self.ejected {
                    return Err(not_ready());
                }
                let mut resp = vec![0u8; 32];
                resp[0..8].copy_from_slice(&self.sectors.saturating_sub(1).to_be_bytes());
                resp[8..12].copy_from_slice(&CDROM_SECTOR_SIZE.to_be_bytes());
                Ok(resp)
            }
            0x28 => self.read_blocks(
                u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
                u64::from(u16::from_be_bytes([cdb[7], cdb[8]])),
            ),
            0xa8 => self.read_blocks(
                u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
                u64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]])),
            ),
            0x88 => self.read_blocks(
                u64::from_be_bytes([
                    cdb[2], cdb[3], cdb[4], cdb[5], cdb[6], cdb[7], cdb[8], cdb[9],
                ]),
                u64::from(u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]])),
            ),
            0x1a => {
                let mut r = vec![0x03, 0x00, 0x80, 0x00];
                r.truncate(usize::from(cdb[4]));
                Ok(r)
            }
            0x5a => {
                let mut r = vec![0x00, 0x06, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00];
                r.truncate(alloc16(7));
                Ok(r)
            }
            0x43 => {
                let mut r = vec![0u8; 20];
                r[0..4].copy_from_slice(&[0, 18, 1, 1]);
                r[5..7].copy_from_slice(&[0x14, 1]);
                if (cdb[1] & 0x02) != 0 {
                    r[10] = 2;
                }
                r[13..15].copy_from_slice(&[0x14, 0xaa]);
                let end = self.sectors.min(u64::from(u32::MAX)) as u32;
                r[16..20].copy_from_slice(&end.to_be_bytes());
                r.truncate(alloc16(7));
                Ok(r)
            }
            0x46 => {
                let mut r = vec![0u8; 8];
                r[0..4].copy_from_slice(&4u32.to_be_bytes());
                r[6..8].copy_from_slice(&0x0008u16.to_be_bytes());
                r.truncate(alloc16(7));
                Ok(r)
            }
            0x4a => {
                let mut r = vec![
                    0x00,
                    0x06,
                    0x04,
                    0x10,
                    0x00,
                    u8::from(!self.ejected) * 2,
                    0,
                    0,
                ];
                r.truncate(alloc16(7));
                Ok(r)
            }
            0x1e => Ok(Vec::new()),
            0x1b => {
                if (cdb[4] & 0x02) != 0 && (cdb[4] & 0x01) == 0 {
                    self.ejected = true;
                }
                Ok(Vec::new())
            }
            _ => Err(make_sense(0x05, 0x20, 0x00)),
        }
    }

    fn read_blocks(&self, lba: u64, blocks: u64) -> std::result::Result<Vec<u8>, [u8; 18]> {
        const MAX_SCSI_READ_BYTES: u64 = 16 * 1024 * 1024;
        if self.ejected {
            return Err(make_sense(0x02, 0x3a, 0x00));
        }
        if lba.checked_add(blocks).is_none_or(|end| end > self.sectors) {
            return Err(make_sense(0x05, 0x21, 0x00));
        }
        let byte_len = blocks
            .checked_mul(u64::from(CDROM_SECTOR_SIZE))
            .filter(|&n| n <= MAX_SCSI_READ_BYTES)
            .ok_or_else(|| make_sense(0x05, 0x24, 0x00))? as usize;
        let offset = lba.saturating_mul(u64::from(CDROM_SECTOR_SIZE));
        let mut buf = vec![0u8; byte_len];
        if byte_len > 0 && self.file.read_exact_at(&mut buf, offset).is_err() {
            let n = self
                .file
                .read_at(&mut buf, offset)
                .map_err(|_| make_sense(0x03, 0x11, 0x00))?;
            buf[n..].fill(0);
        }
        Ok(buf)
    }
}

fn make_sense(sense_key: u8, asc: u8, ascq: u8) -> [u8; 18] {
    let mut s = [0u8; 18];
    (s[0], s[2], s[7], s[12], s[13]) = (0x70, sense_key & 0x0f, 10, asc, ascq);
    s
}

impl VirtioDevice for VirtioScsiCdrom {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_SCSI
    }
    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }
    fn queue_max_sizes(&self) -> &[u16] {
        &[64, 64, 256]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let cfg: [u32; 9] = [
            1,
            126,
            1024,
            128,
            16,
            SCSI_SENSE_SIZE as u32,
            SCSI_CDB_SIZE as u32,
            0,
            1,
        ];
        copy_cfg(cfg.as_bytes(), offset, data);
    }

    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        // Leave `eventq` (queue 1) buffers parked until a real hotplug/media event occurs.
        if queue_idx == 1 {
            return Ok(false);
        }
        let mut notified = false;
        while let Some(chain) = queue.pop_validated(mem, QueueLimits::DATA_16M)? {
            if queue_idx == 0 {
                notified |= queue.push_used(mem, chain.head, 0)?;
                continue;
            }
            let req = chain.read_prefix(mem, SCSI_REQ_HDR_LEN)?;
            if req.len() < SCSI_REQ_HDR_LEN || chain.writable.is_empty() {
                notified |= queue.push_used(mem, chain.head, 0)?;
                continue;
            }
            let lun = (u16::from(req[2] & 0x3f) << 8) | u16::from(req[3]);
            let mut resp_hdr = [0u8; SCSI_RESP_HDR_LEN];
            let mut payload = Vec::new();
            if req[0] != 1 || req[1] != 0 || lun != 0 {
                resp_hdr[11] = VIRTIO_SCSI_S_BAD_TARGET;
            } else {
                resp_hdr[11] = VIRTIO_SCSI_S_OK;
                match self.execute_cdb(&req[19..19 + SCSI_CDB_SIZE]) {
                    Ok(data) => {
                        resp_hdr[10] = SAM_STAT_GOOD;
                        payload = data;
                    }
                    Err(sense) => {
                        resp_hdr[10] = SAM_STAT_CHECK_CONDITION;
                        resp_hdr[0..4].copy_from_slice(&(sense.len() as u32).to_le_bytes());
                        resp_hdr[12..12 + sense.len()].copy_from_slice(&sense);
                    }
                }
            }
            let written = write_slices_to_descs(&chain.writable, &[&resp_hdr, &payload], mem)?;
            notified |= queue.push_used(mem, chain.head, written)?;
        }
        Ok(notified)
    }
}
