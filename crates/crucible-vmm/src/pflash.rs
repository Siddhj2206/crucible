//! Intel/QEMU CFI `pflash01` emulation for persistent UEFI NVRAM (`OVMF_VARS.fd`).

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
    pub fn new(gpa_base: u64, initial_bytes: Vec<u8>, backing_path: Option<&Path>) -> Result<Self> {
        if initial_bytes.is_empty() || !initial_bytes.len().is_multiple_of(SECTOR_SIZE) {
            return Err(VmmError::Config(format!(
                "pflash size ({}) must be a non-empty multiple of {SECTOR_SIZE}",
                initial_bytes.len()
            )));
        }
        let backing_file = backing_path
            .map(|p| OpenOptions::new().read(true).write(true).open(p))
            .transpose()?;
        let cfi_table = build_cfi_table(initial_bytes.len());
        Ok(Self {
            gpa_base,
            data: initial_bytes,
            backing_file,
            smm_only_writes: false,
            mode: FlashMode::ReadArray,
            status: 0x80,
            cfi_table,
        })
    }

    pub fn with_smm_only_writes(mut self, enabled: bool) -> Self {
        self.smm_only_writes = enabled;
        self
    }
    pub fn smm_only_writes(&self) -> bool {
        self.smm_only_writes
    }
    pub fn gpa_base(&self) -> u64 {
        self.gpa_base
    }
    pub fn size(&self) -> u64 {
        self.data.len() as u64
    }
    pub fn contains(&self, addr: u64) -> bool {
        addr >= self.gpa_base && addr < self.gpa_base + self.size()
    }
    pub fn bytes(&self) -> &[u8] {
        &self.data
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
        (self.mode, self.status) = (snap.mode, snap.status);
        if let Some(file) = &self.backing_file {
            file.write_all_at(&self.data, 0)?;
            file.sync_data()?;
        }
        Ok(())
    }

    pub fn mmio_write_with_smm(&mut self, addr: u64, input: &[u8], in_smm: bool) -> bool {
        if !self.contains(addr) {
            return false;
        }
        if self.smm_only_writes && !in_smm {
            return true;
        }
        self.mmio_write(addr, input)
    }

    pub fn mmio_read(&self, addr: u64, out: &mut [u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let offset = (addr - self.gpa_base) as usize;
        if self.mode == FlashMode::ReadArray {
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = self.data.get(offset + i).copied().unwrap_or(0xff);
            }
            return true;
        }
        let val = match self.mode {
            FlashMode::ReadId => match offset & 0xff {
                0x00 => 0x89,
                0x01 => 0x18,
                _ => 0x00,
            },
            FlashMode::CfiQuery => self.cfi_table.get(offset & 0xff).copied().unwrap_or(0),
            _ => self.status,
        };
        out.fill(0);
        if let Some(first) = out.first_mut() {
            *first = val;
        }
        true
    }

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
                    let s = offset & !(SECTOR_SIZE - 1);
                    let e = (s + SECTOR_SIZE).min(self.data.len());
                    self.data[s..e].fill(0xff);
                    self.status = if self.persist_range(s, e) { 0x80 } else { 0xa0 };
                } else {
                    self.status = 0xb0;
                }
                self.mode = FlashMode::ReadStatus;
            }
            FlashMode::BufferWriteCount => {
                self.mode = FlashMode::BufferWriteData {
                    remaining: usize::from(cmd) + 1,
                };
            }
            FlashMode::BufferWriteData { remaining } => {
                self.write_bytes(offset, input);
                self.mode = if remaining <= 1 {
                    FlashMode::BufferWriteConfirm
                } else {
                    FlashMode::BufferWriteData {
                        remaining: remaining - 1,
                    }
                };
            }
            FlashMode::BufferWriteConfirm => {
                self.status = if cmd == 0xd0 { 0x80 } else { 0xb0 };
                self.mode = FlashMode::ReadStatus;
            }
            FlashMode::ReadArray
            | FlashMode::ReadStatus
            | FlashMode::ReadId
            | FlashMode::CfiQuery => {
                self.mode = match cmd {
                    0x50 => {
                        self.status = 0x00;
                        FlashMode::ReadArray
                    }
                    0x70 => FlashMode::ReadStatus,
                    0x90 => FlashMode::ReadId,
                    0x98 => FlashMode::CfiQuery,
                    0x10 | 0x40 => FlashMode::SingleWrite,
                    0x20 => FlashMode::BlockEraseSetup,
                    0xe8 => {
                        self.status = 0x80;
                        FlashMode::BufferWriteCount
                    }
                    _ => FlashMode::ReadArray,
                };
            }
        }
        true
    }

    fn write_bytes(&mut self, offset: usize, input: &[u8]) {
        let len = (offset + input.len())
            .min(self.data.len())
            .saturating_sub(offset);
        if len == 0 {
            return;
        }
        for i in 0..len {
            self.data[offset + i] &= input[i];
        }
        if !self.persist_range(offset, offset + len) {
            self.status |= 0x90;
        }
    }

    fn persist_range(&self, start: usize, end: usize) -> bool {
        self.backing_file
            .as_ref()
            .is_none_or(|f| f.write_all_at(&self.data[start..end], start as u64).is_ok())
    }
}

fn build_cfi_table(size_bytes: usize) -> [u8; 0x40] {
    let mut cfi = [0u8; 0x40];
    cfi[0x10..0x17].copy_from_slice(&[b'Q', b'R', b'Y', 0x01, 0x00, 0x31, 0x00]);
    cfi[0x27] = size_bytes.next_power_of_two().trailing_zeros() as u8;
    cfi[0x28..0x2d].copy_from_slice(&[0x02, 0x00, 0x0a, 0x00, 0x01]);
    let num_sectors = (size_bytes / SECTOR_SIZE).saturating_sub(1) as u16;
    let sector_units = (SECTOR_SIZE / 256) as u16;
    cfi[0x2d..0x2f].copy_from_slice(&num_sectors.to_le_bytes());
    cfi[0x2f..0x31].copy_from_slice(&sector_units.to_le_bytes());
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
        let mut flash = CfiPflash01::new(base, initial, Some(&vars_path)).expect("create");

        assert!(flash.mmio_write(base, &[0x98]));
        let mut qry = [0u8; 3];
        for (i, b) in qry.iter_mut().enumerate() {
            assert!(flash.mmio_read(base + 0x10 + i as u64, std::slice::from_mut(b)));
        }
        assert_eq!(qry, *b"QRY");

        assert!(flash.mmio_write(base, &[0xff]));
        assert!(flash.mmio_write(base, &[0x20]));
        assert!(flash.mmio_write(base, &[0xd0]));
        let mut status = [0u8; 1];
        assert!(flash.mmio_read(base, &mut status) && status[0] == 0x80);

        assert!(flash.mmio_write(base, &[0x40]));
        assert!(flash.mmio_write(base + 0x10, &[0xde, 0xad, 0xbe, 0xef]));
        assert!(flash.mmio_write(base, &[0xff]));
        let mut rb = [0u8; 4];
        assert!(flash.mmio_read(base + 0x10, &mut rb) && rb == [0xde, 0xad, 0xbe, 0xef]);

        let disk = std::fs::read(&vars_path).expect("read persisted vars");
        assert_eq!(&disk[0..4], &[0xff; 4]);
        assert_eq!(&disk[0x10..0x14], &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(disk[4096], 0xaa);
    }
}
