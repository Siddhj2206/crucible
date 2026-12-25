use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::acpi::build_fw_cfg_bundle;
use crate::error::Result;
use crate::memory::{GuestMemory, HIGH_RAM_START, PCI_MMIO_HOLE_START};
use crate::pci::{ACPI_PM_TIMER_PORT, ACPI_PM1A_CNT_PORT};
use crate::smbios::build_smbios_bundle;

/// Standard x86 CMOS/RTC I/O ports.
pub const CMOS_INDEX_PORT: u16 = 0x70;
pub const CMOS_DATA_PORT: u16 = 0x71;

/// QEMU/OVMF `fw_cfg` I/O ports.
pub const FW_CFG_SELECTOR_PORT: u16 = 0x510;
pub const FW_CFG_DATA_PORT: u16 = 0x511;
pub const FW_CFG_DMA_HI_PORT: u16 = 0x514;
pub const FW_CFG_DMA_LO_PORT: u16 = 0x518;

/// OVMF debug console port (`0x402` returns `0xE9` on read, logs ASCII on write).
pub const OVMF_DEBUG_PORT: u16 = 0x402;

const FW_CFG_SIGNATURE: u16 = 0x0000;
const FW_CFG_ID: u16 = 0x0001;
const FW_CFG_NB_CPUS: u16 = 0x0005;
const FW_CFG_MAX_CPUS: u16 = 0x000f;
const FW_CFG_FILE_DIR: u16 = 0x0019;
const FW_CFG_FILE_FIRST: u16 = 0x0020;

const FW_CFG_DMA_CTL_ERROR: u32 = 0x01;
const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SKIP: u32 = 0x04;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;

/// Minimal CMOS / RTC device reporting guest RAM sizing to OVMF.
pub struct CmosRtc {
    index: u8,
    regs: [u8; 128],
}

impl CmosRtc {
    pub fn new(num_cpus: u16, ram_bytes: u64) -> Self {
        let mut regs = [0u8; 128];
        // Status registers A/B/C/D (RTC valid + 24h BCD mode)
        regs[0x0a] = 0x26;
        regs[0x0b] = 0x02; // 24-hour mode, BCD
        regs[0x0d] = 0x80; // VRT (RAM and time valid)

        // Valid RTC date/time in BCD (2026-01-01 00:00:00) so OVMF PcRtc.efi succeeds.
        regs[0x00] = 0x00; // Seconds
        regs[0x02] = 0x00; // Minutes
        regs[0x04] = 0x12; // Hours (12:00)
        regs[0x06] = 0x05; // Day of week (1..=7)
        regs[0x07] = 0x01; // Day of month (01)
        regs[0x08] = 0x01; // Month (01)
        regs[0x09] = 0x26; // Year (26)
        regs[0x32] = 0x20; // Century (20)

        // Base memory: 640 KiB (0x0280)
        regs[0x15] = 0x80;
        regs[0x16] = 0x02;

        // Extended memory above 1 MiB (in KiB, capped at 65535)
        let ext_kib = ram_bytes.saturating_sub(1024 * 1024).min(65535 * 1024) / 1024;
        regs[0x17] = (ext_kib & 0xff) as u8;
        regs[0x18] = ((ext_kib >> 8) & 0xff) as u8;
        regs[0x30] = regs[0x17];
        regs[0x31] = regs[0x18];

        // Memory above 16 MiB below the 32-bit PCI hole in 64 KiB blocks (OVMF reads 0x34/0x35!)
        let low_ram = ram_bytes.min(PCI_MMIO_HOLE_START);
        let above_16m_64k = low_ram.saturating_sub(16 * 1024 * 1024) / (64 * 1024);
        regs[0x34] = (above_16m_64k & 0xff) as u8;
        regs[0x35] = ((above_16m_64k >> 8) & 0xff) as u8;

        // Memory above 4 GiB in 64 KiB blocks (0x5b/0x5c/0x5d)
        let high_ram_64k = ram_bytes.saturating_sub(PCI_MMIO_HOLE_START) / (64 * 1024);
        regs[0x5b] = (high_ram_64k & 0xff) as u8;
        regs[0x5c] = ((high_ram_64k >> 8) & 0xff) as u8;
        regs[0x5d] = ((high_ram_64k >> 16) & 0xff) as u8;

        // Boot CPU count at 0x5f (0-based, i.e. n - 1)
        regs[0x5f] = num_cpus.saturating_sub(1).min(255) as u8;

        Self { index: 0, regs }
    }

    pub fn write(&mut self, port: u16, val: u8) {
        if port == CMOS_INDEX_PORT {
            self.index = val & 0x7f;
        } else if port == CMOS_DATA_PORT && (self.index as usize) < self.regs.len() {
            match self.index {
                // Register A bit 7 (UIP) is read-only.
                0x0a => self.regs[0x0a] = val & 0x7f,
                // Register C (IRQ flags) and Register D (VRT battery valid) are read-only.
                0x0c | 0x0d => {}
                idx => self.regs[idx as usize] = val,
            }
        }
    }

    pub fn read(&self, port: u16) -> u8 {
        if port != CMOS_DATA_PORT {
            return 0xff;
        }
        // Serve live host UTC time for RTC date/time registers (BCD encoded).
        if matches!(
            self.index,
            0x00 | 0x02 | 0x04 | 0x06 | 0x07 | 0x08 | 0x09 | 0x32
        ) {
            return read_host_utc_bcd(self.index);
        }
        self.regs.get(self.index as usize).copied().unwrap_or(0)
    }
}

fn to_bcd(val: u32) -> u8 {
    (((val / 10) % 10) << 4 | (val % 10)) as u8
}

/// Computes current host UTC date/time in CMOS BCD format (Howard Hinnant civil-from-days).
fn read_host_utc_bcd(reg: u8) -> u8 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let sec = (secs % 60) as u32;
    let min = ((secs / 60) % 60) as u32;
    let hour = ((secs / 3600) % 24) as u32;
    let days = (secs / 86400) as i64;
    let dow = (((days + 4).rem_euclid(7)) + 1) as u32; // 1 = Sunday .. 7 = Saturday

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    match reg {
        0x00 => to_bcd(sec),
        0x02 => to_bcd(min),
        0x04 => to_bcd(hour),
        0x06 => to_bcd(dow),
        0x07 => to_bcd(day),
        0x08 => to_bcd(month),
        0x09 => to_bcd((year.rem_euclid(100)) as u32),
        0x32 => to_bcd(((year / 100).rem_euclid(100)) as u32),
        _ => 0,
    }
}

/// ACPI PM Timer (3.579545 MHz) and PM1a_CNT S5 shutdown register.
pub struct AcpiPm {
    epoch: Instant,
    pm1a_cnt: u16,
}

impl Default for AcpiPm {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpiPm {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            pm1a_cnt: 0,
        }
    }

    pub fn read(&self, port: u16, data: &mut [u8]) -> bool {
        if port == ACPI_PM_TIMER_PORT {
            // 3,579,545 Hz monotonic counter
            let nanos = self.epoch.elapsed().as_nanos();
            let ticks = ((nanos * 3_579_545) / 1_000_000_000) as u32;
            let bytes = ticks.to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&bytes[..n]);
            return true;
        }
        if port == ACPI_PM1A_CNT_PORT {
            let bytes = self.pm1a_cnt.to_le_bytes();
            let n = data.len().min(2);
            data[..n].copy_from_slice(&bytes[..n]);
            return true;
        }
        false
    }

    /// Returns `true` if the guest requested ACPI S5 poweroff (`SLP_EN` bit 13 set).
    pub fn write(&mut self, port: u16, data: &[u8]) -> (bool, bool) {
        if port == ACPI_PM1A_CNT_PORT {
            let mut bytes = self.pm1a_cnt.to_le_bytes();
            let n = data.len().min(2);
            bytes[..n].copy_from_slice(&data[..n]);
            self.pm1a_cnt = u16::from_le_bytes(bytes);
            let shutdown = (self.pm1a_cnt & (1 << 13)) != 0;
            return (true, shutdown);
        }
        (false, false)
    }
}

struct FwCfgFile {
    name: String,
    selector: u16,
    data: Vec<u8>,
}

/// Minimal `fw_cfg` device (classic PIO + DMA) so OVMF discovers RAM (`etc/e820`) and CPUs.
pub struct FwCfg {
    selector: u16,
    offset: usize,
    dma_addr_hi: u32,
    num_cpus: u16,
    files: Vec<FwCfgFile>,
}

impl FwCfg {
    pub fn new(num_cpus: u16, ram_bytes: u64) -> Self {
        let mut cfg = Self {
            selector: 0,
            offset: 0,
            dma_addr_hi: 0,
            num_cpus,
            files: Vec::new(),
        };

        // Populate `etc/e820` with the guest RAM map (20-byte packed entries: addr, len, type).
        let mut e820 = Vec::new();
        let low_ram = ram_bytes.min(PCI_MMIO_HOLE_START);
        e820.extend_from_slice(&0u64.to_le_bytes());
        e820.extend_from_slice(&low_ram.to_le_bytes());
        e820.extend_from_slice(&1u32.to_le_bytes()); // E820_RAM
        if ram_bytes > PCI_MMIO_HOLE_START {
            let high_ram = ram_bytes - PCI_MMIO_HOLE_START;
            e820.extend_from_slice(&HIGH_RAM_START.to_le_bytes());
            e820.extend_from_slice(&high_ram.to_le_bytes());
            e820.extend_from_slice(&1u32.to_le_bytes());
        }
        cfg.add_file("etc/e820", e820);

        // Expose ACPI tables + QEMU/OVMF table-loader so AcpiPlatformDxe installs ACPI cleanly.
        let acpi = build_fw_cfg_bundle(num_cpus.min(255) as u8, ram_bytes);
        cfg.add_file("etc/acpi/tables", acpi.tables);
        cfg.add_file("etc/acpi/rsdp", acpi.rsdp);
        cfg.add_file("etc/table-loader", acpi.table_loader);

        // Expose SMBIOS 3.0 tables so OVMF SmbiosPlatformDxe populates system/CPU/RAM info.
        let smbios = build_smbios_bundle(num_cpus, ram_bytes);
        cfg.add_file("etc/smbios/smbios-anchor", smbios.anchor);
        cfg.add_file("etc/smbios/smbios-tables", smbios.tables);

        // Advertise a 16 GiB 64-bit PCIe MMIO aperture to OVMF (matching ACPI DSDT `_CRS`)
        // so large 64-bit prefetchable BARs (4 GiB `virtio-gpu` RESOURCE_BLOB BAR2) allocate cleanly.
        cfg.add_file("opt/ovmf/X-PciMmio64Mb", b"16384\0".to_vec());
        cfg
    }

    /// Exposes an OpenFirmware `bootorder` file (`\n`-separated device paths) to OVMF BDS.
    pub fn set_bootorder(&mut self, entries: &[String]) {
        if entries.is_empty() {
            return;
        }
        let mut payload = entries.join("\n");
        payload.push('\n');
        self.add_file("bootorder", payload.into_bytes());
    }

    pub fn add_file(&mut self, name: impl Into<String>, data: Vec<u8>) {
        let selector = FW_CFG_FILE_FIRST + (self.files.len() as u16);
        self.files.push(FwCfgFile {
            name: name.into(),
            selector,
            data,
        });
    }

    fn current_item_bytes(&self) -> Vec<u8> {
        match self.selector {
            FW_CFG_SIGNATURE => b"QEMU".to_vec(),
            FW_CFG_ID => 0x0000_0003u32.to_le_bytes().to_vec(), // Classic + DMA
            FW_CFG_NB_CPUS | FW_CFG_MAX_CPUS => self.num_cpus.to_le_bytes().to_vec(),
            FW_CFG_FILE_DIR => {
                let mut dir = Vec::new();
                dir.extend_from_slice(&(self.files.len() as u32).to_be_bytes());
                for f in &self.files {
                    dir.extend_from_slice(&(f.data.len() as u32).to_be_bytes());
                    dir.extend_from_slice(&f.selector.to_be_bytes());
                    dir.extend_from_slice(&0u16.to_be_bytes()); // reserved
                    let mut name_buf = [0u8; 56];
                    let raw = f.name.as_bytes();
                    let n = raw.len().min(55);
                    name_buf[..n].copy_from_slice(&raw[..n]);
                    dir.extend_from_slice(&name_buf);
                }
                dir
            }
            sel => self
                .files
                .iter()
                .find(|f| f.selector == sel)
                .map(|f| f.data.clone())
                .unwrap_or_default(),
        }
    }

    pub fn io_read(&mut self, port: u16, data: &mut [u8]) -> bool {
        if port == FW_CFG_DATA_PORT {
            let item = self.current_item_bytes();
            for byte in data.iter_mut() {
                *byte = item.get(self.offset).copied().unwrap_or(0);
                self.offset = self.offset.saturating_add(1);
            }
            return true;
        }
        if port == FW_CFG_DMA_HI_PORT {
            // DMA signature "QEMU" (big-endian)
            let sig = b"QEMU";
            let n = data.len().min(4);
            data[..n].copy_from_slice(&sig[..n]);
            return true;
        }
        if port == FW_CFG_DMA_LO_PORT {
            // DMA signature " CFG" (big-endian)
            let sig = b" CFG";
            let n = data.len().min(4);
            data[..n].copy_from_slice(&sig[..n]);
            return true;
        }
        false
    }

    pub fn io_write(&mut self, port: u16, data: &[u8], mem: &GuestMemory) -> Result<bool> {
        if port == FW_CFG_SELECTOR_PORT {
            if data.len() >= 2 {
                self.selector = u16::from_le_bytes([data[0], data[1]]);
                self.offset = 0;
            }
            return Ok(true);
        }
        if port == FW_CFG_DMA_HI_PORT {
            if data.len() >= 4 {
                self.dma_addr_hi = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            }
            return Ok(true);
        }
        if port == FW_CFG_DMA_LO_PORT {
            if data.len() >= 4 {
                let lo = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                let desc_gpa = (u64::from(self.dma_addr_hi) << 32) | u64::from(lo);
                self.dma_addr_hi = 0;
                self.execute_dma(desc_gpa, mem)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn execute_dma(&mut self, desc_gpa: u64, mem: &GuestMemory) -> Result<()> {
        let mut raw = [0u8; 16];
        mem.read_slice(desc_gpa, &mut raw)?;
        let control = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let length = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        let address = u64::from_be_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]);

        if (control & FW_CFG_DMA_CTL_SELECT) != 0 {
            self.selector = (control >> 16) as u16;
            self.offset = 0;
        }

        let mut status = 0u32;
        if (control & FW_CFG_DMA_CTL_READ) != 0 {
            let item = self.current_item_bytes();
            let mut out = vec![0u8; length];
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = item.get(self.offset + i).copied().unwrap_or(0);
            }
            self.offset = self.offset.saturating_add(length);
            if mem.write_slice(address, &out).is_err() {
                status |= FW_CFG_DMA_CTL_ERROR;
            }
        } else if (control & FW_CFG_DMA_CTL_SKIP) != 0 {
            self.offset = self.offset.saturating_add(length);
        } else if (control & FW_CFG_DMA_CTL_WRITE) != 0 {
            // Read-only fw_cfg entries reject writes cleanly.
            status |= FW_CFG_DMA_CTL_ERROR;
        }

        mem.write_slice(desc_gpa, &status.to_be_bytes())?;
        Ok(())
    }
}
