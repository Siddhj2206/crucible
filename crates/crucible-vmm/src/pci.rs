use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::checkpoint::SnapshotSupport;
use crate::error::Result;
use crate::kvm::{IrqRouter, SmmController};
use crate::memory::GuestMemory;
use crate::virtio::VirtioDevice;
use crate::virtio::pci::{VIRTIO_PCI_BAR_SIZE, VirtioPciDevice, VirtioTransportSnapshot};
use crate::virtio::vhost::VhostBackend;

pub use crate::layout::{
    ACPI_PM_IO_BASE, ACPI_PM_TIMER_PORT, ACPI_SMI_EN_PORT, ACPI_SMI_STS_PORT, PCIE_ECAM_BASE,
    PCIE_ECAM_SIZE,
};
/// Base GPA for 32-bit PCI MMIO BARs (`0x8000_0000..0xE000_0000`).
pub const PCI_MMIO_BAR_BASE: u64 = crate::layout::PCI_MMIO_HOLE_START;

pub const PCI_CONFIG_ADDRESS_PORT: u16 = 0xcf8;
pub const PCI_CONFIG_DATA_PORT: u16 = 0xcfc;

pub const ACPI_PM1A_CNT_PORT: u16 = ACPI_PM_IO_BASE + 0x04;

// Q35 MCH (`00:00.0`) SMRAM / TSEG registers.
const MCH_EXT_TSEG_MBYTES: usize = 0x50;
const MCH_SMRAM_DWORD: usize = 0x9c;
const SMRAMC_G_SMRAME: u8 = 1 << 3;
const SMRAMC_D_LCK: u8 = 1 << 4;
const SMRAMC_D_OPEN: u8 = 1 << 6;
const SMRAMC_C_BASE_SEG: u8 = 0x02;
const ESMRAMC_T_EN: u8 = 1 << 0;
const ESMRAMC_TSEG_SZ_MASK: u8 = 0x06;
const ESMRAMC_DEFAULT: u8 = 0x38;

const ICH9_LPC_GEN_PMCON_1: usize = 0xa0;
const ICH9_LPC_SMI_LOCK: u16 = 1 << 4;

struct Q35HostBridge {
    func: PciFunction,
    smm: Option<Arc<SmmController>>,
    ext_tseg_mbytes: u16,
    smramc: u8,
    esmramc: u8,
}

impl Q35HostBridge {
    fn new(smm: Option<Arc<SmmController>>) -> Self {
        let mut func = PciFunction::new(0, 0, 0, 0x8086, 0x29c0);
        func.set_class(0x06, 0x00, 0x00, 0x00);
        func.set_subsystem(0x1af4, 0x1100);
        func.write_u32_raw(0x60, (PCIE_ECAM_BASE as u32) | 0x01);
        let (smramc, esmramc) = (SMRAMC_C_BASE_SEG, ESMRAMC_DEFAULT);
        func.write_u32_raw(MCH_SMRAM_DWORD, u32::from_le_bytes([0, smramc, esmramc, 0]));
        Self {
            func,
            smm,
            ext_tseg_mbytes: 0,
            smramc,
            esmramc,
        }
    }

    fn tseg_size_bytes(&self) -> u64 {
        match (self.esmramc & ESMRAMC_TSEG_SZ_MASK) >> 1 {
            0 => 1024 * 1024,
            1 => 2 * 1024 * 1024,
            3 if (1..=64).contains(&self.ext_tseg_mbytes) => {
                u64::from(self.ext_tseg_mbytes) * 1024 * 1024
            }
            _ => 8 * 1024 * 1024,
        }
    }

    fn is_locked(&self) -> bool {
        (self.smramc & SMRAMC_D_LCK) != 0
    }
}

impl PciEndpoint for Q35HostBridge {
    fn bdf(&self) -> (u8, u8, u8) {
        self.func.bdf()
    }

    fn config_read(&self, offset: usize) -> u32 {
        let aligned = offset & !3;
        if aligned == MCH_EXT_TSEG_MBYTES {
            return (self.func.read_u32(aligned) & 0xffff_0000) | u32::from(self.ext_tseg_mbytes);
        }
        if aligned == MCH_SMRAM_DWORD {
            let mut b = self.func.read_u32(aligned).to_le_bytes();
            b[1] = self.smramc;
            b[2] = self.esmramc;
            return u32::from_le_bytes(b);
        }
        self.func.read_u32(aligned)
    }

    fn config_write(&mut self, offset: usize, val: u32) {
        let aligned = offset & !3;
        if aligned == MCH_EXT_TSEG_MBYTES {
            if self.smm.is_some() && !self.is_locked() {
                let req = (val & 0xffff) as u16;
                self.ext_tseg_mbytes = if req == 0xffff { 64 } else { req.min(64) };
            }
            let cur = self.func.read_u32(aligned);
            self.func.write_u32_raw(
                aligned,
                (cur & 0xffff_0000) | u32::from(self.ext_tseg_mbytes),
            );
            return;
        }
        if aligned == MCH_SMRAM_DWORD {
            let bytes = val.to_le_bytes();
            if !self.is_locked() {
                let mut smramc = (bytes[1] & !0x07) | SMRAMC_C_BASE_SEG;
                if (smramc & SMRAMC_D_LCK) != 0 {
                    smramc &= !SMRAMC_D_OPEN;
                }
                self.smramc = smramc;
                self.esmramc = (bytes[2] & !ESMRAMC_DEFAULT) | ESMRAMC_DEFAULT;
            }
            let mut stored = bytes;
            stored[1] = self.smramc;
            stored[2] = self.esmramc;
            self.func.write_u32_raw(aligned, u32::from_le_bytes(stored));
            if let Some(smm) = &self.smm {
                let closed =
                    (self.esmramc & ESMRAMC_T_EN) != 0 && (self.smramc & SMRAMC_G_SMRAME) != 0;
                if let Err(err) = smm.update_tseg(self.tseg_size_bytes(), !closed) {
                    eprintln!("[crucible-vmm] fatal: SMM TSEG protection update failed: {err}");
                }
            }
            return;
        }
        self.func.write_u32(aligned, val);
    }
}

struct Ich9LpcBridge {
    func: PciFunction,
    smm: Option<Arc<SmmController>>,
}

impl Ich9LpcBridge {
    fn new(smm: Option<Arc<SmmController>>) -> Self {
        let mut func = PciFunction::new(0, 0x1f, 0, 0x8086, 0x2918);
        func.set_class(0x06, 0x01, 0x00, 0x02);
        func.set_header_type(0x80);
        func.write_u32_raw(0x40, u32::from(ACPI_PM_IO_BASE) | 0x01);
        func.write_u32_raw(0x44, 0x80);
        Self { func, smm }
    }
}

impl PciEndpoint for Ich9LpcBridge {
    fn bdf(&self) -> (u8, u8, u8) {
        self.func.bdf()
    }
    fn config_read(&self, offset: usize) -> u32 {
        self.func.read_u32(offset)
    }
    fn config_write(&mut self, offset: usize, val: u32) {
        let aligned = offset & !3;
        if aligned == ICH9_LPC_GEN_PMCON_1 {
            let cur = self.func.read_u32(aligned);
            let mut next = val;
            if (cur as u16 & ICH9_LPC_SMI_LOCK) != 0 {
                next |= u32::from(ICH9_LPC_SMI_LOCK);
            }
            if (next as u16 & ICH9_LPC_SMI_LOCK) != 0
                && let Some(smm) = &self.smm
            {
                smm.set_smi_locked();
            }
            self.func.write_u32_raw(aligned, next);
            return;
        }
        self.func.write_u32(aligned, val);
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct BarInfo {
    size: u64,
    is_high_half: bool,
}

/// Snapshot of a single PCIe endpoint's configuration space and optional VirtIO transport state.
#[derive(Clone)]
pub struct PciDeviceSnapshot {
    pub bdf: (u8, u8, u8),
    pub config: Box<[u8; 4096]>,
    pub virtio: Option<VirtioTransportSnapshot>,
}

/// Generic PCIe endpoint trait implemented by host/LPC bridges and VirtIO 1.2 devices.
pub trait PciEndpoint: Send {
    fn bdf(&self) -> (u8, u8, u8);
    fn config_read(&self, offset: usize) -> u32;
    fn config_write(&mut self, offset: usize, val: u32);
    fn mmio_read(&mut self, _addr: u64, _data: &mut [u8]) -> bool {
        false
    }
    fn mmio_write(
        &mut self,
        _addr: u64,
        _data: &[u8],
        _mem: &Arc<GuestMemory>,
        _irqs: Option<&Arc<IrqRouter>>,
    ) -> Result<bool> {
        Ok(false)
    }
    fn snapshot_support(&self) -> (String, SnapshotSupport) {
        (format!("pci-{:?}", self.bdf()), SnapshotSupport::Full)
    }
    fn quiesce(&mut self) {}
    fn resume(&mut self) {}
    fn capture_state(&self) -> Option<PciDeviceSnapshot> {
        None
    }
    fn restore_state(&mut self, _snap: &PciDeviceSnapshot) -> Result<()> {
        Ok(())
    }
}

/// A single PCIe function's 4 KiB configuration space.
pub struct PciFunction {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    config: [u8; 4096],
    bars: [BarInfo; 6],
    next_cap_offset: u8,
    last_cap_offset: u8,
}

impl PciFunction {
    pub fn new(bus: u8, device: u8, function: u8, vendor_id: u16, device_id: u16) -> Self {
        let mut config = [0u8; 4096];
        config[0..2].copy_from_slice(&vendor_id.to_le_bytes());
        config[2..4].copy_from_slice(&device_id.to_le_bytes());
        Self {
            bus,
            device,
            function,
            config,
            bars: [BarInfo::default(); 6],
            next_cap_offset: 0x40,
            last_cap_offset: 0,
        }
    }

    pub fn set_class(&mut self, class: u8, subclass: u8, prog_if: u8, revision: u8) {
        self.config[0x08..0x0c].copy_from_slice(&[revision, prog_if, subclass, class]);
    }

    pub fn set_header_type(&mut self, header_type: u8) {
        self.config[0x0e] = header_type;
    }

    pub fn set_subsystem(&mut self, sub_vendor: u16, sub_device: u16) {
        self.config[0x2c..0x2e].copy_from_slice(&sub_vendor.to_le_bytes());
        self.config[0x2e..0x30].copy_from_slice(&sub_device.to_le_bytes());
    }

    pub fn set_interrupt(&mut self, line: u8, pin: u8) {
        self.config[0x3c] = line;
        self.config[0x3d] = pin;
    }

    pub fn config_snapshot(&self) -> Box<[u8; 4096]> {
        Box::new(self.config)
    }

    pub fn restore_config(&mut self, config: &[u8; 4096]) {
        self.config.copy_from_slice(config);
    }

    pub fn add_capability(&mut self, cap: &[u8]) -> u8 {
        let offset = self.next_cap_offset;
        let off = usize::from(offset);
        assert!(cap.len() >= 2 && off + cap.len() <= 256);

        self.config[0x06] |= 0x10;
        if self.last_cap_offset == 0 {
            self.config[0x34] = offset;
        } else {
            self.config[usize::from(self.last_cap_offset) + 1] = offset;
        }
        self.config[off..off + cap.len()].copy_from_slice(cap);
        self.config[off + 1] = 0;

        self.last_cap_offset = offset;
        self.next_cap_offset = offset.saturating_add(((cap.len() + 3) & !3) as u8);
        offset
    }

    pub fn write_u32_raw(&mut self, offset: usize, val: u32) {
        if offset + 4 <= self.config.len() {
            self.config[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
        }
    }

    pub fn set_bar64(&mut self, idx: usize, addr: u64, size: u64) {
        self.set_bar64_with_flags(idx, addr, size, false);
    }

    pub fn set_bar64_prefetchable(&mut self, idx: usize, addr: u64, size: u64) {
        self.set_bar64_with_flags(idx, addr, size, true);
    }

    fn set_bar64_with_flags(&mut self, idx: usize, addr: u64, size: u64, prefetchable: bool) {
        if idx >= 5 {
            return;
        }
        let flags = if prefetchable { 0x0c } else { 0x04 };
        self.write_u32_raw(0x10 + idx * 4, ((addr as u32) & !0xf) | flags);
        self.write_u32_raw(0x10 + (idx + 1) * 4, (addr >> 32) as u32);
        self.bars[idx] = BarInfo {
            size,
            is_high_half: false,
        };
        self.bars[idx + 1] = BarInfo {
            size,
            is_high_half: true,
        };
    }

    pub fn bar64_addr(&self, idx: usize) -> u64 {
        if idx >= 5 {
            return 0;
        }
        let lo = u64::from(self.read_u32(0x10 + idx * 4) & !0xf);
        let hi = u64::from(self.read_u32(0x10 + (idx + 1) * 4));
        (hi << 32) | lo
    }

    pub fn msix_control(&self, cap_offset: u8) -> (bool, bool) {
        let off = usize::from(cap_offset);
        let ctrl = u16::from_le_bytes([self.config[off + 2], self.config[off + 3]]);
        ((ctrl & (1 << 15)) != 0, (ctrl & (1 << 14)) != 0)
    }

    pub fn read_u32(&self, offset: usize) -> u32 {
        let aligned = offset & !3;
        if aligned + 4 > self.config.len() {
            return 0xffff_ffff;
        }
        u32::from_le_bytes([
            self.config[aligned],
            self.config[aligned + 1],
            self.config[aligned + 2],
            self.config[aligned + 3],
        ])
    }

    pub fn write_u32(&mut self, offset: usize, val: u32) {
        let aligned = offset & !3;
        // Enforce PCIe read-only header fields: Vendor/Device (0x00), Rev/Class (0x08),
        // Cardbus/Subsystem/ExpROM/CapPtr/Reserved (0x28..0x38).
        if aligned + 4 > self.config.len()
            || matches!(aligned, 0x00 | 0x08 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38)
        {
            return;
        }
        if aligned == 0x04 {
            // Command register: allow standard R/W bits (I/O, Mem, BusMaster, SERR, INTx Disable);
            // Status register (0x06..0x07) is preserved read-only.
            let cmd = (val as u16) & 0x0547;
            self.config[0x04..0x06].copy_from_slice(&cmd.to_le_bytes());
            return;
        }
        if aligned == 0x0c {
            // Preserve read-only Header Type (byte 0x0e); allow Cache Line / Latency / BIST.
            let bytes = val.to_le_bytes();
            self.config[0x0c] = bytes[0];
            self.config[0x0d] = bytes[1];
            self.config[0x0f] = bytes[3];
            return;
        }
        if aligned == 0x3c {
            // Only Interrupt Line (byte 0x3c) is R/W; Interrupt Pin / MinGnt / MaxLat are RO.
            self.config[0x3c] = val as u8;
            return;
        }
        if (0x10..0x28).contains(&aligned) {
            let bar = self.bars[(aligned - 0x10) / 4];
            if bar.size == 0 {
                return;
            }
            let mask64 = !(bar.size - 1);
            if bar.is_high_half {
                let mask_hi = (mask64 >> 32) as u32;
                let out = if val == 0xffff_ffff {
                    mask_hi
                } else {
                    val & mask_hi
                };
                self.write_u32_raw(aligned, out);
            } else {
                let flags = u32::from(self.config[aligned] & 0x0f);
                let mask_lo = (mask64 as u32) & !0x0f;
                let out = if val == 0xffff_ffff {
                    mask_lo | flags
                } else {
                    (val & mask_lo) | flags
                };
                self.write_u32_raw(aligned, out);
            }
            return;
        }
        self.write_u32_raw(aligned, val);
    }
}

impl PciEndpoint for PciFunction {
    fn bdf(&self) -> (u8, u8, u8) {
        (self.bus, self.device, self.function)
    }
    fn config_read(&self, offset: usize) -> u32 {
        self.read_u32(offset)
    }
    fn config_write(&mut self, offset: usize, val: u32) {
        self.write_u32(offset, val);
    }
}

struct PciSlot {
    bdf: (u8, u8, u8),
    /// Lock-free BAR0 base tracker for VirtIO endpoints (`None` for bridges without MMIO BARs).
    bar0_base: Option<Arc<AtomicU64>>,
    bar0_size: u64,
    endpoint: Mutex<Box<dyn PciEndpoint>>,
}

/// Lock-free-routed PCIe Root Complex supporting `0xCF8`/`0xCFC`, ECAM (`0xE000_0000`),
/// and per-endpoint locking so slow device operations never block unrelated PCI devices.
pub struct PciBus {
    config_address: AtomicU32,
    endpoints: Vec<PciSlot>,
    next_slot: u8,
    next_bar_addr: u64,
    next_irq: u32,
}

impl Default for PciBus {
    fn default() -> Self {
        Self::new_q35_modern()
    }
}

impl PciBus {
    pub fn new_q35_modern() -> Self {
        Self::new_q35_modern_with_smm(None)
    }

    pub fn new_q35_modern_with_smm(smm: Option<Arc<SmmController>>) -> Self {
        let mut bus = Self {
            config_address: AtomicU32::new(0),
            endpoints: Vec::new(),
            next_slot: 1,
            next_bar_addr: PCI_MMIO_BAR_BASE,
            next_irq: 10,
        };
        bus.push_endpoint(Box::new(Q35HostBridge::new(smm.clone())), None, 0);
        bus.push_endpoint(Box::new(Ich9LpcBridge::new(smm)), None, 0);
        bus
    }

    fn push_endpoint(
        &mut self,
        endpoint: Box<dyn PciEndpoint>,
        bar0_base: Option<Arc<AtomicU64>>,
        bar0_size: u64,
    ) {
        self.endpoints.push(PciSlot {
            bdf: endpoint.bdf(),
            bar0_base,
            bar0_size,
            endpoint: Mutex::new(endpoint),
        });
    }

    pub fn alloc_slot_bar_irq(&mut self) -> (u8, u64, u32) {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.saturating_add(1);
        let bar_base = self.next_bar_addr;
        self.next_bar_addr += VIRTIO_PCI_BAR_SIZE;
        let irq = self.next_irq;
        self.next_irq = if self.next_irq >= 15 {
            10
        } else {
            self.next_irq + 1
        };
        (slot, bar_base, irq)
    }

    pub fn add_vhost_device(&mut self, backend: VhostBackend) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        let ep = VirtioPciDevice::new_vhost(slot, bar_base, irq, backend);
        let tracker = ep.bar0_tracker();
        self.push_endpoint(Box::new(ep), Some(tracker), VIRTIO_PCI_BAR_SIZE);
        (slot, irq)
    }

    pub fn add_virtio_device(
        &mut self,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
    ) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        let ep = VirtioPciDevice::new(slot, bar_base, irq, class, subclass, device);
        let tracker = ep.bar0_tracker();
        self.push_endpoint(Box::new(ep), Some(tracker), VIRTIO_PCI_BAR_SIZE);
        (slot, irq)
    }

    pub fn add_virtio_device_with_shm(
        &mut self,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
        shm_base_gpa: u64,
        shm_size: u64,
        shm_gpa_tracker: Arc<AtomicU64>,
    ) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        let ep = VirtioPciDevice::new(slot, bar_base, irq, class, subclass, device).with_shm_bar(
            2,
            1,
            shm_base_gpa,
            shm_size,
            shm_gpa_tracker,
        );
        let tracker = ep.bar0_tracker();
        self.push_endpoint(Box::new(ep), Some(tracker), VIRTIO_PCI_BAR_SIZE);
        (slot, irq)
    }

    fn find(&self, bus: u8, dev: u8, func: u8) -> Option<&Mutex<Box<dyn PciEndpoint>>> {
        self.endpoints
            .iter()
            .find(|s| s.bdf == (bus, dev, func))
            .map(|s| &s.endpoint)
    }

    fn read_cfg(&self, bdf: (u8, u8, u8), reg: usize, byte_off: usize, data: &mut [u8]) {
        let val = self.find(bdf.0, bdf.1, bdf.2).map_or(0xffff_ffff, |ep| {
            ep.lock()
                .unwrap_or_else(|e| e.into_inner())
                .config_read(reg)
        });
        let bytes = val.to_le_bytes();
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = bytes.get(byte_off + i).copied().unwrap_or(0xff);
        }
    }

    fn write_cfg(&self, bdf: (u8, u8, u8), reg: usize, byte_off: usize, data: &[u8]) {
        if let Some(ep_lock) = self.find(bdf.0, bdf.1, bdf.2) {
            let mut ep = ep_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut bytes = ep.config_read(reg).to_le_bytes();
            for (i, &b) in data.iter().enumerate() {
                if let Some(dst) = bytes.get_mut(byte_off + i) {
                    *dst = b;
                }
            }
            ep.config_write(reg, u32::from_le_bytes(bytes));
        }
    }

    pub fn io_read(&self, port: u16, data: &mut [u8]) -> bool {
        if port == PCI_CONFIG_ADDRESS_PORT {
            let bytes = self.config_address.load(Ordering::Acquire).to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&bytes[..n]);
            return true;
        }
        if (PCI_CONFIG_DATA_PORT..PCI_CONFIG_DATA_PORT + 4).contains(&port) {
            let cfg = self.config_address.load(Ordering::Acquire);
            if (cfg & 0x8000_0000) == 0 {
                data.fill(0xff);
                return true;
            }
            let bdf = (
                ((cfg >> 16) & 0xff) as u8,
                ((cfg >> 11) & 0x1f) as u8,
                ((cfg >> 8) & 0x07) as u8,
            );
            self.read_cfg(
                bdf,
                (cfg & 0xfc) as usize,
                usize::from(port - PCI_CONFIG_DATA_PORT),
                data,
            );
            return true;
        }
        false
    }

    pub fn io_write(&self, port: u16, data: &[u8]) -> bool {
        if port == PCI_CONFIG_ADDRESS_PORT {
            let mut bytes = self.config_address.load(Ordering::Acquire).to_le_bytes();
            let n = data.len().min(4);
            bytes[..n].copy_from_slice(&data[..n]);
            self.config_address
                .store(u32::from_le_bytes(bytes), Ordering::Release);
            return true;
        }
        if (PCI_CONFIG_DATA_PORT..PCI_CONFIG_DATA_PORT + 4).contains(&port) {
            let cfg = self.config_address.load(Ordering::Acquire);
            if (cfg & 0x8000_0000) != 0 {
                let bdf = (
                    ((cfg >> 16) & 0xff) as u8,
                    ((cfg >> 11) & 0x1f) as u8,
                    ((cfg >> 8) & 0x07) as u8,
                );
                self.write_cfg(
                    bdf,
                    (cfg & 0xfc) as usize,
                    usize::from(port - PCI_CONFIG_DATA_PORT),
                    data,
                );
            }
            return true;
        }
        false
    }

    pub fn ecam_read(&self, addr: u64, data: &mut [u8]) -> bool {
        if !(PCIE_ECAM_BASE..PCIE_ECAM_BASE + PCIE_ECAM_SIZE).contains(&addr) {
            return false;
        }
        let rel = addr - PCIE_ECAM_BASE;
        let bdf = (
            ((rel >> 20) & 0xff) as u8,
            ((rel >> 15) & 0x1f) as u8,
            ((rel >> 12) & 0x07) as u8,
        );
        let reg = (rel & 0xfff) as usize;
        self.read_cfg(bdf, reg & !3, reg & 3, data);
        true
    }

    pub fn ecam_write(&self, addr: u64, data: &[u8]) -> bool {
        if !(PCIE_ECAM_BASE..PCIE_ECAM_BASE + PCIE_ECAM_SIZE).contains(&addr) {
            return false;
        }
        let rel = addr - PCIE_ECAM_BASE;
        let bdf = (
            ((rel >> 20) & 0xff) as u8,
            ((rel >> 15) & 0x1f) as u8,
            ((rel >> 12) & 0x07) as u8,
        );
        let reg = (rel & 0xfff) as usize;
        self.write_cfg(bdf, reg & !3, reg & 3, data);
        true
    }

    fn find_mmio_slot(&self, addr: u64) -> Option<&Mutex<Box<dyn PciEndpoint>>> {
        self.endpoints.iter().find_map(|s| {
            let base = s.bar0_base.as_ref()?.load(Ordering::Acquire);
            (base != 0 && addr >= base && addr < base.saturating_add(s.bar0_size))
                .then_some(&s.endpoint)
        })
    }

    pub fn mmio_read(&self, addr: u64, data: &mut [u8]) -> bool {
        self.find_mmio_slot(addr).is_some_and(|ep| {
            ep.lock()
                .unwrap_or_else(|e| e.into_inner())
                .mmio_read(addr, data)
        })
    }

    pub fn mmio_write(
        &self,
        addr: u64,
        data: &[u8],
        mem: &Arc<GuestMemory>,
        irqs: Option<&Arc<IrqRouter>>,
    ) -> Result<bool> {
        let Some(ep) = self.find_mmio_slot(addr) else {
            return Ok(false);
        };
        ep.lock()
            .unwrap_or_else(|e| e.into_inner())
            .mmio_write(addr, data, mem, irqs)
    }

    /// Returns `(device_label, SnapshotSupport)` for every PCI endpoint that cannot
    /// participate in deterministic live rewind.
    pub fn snapshot_blockers(&self) -> Vec<(String, SnapshotSupport)> {
        self.endpoints
            .iter()
            .filter_map(|slot| {
                let (name, support) = slot
                    .endpoint
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .snapshot_support();
                (!support.is_rewindable()).then_some((name, support))
            })
            .collect()
    }

    pub fn quiesce_all(&self) {
        for slot in &self.endpoints {
            slot.endpoint
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .quiesce();
        }
    }

    pub fn resume_all(&self) {
        for slot in &self.endpoints {
            slot.endpoint
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resume();
        }
    }

    pub fn capture_state(&self) -> (u32, Vec<PciDeviceSnapshot>) {
        let cfg_addr = self.config_address.load(Ordering::Acquire);
        let devices = self
            .endpoints
            .iter()
            .filter_map(|slot| {
                slot.endpoint
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .capture_state()
            })
            .collect();
        (cfg_addr, devices)
    }

    pub fn restore_state(&self, cfg_addr: u32, devices: &[PciDeviceSnapshot]) -> Result<()> {
        self.config_address.store(cfg_addr, Ordering::Release);
        for snap in devices {
            if let Some(ep_lock) = self.find(snap.bdf.0, snap.bdf.1, snap.bdf.2) {
                ep_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .restore_state(snap)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::VirtioRng;

    #[test]
    fn q35_host_bridge_and_ecam_report_expected_ids() {
        let bus = PciBus::new_q35_modern();
        bus.io_write(PCI_CONFIG_ADDRESS_PORT, &0x8000_0000u32.to_le_bytes());
        let mut id = [0u8; 4];
        assert!(bus.io_read(PCI_CONFIG_DATA_PORT, &mut id));
        assert_eq!(u32::from_le_bytes(id), 0x29c0_8086);

        let lpc_ecam = PCIE_ECAM_BASE + (0x1f << 15);
        let mut lpc_id = [0u8; 4];
        assert!(bus.ecam_read(lpc_ecam, &mut lpc_id));
        assert_eq!(u32::from_le_bytes(lpc_id), 0x2918_8086);
    }

    #[test]
    fn virtio_pci_bar64_sizing_and_capabilities_work() {
        let mut bus = PciBus::new_q35_modern();
        let (slot, _irq) = bus.add_virtio_device(
            0x00,
            0xff,
            Box::new(VirtioRng::new().expect("open urandom")),
        );
        let ecam = PCIE_ECAM_BASE + (u64::from(slot) << 15);
        let mut id = [0u8; 4];
        assert!(bus.ecam_read(ecam, &mut id));
        assert_eq!(u32::from_le_bytes(id), 0x1044_1af4);

        assert!(bus.ecam_write(ecam + 0x10, &0xffff_ffffu32.to_le_bytes()));
        let mut bar_sz = [0u8; 4];
        assert!(bus.ecam_read(ecam + 0x10, &mut bar_sz));
        assert_eq!(u32::from_le_bytes(bar_sz), 0xffff_0004);
    }

    #[test]
    fn pci_function_protects_readonly_header_fields() {
        let mut func = PciFunction::new(0, 1, 0, 0x1af4, 0x1044);
        func.set_class(0x00, 0xff, 0x00, 0x01);
        func.set_header_type(0x00);
        func.set_subsystem(0x1af4, 0x0044);
        func.set_interrupt(11, 1);
        let cap_off = func.add_capability(&[0x09, 0x00, 0x04, 0x01]);

        let orig_id = func.read_u32(0x00);
        let orig_cls = func.read_u32(0x08);
        let orig_sub = func.read_u32(0x2c);
        let orig_cap = func.read_u32(0x34);

        // Attempt to overwrite read-only fields.
        for off in [0x00, 0x08, 0x28, 0x2c, 0x30, 0x34, 0x38] {
            func.write_u32(off, 0xdead_beef);
        }
        assert_eq!(func.read_u32(0x00), orig_id);
        assert_eq!(func.read_u32(0x08), orig_cls);
        assert_eq!(func.read_u32(0x2c), orig_sub);
        assert_eq!(func.read_u32(0x34), orig_cap);
        assert_eq!(func.read_u32(0x34) & 0xff, u32::from(cap_off));

        // Header type (byte 0x0e) stays 0, Interrupt Pin (byte 0x3d) stays 1.
        func.write_u32(0x0c, 0xffff_ffff);
        assert_eq!((func.read_u32(0x0c) >> 16) & 0xff, 0x00);
        func.write_u32(0x3c, 0xffff_ff22);
        assert_eq!(func.read_u32(0x3c) & 0xff, 0x22);
        assert_eq!((func.read_u32(0x3c) >> 8) & 0xff, 0x01);

        // Command register masks reserved bits while preserving Status Capabilities bit.
        func.write_u32(0x04, 0xffff_ffff);
        assert_eq!(func.read_u32(0x04) & 0xffff, 0x0547);
        assert_ne!(func.read_u32(0x04) & (0x0010 << 16), 0);
    }
}
