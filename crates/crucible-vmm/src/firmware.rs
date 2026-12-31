use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::acpi::build_fw_cfg_bundle_with_options;
use crate::error::Result;
use crate::memory::{DmaMemory, HIGH_RAM_START, PCI_MMIO_HOLE_START};
use crate::pci::{
    ACPI_PM_IO_BASE, ACPI_PM_TIMER_PORT, ACPI_PM1A_CNT_PORT, ACPI_SMI_EN_PORT, ACPI_SMI_STS_PORT,
};
use crate::smbios::build_smbios_bundle;

pub const APM_CNT_PORT: u16 = 0x00b2;
pub const APM_STS_PORT: u16 = 0x00b3;
pub const CMOS_INDEX_PORT: u16 = 0x70;
pub const CMOS_DATA_PORT: u16 = 0x71;
pub const FW_CFG_SELECTOR_PORT: u16 = 0x510;
pub const FW_CFG_DATA_PORT: u16 = 0x511;
pub const FW_CFG_DMA_HI_PORT: u16 = 0x514;
pub const FW_CFG_DMA_LO_PORT: u16 = 0x518;
pub const OVMF_DEBUG_PORT: u16 = 0x402;

const SMI_EN_GBL_SMI_EN: u32 = 1 << 0;
const SMI_EN_APMC_EN: u32 = 1 << 5;
const SMI_STS_APM_STS: u32 = 1 << 5;
const ICH9_LPC_SMI_F_BROADCAST: u64 = 1 << 0;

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

#[derive(Debug, Clone)]
pub struct CmosSnapshot {
    index: u8,
    regs: [u8; 128],
}

pub struct CmosRtc {
    index: u8,
    regs: [u8; 128],
}

impl CmosRtc {
    pub fn new(num_cpus: u16, ram_bytes: u64) -> Self {
        let mut regs = [0u8; 128];
        (regs[0x0a], regs[0x0b], regs[0x0d]) = (0x26, 0x02, 0x80);
        (
            regs[0x04], regs[0x06], regs[0x07], regs[0x08], regs[0x09], regs[0x32],
        ) = (0x12, 0x05, 0x01, 0x01, 0x26, 0x20);
        (regs[0x15], regs[0x16]) = (0x80, 0x02); // 640 KiB base

        let ext_kib = (ram_bytes.saturating_sub(1 << 20).min(65535 << 10) >> 10) as u16;
        regs[0x17..0x19].copy_from_slice(&ext_kib.to_le_bytes());
        regs[0x30..0x32].copy_from_slice(&ext_kib.to_le_bytes());

        let above_16m = (ram_bytes.min(PCI_MMIO_HOLE_START).saturating_sub(16 << 20) >> 16) as u16;
        regs[0x34..0x36].copy_from_slice(&above_16m.to_le_bytes());

        let high_64k = ram_bytes.saturating_sub(PCI_MMIO_HOLE_START) >> 16;
        regs[0x5b..0x5e].copy_from_slice(&high_64k.to_le_bytes()[..3]);
        regs[0x5f] = num_cpus.saturating_sub(1).min(255) as u8;
        Self { index: 0, regs }
    }

    pub fn write(&mut self, port: u16, val: u8) {
        if port == CMOS_INDEX_PORT {
            self.index = val & 0x7f;
        } else if port == CMOS_DATA_PORT && (self.index as usize) < self.regs.len() {
            match self.index {
                0x0a => self.regs[0x0a] = val & 0x7f,
                0x0c | 0x0d => {}
                idx => self.regs[idx as usize] = val,
            }
        }
    }

    pub fn snapshot(&self) -> CmosSnapshot {
        CmosSnapshot {
            index: self.index,
            regs: self.regs,
        }
    }

    pub fn restore(&mut self, snap: &CmosSnapshot) {
        (self.index, self.regs) = (snap.index, snap.regs);
    }

    pub fn read(&self, port: u16) -> u8 {
        if port != CMOS_DATA_PORT {
            return 0xff;
        }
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

fn read_host_utc_bcd(reg: u8) -> u8 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86400) as i64;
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
        0x00 => to_bcd((secs % 60) as u32),
        0x02 => to_bcd(((secs / 60) % 60) as u32),
        0x04 => to_bcd(((secs / 3600) % 24) as u32),
        0x06 => to_bcd(((days + 4).rem_euclid(7) + 1) as u32),
        0x07 => to_bcd(day),
        0x08 => to_bcd(month),
        0x09 => to_bcd(year.rem_euclid(100) as u32),
        0x32 => to_bcd((year / 100).rem_euclid(100) as u32),
        _ => 0,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AcpiPmWriteOutcome {
    pub handled: bool,
    pub shutdown: bool,
    pub trigger_smi: bool,
}

#[derive(Debug, Clone)]
pub struct AcpiPmSnapshot {
    elapsed_nanos: u128,
    pm1_sts: u16,
    pm1_en: u16,
    pm1a_cnt: u16,
    smi_en: u32,
    smi_sts: u32,
    apm_cnt: u8,
    apm_sts: u8,
}

pub struct AcpiPm {
    epoch: Instant,
    pm1_sts: u16,
    pm1_en: u16,
    pm1a_cnt: u16,
    smi_en: u32,
    smi_sts: u32,
    apm_cnt: u8,
    apm_sts: u8,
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
            pm1_sts: 0,
            pm1_en: 0,
            pm1a_cnt: 0x0001, // SCI_EN = 1
            smi_en: 0,
            smi_sts: 0,
            apm_cnt: 0,
            apm_sts: 0,
        }
    }

    pub fn snapshot(&self) -> AcpiPmSnapshot {
        AcpiPmSnapshot {
            elapsed_nanos: self.epoch.elapsed().as_nanos(),
            pm1_sts: self.pm1_sts,
            pm1_en: self.pm1_en,
            pm1a_cnt: self.pm1a_cnt,
            smi_en: self.smi_en,
            smi_sts: self.smi_sts,
            apm_cnt: self.apm_cnt,
            apm_sts: self.apm_sts,
        }
    }

    pub fn restore(&mut self, snap: &AcpiPmSnapshot) {
        let elapsed = Duration::from_nanos(u64::try_from(snap.elapsed_nanos).unwrap_or(u64::MAX));
        self.epoch = Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(Instant::now);
        (
            self.pm1_sts,
            self.pm1_en,
            self.pm1a_cnt,
            self.smi_en,
            self.smi_sts,
            self.apm_cnt,
            self.apm_sts,
        ) = (
            snap.pm1_sts,
            snap.pm1_en,
            snap.pm1a_cnt,
            snap.smi_en,
            snap.smi_sts,
            snap.apm_cnt,
            snap.apm_sts,
        );
    }

    pub fn trigger_power_button(&mut self) -> bool {
        self.pm1_sts |= 1 << 8;
        (self.pm1_en & (1 << 8)) != 0
    }

    pub fn read(&self, port: u16, data: &mut [u8]) -> bool {
        let copy = |src: &[u8], dst: &mut [u8]| {
            let n = dst.len().min(src.len());
            dst[..n].copy_from_slice(&src[..n]);
        };
        match port {
            ACPI_PM_IO_BASE => {
                let v = u32::from(self.pm1_sts) | (u32::from(self.pm1_en) << 16);
                copy(&v.to_le_bytes(), data);
            }
            p if p == ACPI_PM_IO_BASE + 2 => copy(&self.pm1_en.to_le_bytes(), data),
            ACPI_PM_TIMER_PORT => {
                let ticks = ((self.epoch.elapsed().as_nanos() * 3_579_545) / 1_000_000_000) as u32;
                copy(&ticks.to_le_bytes(), data);
            }
            ACPI_PM1A_CNT_PORT => copy(&self.pm1a_cnt.to_le_bytes(), data),
            ACPI_SMI_EN_PORT => copy(&self.smi_en.to_le_bytes(), data),
            ACPI_SMI_STS_PORT => copy(&self.smi_sts.to_le_bytes(), data),
            APM_CNT_PORT => data.fill(self.apm_cnt),
            APM_STS_PORT => data.fill(self.apm_sts),
            _ => return false,
        }
        true
    }

    pub fn write(&mut self, port: u16, data: &[u8], smi_locked: bool) -> AcpiPmWriteOutcome {
        let merge_u16 = |cur: u16| {
            let mut b = cur.to_le_bytes();
            let n = data.len().min(2);
            b[..n].copy_from_slice(&data[..n]);
            u16::from_le_bytes(b)
        };
        let merge_u32 = |cur: u32| {
            let mut b = cur.to_le_bytes();
            let n = data.len().min(4);
            b[..n].copy_from_slice(&data[..n]);
            u32::from_le_bytes(b)
        };
        let mut out = AcpiPmWriteOutcome {
            handled: true,
            ..Default::default()
        };
        match port {
            ACPI_PM_IO_BASE => {
                if data.len() >= 2 {
                    self.pm1_sts &= !u16::from_le_bytes([data[0], data[1]]);
                }
                if data.len() >= 4 {
                    self.pm1_en = u16::from_le_bytes([data[2], data[3]]);
                }
            }
            p if p == ACPI_PM_IO_BASE + 2 => self.pm1_en = merge_u16(self.pm1_en),
            ACPI_PM1A_CNT_PORT => {
                self.pm1a_cnt = merge_u16(self.pm1a_cnt);
                out.shutdown = (self.pm1a_cnt & (1 << 13)) != 0;
            }
            ACPI_SMI_EN_PORT => {
                let mut next = merge_u32(self.smi_en);
                if smi_locked {
                    next = (next & !SMI_EN_GBL_SMI_EN) | (self.smi_en & SMI_EN_GBL_SMI_EN);
                }
                self.smi_en = next;
            }
            ACPI_SMI_STS_PORT => self.smi_sts &= !merge_u32(0),
            APM_CNT_PORT => {
                self.apm_cnt = data.first().copied().unwrap_or(0);
                out.trigger_smi = (self.smi_en & (SMI_EN_GBL_SMI_EN | SMI_EN_APMC_EN))
                    == (SMI_EN_GBL_SMI_EN | SMI_EN_APMC_EN);
                if out.trigger_smi {
                    self.smi_sts |= SMI_STS_APM_STS;
                }
            }
            APM_STS_PORT => self.apm_sts = data.first().copied().unwrap_or(0),
            _ => return AcpiPmWriteOutcome::default(),
        }
        out
    }
}

struct FwCfgFile {
    name: String,
    selector: u16,
    data: Vec<u8>,
    writable: bool,
}

pub struct FwCfg {
    selector: u16,
    offset: usize,
    dma_addr_hi: u32,
    num_cpus: u16,
    broadcast_smi: bool,
    files: Vec<FwCfgFile>,
}

impl FwCfg {
    pub fn new(num_cpus: u16, ram_bytes: u64) -> Self {
        Self::new_with_options(num_cpus, ram_bytes, false, false)
    }

    pub fn new_with_options(
        num_cpus: u16,
        ram_bytes: u64,
        enable_tpm: bool,
        enable_smm: bool,
    ) -> Self {
        let mut cfg = Self {
            selector: 0,
            offset: 0,
            dma_addr_hi: 0,
            num_cpus,
            broadcast_smi: false,
            files: Vec::new(),
        };
        let mut e820 = Vec::new();
        let low_ram = ram_bytes.min(PCI_MMIO_HOLE_START);
        for (addr, len) in [(0u64, low_ram)].into_iter().chain(
            (ram_bytes > PCI_MMIO_HOLE_START).then_some((HIGH_RAM_START, ram_bytes - low_ram)),
        ) {
            e820.extend_from_slice(&addr.to_le_bytes());
            e820.extend_from_slice(&len.to_le_bytes());
            e820.extend_from_slice(&1u32.to_le_bytes());
        }
        cfg.add_file("etc/e820", e820);

        let acpi = build_fw_cfg_bundle_with_options(num_cpus.min(255) as u8, ram_bytes, enable_tpm);
        cfg.add_file("etc/acpi/tables", acpi.tables);
        cfg.add_file("etc/acpi/rsdp", acpi.rsdp);
        cfg.add_file("etc/table-loader", acpi.table_loader);

        let smbios = build_smbios_bundle(num_cpus, ram_bytes);
        cfg.add_file("etc/smbios/smbios-anchor", smbios.anchor);
        cfg.add_file("etc/smbios/smbios-tables", smbios.tables);
        cfg.add_file("opt/ovmf/X-PciMmio64Mb", b"16384\0".to_vec());

        if enable_smm {
            cfg.add_file(
                "etc/smi/supported-features",
                ICH9_LPC_SMI_F_BROADCAST.to_le_bytes().to_vec(),
            );
            cfg.add_writable_file("etc/smi/requested-features", 0u64.to_le_bytes().to_vec());
            cfg.add_file("etc/smi/features-ok", vec![0u8]);
        }
        cfg
    }

    pub fn broadcast_smi_enabled(&self) -> bool {
        self.broadcast_smi
    }

    pub fn set_bootorder(&mut self, entries: &[String]) {
        if !entries.is_empty() {
            self.add_file(
                "bootorder",
                format!("{}\n", entries.join("\n")).into_bytes(),
            );
        }
    }

    fn push_file(&mut self, name: impl Into<String>, data: Vec<u8>, writable: bool) {
        let selector = FW_CFG_FILE_FIRST + self.files.len() as u16;
        self.files.push(FwCfgFile {
            name: name.into(),
            selector,
            data,
            writable,
        });
    }

    pub fn add_file(&mut self, name: impl Into<String>, data: Vec<u8>) {
        self.push_file(name, data, false);
    }
    pub fn add_writable_file(&mut self, name: impl Into<String>, data: Vec<u8>) {
        self.push_file(name, data, true);
    }

    fn current_item_bytes(&self) -> Vec<u8> {
        match self.selector {
            FW_CFG_SIGNATURE => b"QEMU".to_vec(),
            FW_CFG_ID => 3u32.to_le_bytes().to_vec(),
            FW_CFG_NB_CPUS | FW_CFG_MAX_CPUS => self.num_cpus.to_le_bytes().to_vec(),
            FW_CFG_FILE_DIR => {
                let mut dir = (self.files.len() as u32).to_be_bytes().to_vec();
                for f in &self.files {
                    dir.extend_from_slice(&(f.data.len() as u32).to_be_bytes());
                    dir.extend_from_slice(&f.selector.to_be_bytes());
                    dir.extend_from_slice(&[0, 0]);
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
                .map_or_else(Vec::new, |f| f.data.clone()),
        }
    }

    pub fn io_read(&mut self, port: u16, data: &mut [u8]) -> bool {
        match port {
            FW_CFG_DATA_PORT => {
                let item = self.current_item_bytes();
                for byte in data.iter_mut() {
                    *byte = item.get(self.offset).copied().unwrap_or(0);
                    self.offset = self.offset.saturating_add(1);
                }
            }
            FW_CFG_DMA_HI_PORT | FW_CFG_DMA_LO_PORT => {
                let sig = if port == FW_CFG_DMA_HI_PORT {
                    b"QEMU"
                } else {
                    b" CFG"
                };
                let n = data.len().min(4);
                data[..n].copy_from_slice(&sig[..n]);
            }
            _ => return false,
        }
        true
    }

    pub fn io_write(&mut self, port: u16, data: &[u8], mem: &DmaMemory) -> Result<bool> {
        match port {
            FW_CFG_SELECTOR_PORT if data.len() >= 2 => {
                self.selector = u16::from_le_bytes([data[0], data[1]]);
                self.offset = 0;
            }
            FW_CFG_DMA_HI_PORT if data.len() >= 4 => {
                self.dma_addr_hi = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            }
            FW_CFG_DMA_LO_PORT if data.len() >= 4 => {
                let lo = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                let desc_gpa = (u64::from(self.dma_addr_hi) << 32) | u64::from(lo);
                self.dma_addr_hi = 0;
                self.execute_dma(desc_gpa, mem)?;
            }
            FW_CFG_SELECTOR_PORT | FW_CFG_DMA_HI_PORT | FW_CFG_DMA_LO_PORT => {}
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn execute_dma(&mut self, desc_gpa: u64, mem: &DmaMemory) -> Result<()> {
        const MAX_DMA: usize = 16 * 1024 * 1024;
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
            if length > MAX_DMA {
                status |= FW_CFG_DMA_CTL_ERROR;
            } else {
                let is_smi_ok = self
                    .files
                    .iter()
                    .any(|f| f.selector == self.selector && f.name == "etc/smi/features-ok");
                let item = self.current_item_bytes();
                let out: Vec<u8> = (0..length)
                    .map(|i| item.get(self.offset + i).copied().unwrap_or(0))
                    .collect();
                self.offset = self.offset.saturating_add(length);
                if mem.write_slice(address, &out).is_err() {
                    status |= FW_CFG_DMA_CTL_ERROR;
                } else if is_smi_ok
                    && let Some(req) = self
                        .files
                        .iter_mut()
                        .find(|f| f.name == "etc/smi/requested-features")
                {
                    req.writable = false;
                }
            }
        } else if (control & FW_CFG_DMA_CTL_SKIP) != 0 {
            self.offset = self.offset.saturating_add(length);
        } else if (control & FW_CFG_DMA_CTL_WRITE) != 0 {
            let mut wrote_smi_req = None;
            if length > MAX_DMA {
                status |= FW_CFG_DMA_CTL_ERROR;
            } else if let Some(file) = self
                .files
                .iter_mut()
                .find(|f| f.selector == self.selector && f.writable)
            {
                let mut incoming = vec![0u8; length];
                if mem.read_slice(address, &mut incoming).is_err() {
                    status |= FW_CFG_DMA_CTL_ERROR;
                } else {
                    for (i, &b) in incoming.iter().enumerate() {
                        if let Some(dst) = file.data.get_mut(self.offset + i) {
                            *dst = b;
                        }
                    }
                    self.offset = self.offset.saturating_add(length);
                    if file.name == "etc/smi/requested-features" && file.data.len() >= 8 {
                        let d = &file.data;
                        wrote_smi_req = Some(u64::from_le_bytes([
                            d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
                        ]));
                    }
                }
            } else {
                status |= FW_CFG_DMA_CTL_ERROR;
            }
            if let Some(req) = wrote_smi_req {
                let ok = (req & !ICH9_LPC_SMI_F_BROADCAST) == 0;
                if ok {
                    self.broadcast_smi = (req & ICH9_LPC_SMI_F_BROADCAST) != 0;
                }
                if let Some(f) = self
                    .files
                    .iter_mut()
                    .find(|f| f.name == "etc/smi/features-ok")
                {
                    f.data = vec![u8::from(ok)];
                }
            }
        }
        mem.write_slice(desc_gpa, &status.to_be_bytes())
    }
}
