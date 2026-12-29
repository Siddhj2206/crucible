//! Intel/QEMU CFI `pflash01` emulation for persistent UEFI NVRAM (`OVMF_VARS.fd`).
//!
//! OVMF's `QemuFlashFvbServicesRuntimeDxe` probes `OVMF_VARS` using Intel CFI commands
//! (`0x50` Clear Status, `0x70` Read Status, `0x90` Read ID, `0x98` CFI Query,
//! `0x20`/`0xD0` Block Erase, `0x10`/`0x40` Program, `0xE8`/`0xD0` Buffered Program,
//! `0xFF` Read Array). Implementing this state machine over MMIO enables true persistent
//! UEFI NVRAM (`BootOrder`, `BootNext`, and Secure Boot variable store) and is 100% SMP-safe.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::error::{Result, VmmError};

const SECTOR_SIZE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlashMode {
    ReadArray,
    ReadStatus,
    ReadId,
    CfiQuery,
    BlockEraseSetup,
    SingleWrite,
    BufferWriteCount,
    BufferWriteData { remaining: usize },
    BufferWriteConfirm,
}

#[derive(Debug, Clone)]
pub struct PflashSnapshot {
    data: Vec<u8>,
    mode: FlashMode,
    status: u8,
}

/// CFI `pflash01` MMIO flash device backing `OVMF_VARS.fd`.
pub struct CfiPflash01 {
    gpa_base: u64,
    data: Vec<u8>,
    backing_file: Option<File>,
    smm_only_writes: bool,
    mode: FlashMode,
    status: u8,
    cfi_table: [u8; 0x40],
}

impl CfiPflash01 {
    /// Creates a `CfiPflash01` mapped at `gpa_base` initialized from `initial_bytes`.
    /// If `backing_path` is `Some`, writes and sector erases are persisted directly to that file.
    pub fn new(gpa_base: u64, initial_bytes: Vec<u8>, backing_path: Option<&Path>) -> Result<Self> {
        if initial_bytes.is_empty() || !initial_bytes.len().is_multiple_of(SECTOR_SIZE) {
            return Err(VmmError::Config(format!(
                "pflash size ({}) must be a non-empty multiple of {SECTOR_SIZE}",
                initial_bytes.len()
            )));
        }

        let backing_file = if let Some(path) = backing_path {
            Some(OpenOptions::new().read(true).write(true).open(path)?)
        } else {
            None
        };

        let cfi_table = build_cfi_table(initial_bytes.len());
        Ok(Self {
            gpa_base,
            data: initial_bytes,
            backing_file,
            smm_only_writes: false,
            mode: FlashMode::ReadArray,
            status: 0x80, // Ready
            cfi_table,
        })
    }

    /// Gates CFI flash writes/commands so only vCPUs executing in SMM can modify NVRAM
    /// (required for UEFI Secure Boot flash protection).
    pub fn with_smm_only_writes(mut self, enabled: bool) -> Self {
        self.smm_only_writes = enabled;
        self
    }

    pub fn smm_only_writes(&self) -> bool {
        self.smm_only_writes
    }

    pub fn snapshot(&self) -> PflashSnapshot {
        PflashSnapshot {
            data: self.data.clone(),
            mode: self.mode,
            status: self.status,
        }
    }

    pub fn restore(&mut self, snap: &PflashSnapshot) -> Result<()> {
        if snap.data.len() != self.data.len() {
            return Err(VmmError::Config("pflash snapshot size mismatch".into()));
        }
        self.data.copy_from_slice(&snap.data);
        self.mode = snap.mode;
        self.status = snap.status;
        if let Some(file) = &self.backing_file {
            file.write_all_at(&self.data, 0)?;
            file.sync_data()?;
        }
        Ok(())
    }

    /// Handles an MMIO write with SMM privilege enforcement.
    /// When `smm_only_writes` is enabled and `in_smm` is `false`, writes are ignored
    /// (matching QEMU `pflash_cfi01,secure=on`).
    pub fn mmio_write_with_smm(&mut self, addr: u64, input: &[u8], in_smm: bool) -> bool {
        if !self.contains(addr) {
            return false;
        }
        if self.smm_only_writes && !in_smm {
            return true;
        }
        self.mmio_write(addr, input)
    }

    pub fn gpa_base(&self) -> u64 {
        self.gpa_base
    }

    pub fn size(&self) -> u64 {
        self.data.len() as u64
    }

    pub fn contains(&self, addr: u64) -> bool {
        addr >= self.gpa_base && addr < self.gpa_base + (self.data.len() as u64)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// Handles an MMIO read inside `[gpa_base, gpa_base + size)`. Returns `true` if handled.
    pub fn mmio_read(&self, addr: u64, out: &mut [u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let offset = (addr - self.gpa_base) as usize;
        match self.mode {
            FlashMode::ReadArray => {
                for (i, dst) in out.iter_mut().enumerate() {
                    *dst = self.data.get(offset + i).copied().unwrap_or(0xff);
                }
            }
            FlashMode::ReadStatus
            | FlashMode::BlockEraseSetup
            | FlashMode::SingleWrite
            | FlashMode::BufferWriteCount
            | FlashMode::BufferWriteData { .. }
            | FlashMode::BufferWriteConfirm => {
                out.fill(0);
                if let Some(first) = out.first_mut() {
                    *first = self.status;
                }
            }
            FlashMode::ReadId => {
                let val = match offset & 0xff {
                    0x00 => 0x89, // Intel manufacturer ID
                    0x01 => 0x18, // Device ID
                    _ => 0x00,
                };
                out.fill(0);
                if let Some(first) = out.first_mut() {
                    *first = val;
                }
            }
            FlashMode::CfiQuery => {
                let idx = offset & 0xff;
                let val = self.cfi_table.get(idx).copied().unwrap_or(0x00);
                out.fill(0);
                if let Some(first) = out.first_mut() {
                    *first = val;
                }
            }
        }
        true
    }

    /// Handles an MMIO write inside `[gpa_base, gpa_base + size)`. Returns `true` if handled.
    pub fn mmio_write(&mut self, addr: u64, input: &[u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let offset = (addr - self.gpa_base) as usize;
        let cmd = input.first().copied().unwrap_or(0);

        match self.mode {
            FlashMode::SingleWrite => {
                self.status = 0x80;
                self.write_bytes(offset, input);
                self.mode = FlashMode::ReadStatus;
            }
            FlashMode::BlockEraseSetup => {
                if cmd == 0xd0 {
                    let sector_start = offset & !(SECTOR_SIZE - 1);
                    let sector_end = (sector_start + SECTOR_SIZE).min(self.data.len());
                    self.data[sector_start..sector_end].fill(0xff);
                    self.status = if self.persist_range(sector_start, sector_end) {
                        0x80
                    } else {
                        // CFI Erase Error (bit 5) + Ready (bit 7).
                        0x80 | 0x20
                    };
                } else {
                    self.status = 0x80 | 0x30; // Command sequence error
                }
                self.mode = FlashMode::ReadStatus;
            }
            FlashMode::BufferWriteCount => {
                // `cmd` is (word_count - 1).
                self.mode = FlashMode::BufferWriteData {
                    remaining: usize::from(cmd) + 1,
                };
            }
            FlashMode::BufferWriteData { remaining } => {
                self.write_bytes(offset, input);
                if remaining <= 1 {
                    self.mode = FlashMode::BufferWriteConfirm;
                } else {
                    self.mode = FlashMode::BufferWriteData {
                        remaining: remaining - 1,
                    };
                }
            }
            FlashMode::BufferWriteConfirm => {
                self.status = if cmd == 0xd0 { 0x80 } else { 0x80 | 0x30 };
                self.mode = FlashMode::ReadStatus;
            }
            FlashMode::ReadArray
            | FlashMode::ReadStatus
            | FlashMode::ReadId
            | FlashMode::CfiQuery => match cmd {
                0xff => {
                    self.mode = FlashMode::ReadArray;
                }
                0x50 => {
                    // Match QEMU pflash_cfi01 / OVMF QemuFlashDetected(): 0x50 clears status to 0x00.
                    self.status = 0x00;
                    self.mode = FlashMode::ReadArray;
                }
                0x70 => {
                    self.mode = FlashMode::ReadStatus;
                }
                0x90 => {
                    self.mode = FlashMode::ReadId;
                }
                0x98 => {
                    self.mode = FlashMode::CfiQuery;
                }
                0x10 | 0x40 => {
                    self.mode = FlashMode::SingleWrite;
                }
                0x20 => {
                    self.mode = FlashMode::BlockEraseSetup;
                }
                0xe8 => {
                    self.status = 0x80;
                    self.mode = FlashMode::BufferWriteCount;
                }
                _ => {
                    self.mode = FlashMode::ReadArray;
                }
            },
        }
        true
    }

    fn write_bytes(&mut self, offset: usize, input: &[u8]) {
        let end = (offset + input.len()).min(self.data.len());
        let len = end.saturating_sub(offset);
        if len == 0 {
            return;
        }
        // NOR flash programming clears bits (AND with existing data).
        for i in 0..len {
            self.data[offset + i] &= input[i];
        }
        if !self.persist_range(offset, offset + len) {
            // CFI Program Error (bit 4) + Ready (bit 7).
            self.status |= 0x80 | 0x10;
        }
    }

    fn persist_range(&self, start: usize, end: usize) -> bool {
        if let Some(file) = &self.backing_file {
            return file
                .write_all_at(&self.data[start..end], start as u64)
                .is_ok();
        }
        true
    }
}

fn build_cfi_table(size_bytes: usize) -> [u8; 0x40] {
    let mut cfi = [0u8; 0x40];
    // Standard Intel/QEMU CFI Query Identification String ("QRY")
    cfi[0x10] = b'Q';
    cfi[0x11] = b'R';
    cfi[0x12] = b'Y';
    // Primary Vendor Command Set: Intel/Sharp Extended (0x0001)
    cfi[0x13] = 0x01;
    cfi[0x14] = 0x00;
    // Address for Primary Algorithm extended query table
    cfi[0x15] = 0x31;
    cfi[0x16] = 0x00;

    // Device geometry: size = 2^n bytes
    let size_log2 = size_bytes.next_power_of_two().trailing_zeros() as u8;
    cfi[0x27] = size_log2;
    // Flash device interface: x8/x16 (0x0002)
    cfi[0x28] = 0x02;
    cfi[0x29] = 0x00;
    // Max bytes in multi-byte write = 2^n (2^10 = 1024 bytes)
    cfi[0x2a] = 0x0a;
    cfi[0x2b] = 0x00;
    // Number of erase block regions = 1
    cfi[0x2c] = 0x01;
    // Region 1: (num_sectors - 1) and (sector_size / 256)
    let num_sectors = (size_bytes / SECTOR_SIZE).saturating_sub(1) as u16;
    let sector_units = (SECTOR_SIZE / 256) as u16;
    cfi[0x2d] = (num_sectors & 0xff) as u8;
    cfi[0x2e] = (num_sectors >> 8) as u8;
    cfi[0x2f] = (sector_units & 0xff) as u8;
    cfi[0x30] = (sector_units >> 8) as u8;
    cfi
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfi_query_erase_and_program_persist_to_backing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vars_path = dir.path().join("vars.fd");
        let initial = vec![0xaa; 8192];
        std::fs::write(&vars_path, &initial).expect("write initial vars");

        let base = 0xffc0_0000u64;
        let mut flash =
            CfiPflash01::new(base, initial, Some(&vars_path)).expect("create CfiPflash01");

        // 1. Probe CFI query ("QRY")
        assert!(flash.mmio_write(base, &[0x98]));
        let mut q = [0u8; 1];
        let mut r = [0u8; 1];
        let mut y = [0u8; 1];
        assert!(flash.mmio_read(base + 0x10, &mut q));
        assert!(flash.mmio_read(base + 0x11, &mut r));
        assert!(flash.mmio_read(base + 0x12, &mut y));
        assert_eq!([q[0], r[0], y[0]], *b"QRY");

        // 2. Erase first 4 KiB sector -> all 0xFF
        assert!(flash.mmio_write(base, &[0xff])); // ReadArray
        assert!(flash.mmio_write(base, &[0x20])); // Erase setup
        assert!(flash.mmio_write(base, &[0xd0])); // Confirm
        let mut status = [0u8; 1];
        assert!(flash.mmio_read(base, &mut status));
        assert_eq!(status[0], 0x80);

        // 3. Program 4 bytes at offset 0x10
        assert!(flash.mmio_write(base, &[0x40]));
        assert!(flash.mmio_write(base + 0x10, &[0xde, 0xad, 0xbe, 0xef]));
        assert!(flash.mmio_write(base, &[0xff])); // ReadArray

        let mut readback = [0u8; 4];
        assert!(flash.mmio_read(base + 0x10, &mut readback));
        assert_eq!(readback, [0xde, 0xad, 0xbe, 0xef]);

        // 4. Confirm persisted to host file
        let disk_bytes = std::fs::read(&vars_path).expect("read persisted vars");
        assert_eq!(&disk_bytes[0..4], &[0xff, 0xff, 0xff, 0xff]);
        assert_eq!(&disk_bytes[0x10..0x14], &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(disk_bytes[4096], 0xaa); // Second sector untouched
    }
}
