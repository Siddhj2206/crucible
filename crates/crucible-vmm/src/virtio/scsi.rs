//! Modern VirtIO 1.2 SCSI CD-ROM target (`virtio-scsi`, device ID 8).
//!
//! Exposes unmodified Linux/Windows installation ISOs as a 2048-byte-sector optical drive
//! (`/dev/sr0`, SCSI `TYPE_ROM = 0x05`) so OVMF `VirtioScsiDxe`, GRUB, `dracut` `dmsquash-live`,
//! and Fedora Anaconda boot and eject ISOs identically to physical optical media.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::error::Result;
use crate::memory::GuestMemory;
use crate::virtio::{
    VIRTIO_DEVICE_SCSI, VIRTIO_F_VERSION_1, VIRTQ_DESC_F_WRITE, VirtQueue, VirtioDevice,
};

const CDROM_SECTOR_SIZE: u32 = 2048;
const SCSI_SENSE_SIZE: usize = 96;
const SCSI_CDB_SIZE: usize = 32;
const SCSI_REQ_HDR_LEN: usize = 19 + SCSI_CDB_SIZE; // 51 bytes
const SCSI_RESP_HDR_LEN: usize = 12 + SCSI_SENSE_SIZE; // 108 bytes

const VIRTIO_SCSI_S_OK: u8 = 0;
const VIRTIO_SCSI_S_BAD_TARGET: u8 = 3;

const SAM_STAT_GOOD: u8 = 0x00;
const SAM_STAT_CHECK_CONDITION: u8 = 0x02;

/// Read-only VirtIO-SCSI optical drive backed by an ISO file.
pub struct VirtioScsiCdrom {
    file: File,
    sectors: u64,
    ejected: bool,
    serial: String,
}

impl VirtioScsiCdrom {
    /// Opens an ISO image as a 2048-byte-sector VirtIO-SCSI CD-ROM target.
    pub fn open(path: &Path, serial: impl Into<String>) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let sectors = len.div_ceil(u64::from(CDROM_SECTOR_SIZE));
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

    fn execute_cdb(&mut self, cdb: &[u8]) -> (u8, Vec<u8>, Option<[u8; 18]>) {
        let opcode = cdb[0];
        match opcode {
            // TEST UNIT READY
            0x00 => {
                if self.ejected {
                    (
                        SAM_STAT_CHECK_CONDITION,
                        Vec::new(),
                        Some(make_sense(0x02, 0x3a, 0x00)), // NOT READY / MEDIUM NOT PRESENT
                    )
                } else {
                    (SAM_STAT_GOOD, Vec::new(), None)
                }
            }
            // INQUIRY
            0x12 => {
                let evpd = (cdb[1] & 0x01) != 0;
                let page = cdb[2];
                let alloc = u16::from_be_bytes([cdb[3], cdb[4]]) as usize;
                let mut resp = if evpd {
                    match page {
                        0x00 => vec![0x05, 0x00, 0x00, 0x02, 0x00, 0x80], // Supported VPD: 0x00, 0x80
                        0x80 => {
                            let s = self.serial.as_bytes();
                            let mut v = vec![0x05, 0x80, 0x00, s.len().min(32) as u8];
                            v.extend_from_slice(&s[..s.len().min(32)]);
                            v
                        }
                        _ => {
                            return (
                                SAM_STAT_CHECK_CONDITION,
                                Vec::new(),
                                Some(make_sense(0x05, 0x24, 0x00)), // INVALID FIELD IN CDB
                            );
                        }
                    }
                } else {
                    let mut std_inq = vec![0u8; 36];
                    std_inq[0] = 0x05; // Peripheral Device Type = CD/DVD (TYPE_ROM)
                    std_inq[1] = 0x80; // RMB = Removable Media
                    std_inq[2] = 0x05; // SPC-3
                    std_inq[3] = 0x02; // Response Data Format = 2
                    std_inq[4] = 31; // Additional length
                    std_inq[8..16].copy_from_slice(b"CRUCIBLE");
                    std_inq[16..32].copy_from_slice(b"VirtIO CD-ROM   ");
                    std_inq[32..36].copy_from_slice(b"1.0 ");
                    std_inq
                };
                resp.truncate(alloc);
                (SAM_STAT_GOOD, resp, None)
            }
            // REPORT LUNS
            0xa0 => {
                let mut resp = vec![0u8; 16];
                resp[0..4].copy_from_slice(&8u32.to_be_bytes()); // 1 LUN = 8 bytes
                // LUN 0 = all zeros at bytes 8..16
                (SAM_STAT_GOOD, resp, None)
            }
            // READ CAPACITY (10)
            0x25 => {
                if self.ejected {
                    return (
                        SAM_STAT_CHECK_CONDITION,
                        Vec::new(),
                        Some(make_sense(0x02, 0x3a, 0x00)),
                    );
                }
                let last_lba = self.sectors.saturating_sub(1).min(u64::from(u32::MAX)) as u32;
                let mut resp = vec![0u8; 8];
                resp[0..4].copy_from_slice(&last_lba.to_be_bytes());
                resp[4..8].copy_from_slice(&CDROM_SECTOR_SIZE.to_be_bytes());
                (SAM_STAT_GOOD, resp, None)
            }
            // SERVICE ACTION IN (16) -> READ CAPACITY (16)
            0x9e if (cdb[1] & 0x1f) == 0x10 => {
                if self.ejected {
                    return (
                        SAM_STAT_CHECK_CONDITION,
                        Vec::new(),
                        Some(make_sense(0x02, 0x3a, 0x00)),
                    );
                }
                let last_lba = self.sectors.saturating_sub(1);
                let mut resp = vec![0u8; 32];
                resp[0..8].copy_from_slice(&last_lba.to_be_bytes());
                resp[8..12].copy_from_slice(&CDROM_SECTOR_SIZE.to_be_bytes());
                (SAM_STAT_GOOD, resp, None)
            }
            // READ (10)
            0x28 => {
                let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
                let blocks = u64::from(u16::from_be_bytes([cdb[7], cdb[8]]));
                self.read_blocks(lba, blocks)
            }
            // READ (12)
            0xa8 => {
                let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
                let blocks = u64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]));
                self.read_blocks(lba, blocks)
            }
            // READ (16)
            0x88 => {
                let lba = u64::from_be_bytes([
                    cdb[2], cdb[3], cdb[4], cdb[5], cdb[6], cdb[7], cdb[8], cdb[9],
                ]);
                let blocks = u64::from(u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]]));
                self.read_blocks(lba, blocks)
            }
            // MODE SENSE (6)
            0x1a => {
                let alloc = usize::from(cdb[4]);
                let mut resp = vec![0x03, 0x00, 0x80, 0x00]; // Write-protected CD-ROM header
                resp.truncate(alloc);
                (SAM_STAT_GOOD, resp, None)
            }
            // MODE SENSE (10)
            0x5a => {
                let alloc = u16::from_be_bytes([cdb[7], cdb[8]]) as usize;
                let mut resp = vec![0x00, 0x06, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00];
                resp.truncate(alloc);
                (SAM_STAT_GOOD, resp, None)
            }
            // READ TOC/PMA/ATIP
            0x43 => {
                let alloc = u16::from_be_bytes([cdb[7], cdb[8]]) as usize;
                let msf = (cdb[1] & 0x02) != 0;
                // Minimal single-data-track TOC + lead-out track (0xAA)
                let mut resp = vec![0u8; 20];
                resp[0..2].copy_from_slice(&18u16.to_be_bytes()); // Data length
                resp[2] = 1; // First track
                resp[3] = 1; // Last track
                // Track 1 descriptor
                resp[5] = 0x14; // ADR=1, Control=4 (data track)
                resp[6] = 1; // Track number 1
                if msf {
                    resp[9] = 0;
                    resp[10] = 2; // 00:02:00
                    resp[11] = 0;
                }
                // Lead-out track (0xAA)
                resp[13] = 0x14;
                resp[14] = 0xaa;
                let end = self.sectors.min(u64::from(u32::MAX)) as u32;
                resp[16..20].copy_from_slice(&end.to_be_bytes());
                resp.truncate(alloc);
                (SAM_STAT_GOOD, resp, None)
            }
            // GET CONFIGURATION
            0x46 => {
                let alloc = u16::from_be_bytes([cdb[7], cdb[8]]) as usize;
                let mut resp = vec![0u8; 8];
                resp[0..4].copy_from_slice(&4u32.to_be_bytes());
                resp[6..8].copy_from_slice(&0x0008u16.to_be_bytes()); // Current Profile: CD-ROM
                resp.truncate(alloc);
                (SAM_STAT_GOOD, resp, None)
            }
            // GET EVENT STATUS NOTIFICATION
            0x4a => {
                let alloc = u16::from_be_bytes([cdb[7], cdb[8]]) as usize;
                let mut resp = vec![
                    0x00,
                    0x06,
                    0x04,
                    0x10,
                    0x00,
                    if self.ejected { 0x00 } else { 0x02 },
                    0x00,
                    0x00,
                ];
                resp.truncate(alloc);
                (SAM_STAT_GOOD, resp, None)
            }
            // PREVENT ALLOW MEDIUM REMOVAL
            0x1e => (SAM_STAT_GOOD, Vec::new(), None),
            // START STOP UNIT (supports guest CD eject)
            0x1b => {
                let loej = (cdb[4] & 0x02) != 0;
                let start = (cdb[4] & 0x01) != 0;
                if loej && !start {
                    self.ejected = true;
                }
                (SAM_STAT_GOOD, Vec::new(), None)
            }
            _ => (
                SAM_STAT_CHECK_CONDITION,
                Vec::new(),
                Some(make_sense(0x05, 0x20, 0x00)), // ILLEGAL REQUEST / INVALID OPCODE
            ),
        }
    }

    fn read_blocks(&self, lba: u64, blocks: u64) -> (u8, Vec<u8>, Option<[u8; 18]>) {
        const MAX_SCSI_READ_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB bounded host transfer cap
        if self.ejected {
            return (
                SAM_STAT_CHECK_CONDITION,
                Vec::new(),
                Some(make_sense(0x02, 0x3a, 0x00)),
            );
        }
        let Some(end_lba) = lba.checked_add(blocks) else {
            return (
                SAM_STAT_CHECK_CONDITION,
                Vec::new(),
                Some(make_sense(0x05, 0x21, 0x00)), // ILLEGAL REQUEST / LBA OUT OF RANGE
            );
        };
        if end_lba > self.sectors {
            return (
                SAM_STAT_CHECK_CONDITION,
                Vec::new(),
                Some(make_sense(0x05, 0x21, 0x00)), // ILLEGAL REQUEST / LBA OUT OF RANGE
            );
        }
        let Some(byte_len_u64) = blocks.checked_mul(u64::from(CDROM_SECTOR_SIZE)) else {
            return (
                SAM_STAT_CHECK_CONDITION,
                Vec::new(),
                Some(make_sense(0x05, 0x24, 0x00)), // ILLEGAL REQUEST / INVALID FIELD IN CDB
            );
        };
        if byte_len_u64 > MAX_SCSI_READ_BYTES {
            return (
                SAM_STAT_CHECK_CONDITION,
                Vec::new(),
                Some(make_sense(0x05, 0x24, 0x00)),
            );
        }
        let byte_len = byte_len_u64 as usize;
        let offset = lba.saturating_mul(u64::from(CDROM_SECTOR_SIZE));
        let mut buf = vec![0u8; byte_len];
        if byte_len > 0 && self.file.read_exact_at(&mut buf, offset).is_err() {
            match self.file.read_at(&mut buf, offset) {
                Ok(n) => buf[n..].fill(0),
                Err(_) => {
                    return (
                        SAM_STAT_CHECK_CONDITION,
                        Vec::new(),
                        Some(make_sense(0x03, 0x11, 0x00)), // MEDIUM ERROR / UNRECOVERED READ
                    );
                }
            }
        }
        (SAM_STAT_GOOD, buf, None)
    }
}

fn make_sense(sense_key: u8, asc: u8, ascq: u8) -> [u8; 18] {
    let mut sense = [0u8; 18];
    sense[0] = 0x70; // Current error, fixed format
    sense[2] = sense_key & 0x0f;
    sense[7] = 10; // Additional sense length
    sense[12] = asc;
    sense[13] = ascq;
    sense
}

impl VirtioDevice for VirtioScsiCdrom {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_SCSI
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // Queue 0: controlq, Queue 1: eventq, Queue 2: requestq
        &[64, 64, 256]
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 36];
        cfg[0..4].copy_from_slice(&1u32.to_le_bytes()); // num_queues = 1
        cfg[4..8].copy_from_slice(&126u32.to_le_bytes()); // seg_max = 126 (< requestq 256 - 2 headers)
        cfg[8..12].copy_from_slice(&1024u32.to_le_bytes()); // max_sectors = 1024
        cfg[12..16].copy_from_slice(&128u32.to_le_bytes()); // cmd_per_lun = 128
        cfg[16..20].copy_from_slice(&16u32.to_le_bytes()); // event_info_size
        cfg[20..24].copy_from_slice(&(SCSI_SENSE_SIZE as u32).to_le_bytes());
        cfg[24..28].copy_from_slice(&(SCSI_CDB_SIZE as u32).to_le_bytes());
        cfg[28..30].copy_from_slice(&0u16.to_le_bytes()); // max_channel = 0
        cfg[30..32].copy_from_slice(&0u16.to_le_bytes()); // max_target = 0
        cfg[32..36].copy_from_slice(&1u32.to_le_bytes()); // max_lun = 1

        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &GuestMemory,
    ) -> Result<bool> {
        // Queue 1 (`eventq`): per VirtIO-SCSI spec, the guest pre-posts empty event
        // buffers for asynchronous hotplug/media-change notifications. Completing them
        // immediately causes Linux's `virtio_scsi` driver to re-post and kick in a
        // tight 100% CPU loop! Leave `eventq` buffers parked until a real event occurs.
        if queue_idx == 1 {
            return Ok(false);
        }

        let mut notified = false;
        while let Some((head, chain)) = queue.pop_avail(mem)? {
            // Queue 0 (`controlq`): TMF / AN commands complete cleanly without blocking.
            if queue_idx == 0 {
                queue.push_used(mem, head, 0)?;
                notified = true;
                continue;
            }

            // Collect device-readable (out) header bytes and device-writable (in) descriptors.
            let mut req_bytes = Vec::with_capacity(SCSI_REQ_HDR_LEN);
            let mut in_descs = Vec::new();
            for desc in chain {
                if (desc.flags & VIRTQ_DESC_F_WRITE) != 0 {
                    in_descs.push(desc);
                } else if req_bytes.len() < SCSI_REQ_HDR_LEN {
                    let take = (desc.len as usize).min(SCSI_REQ_HDR_LEN - req_bytes.len());
                    let mut tmp = vec![0u8; take];
                    if mem.read_slice(desc.addr, &mut tmp).is_ok() {
                        req_bytes.extend_from_slice(&tmp);
                    }
                }
            }

            if req_bytes.len() < SCSI_REQ_HDR_LEN || in_descs.is_empty() {
                queue.push_used(mem, head, 0)?;
                notified = true;
                continue;
            }

            let target = req_bytes[1];
            let lun = (u16::from(req_bytes[2] & 0x3f) << 8) | u16::from(req_bytes[3]);
            let valid_target = req_bytes[0] == 1 && target == 0 && lun == 0;

            let mut resp_hdr = [0u8; SCSI_RESP_HDR_LEN];
            let mut payload = Vec::new();

            if !valid_target {
                resp_hdr[11] = VIRTIO_SCSI_S_BAD_TARGET;
            } else {
                let cdb = &req_bytes[19..19 + SCSI_CDB_SIZE];
                let (status, data, sense) = self.execute_cdb(cdb);
                resp_hdr[10] = status;
                resp_hdr[11] = VIRTIO_SCSI_S_OK;
                if let Some(s) = sense {
                    resp_hdr[0..4].copy_from_slice(&(s.len() as u32).to_le_bytes());
                    resp_hdr[12..12 + s.len()].copy_from_slice(&s);
                }
                payload = data;
            }

            // Write `resp_hdr` followed by `payload` across the device-writable descriptors.
            let mut total_written = 0u32;
            let mut hdr_off = 0usize;
            let mut data_off = 0usize;
            for desc in in_descs {
                let mut dst_addr = desc.addr;
                let mut rem = desc.len as usize;

                if hdr_off < resp_hdr.len() && rem > 0 {
                    let n = rem.min(resp_hdr.len() - hdr_off);
                    let _ = mem.write_slice(dst_addr, &resp_hdr[hdr_off..hdr_off + n]);
                    hdr_off += n;
                    dst_addr += n as u64;
                    rem -= n;
                    total_written = total_written.saturating_add(n as u32);
                }
                if hdr_off == resp_hdr.len() && data_off < payload.len() && rem > 0 {
                    let n = rem.min(payload.len() - data_off);
                    let _ = mem.write_slice(dst_addr, &payload[data_off..data_off + n]);
                    data_off += n;
                    total_written = total_written.saturating_add(n as u32);
                }
            }

            queue.push_used(mem, head, total_written)?;
            notified = true;
        }
        Ok(notified)
    }
}
