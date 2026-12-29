use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use parking_lot::Mutex;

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
pub const PCI_MMIO_BAR_BASE: u64 = crate::layout::PCI_MMIO_HOLE_START;
pub const PCI_CONFIG_ADDRESS_PORT: u16 = 0xcf8;
pub const PCI_CONFIG_DATA_PORT: u16 = 0xcfc;
pub const ACPI_PM1A_CNT_PORT: u16 = ACPI_PM_IO_BASE + 0x04;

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
            0 => 1 << 20,
            1 => 2 << 20,
            3 if (1..=64).contains(&self.ext_tseg_mbytes) => u64::from(self.ext_tseg_mbytes) << 20,
            _ => 8 << 20,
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
        match aligned {
            MCH_EXT_TSEG_MBYTES => {
                (self.func.read_u32(aligned) & 0xffff_0000) | u32::from(self.ext_tseg_mbytes)
            }
            MCH_SMRAM_DWORD => {
                let mut b = self.func.read_u32(aligned).to_le_bytes();
                (b[1], b[2]) = (self.smramc, self.esmramc);
                u32::from_le_bytes(b)
            }
            _ => self.func.read_u32(aligned),
        }
    }

    fn config_write(&mut self, offset: usize, val: u32) {
        let aligned = offset & !3;
        match aligned {
            MCH_EXT_TSEG_MBYTES => {
                if self.smm.is_some() && !self.is_locked() {
                    let req = (val & 0xffff) as u16;
                    self.ext_tseg_mbytes = if req == 0xffff { 64 } else { req.min(64) };
                }
                let cur = self.func.read_u32(aligned);
                self.func.write_u32_raw(
                    aligned,
                    (cur & 0xffff_0000) | u32::from(self.ext_tseg_mbytes),
                );
            }
            MCH_SMRAM_DWORD => {
                let mut bytes = val.to_le_bytes();
                if !self.is_locked() {
                    let mut smramc = (bytes[1] & !0x07) | SMRAMC_C_BASE_SEG;
                    if (smramc & SMRAMC_D_LCK) != 0 {
                        smramc &= !SMRAMC_D_OPEN;
                    }
                    self.smramc = smramc;
                    self.esmramc = (bytes[2] & !ESMRAMC_DEFAULT) | ESMRAMC_DEFAULT;
                }
                (bytes[1], bytes[2]) = (self.smramc, self.esmramc);
                self.func.write_u32_raw(aligned, u32::from_le_bytes(bytes));
                if let Some(smm) = &self.smm {
                    let closed =
                        (self.esmramc & ESMRAMC_T_EN) != 0 && (self.smramc & SMRAMC_G_SMRAME) != 0;
                    if let Err(err) = smm.update_tseg(self.tseg_size_bytes(), !closed) {
                        eprintln!("[crucible-vmm] fatal: SMM TSEG protection update failed: {err}");
                    }
                }
            }
            _ => self.func.write_u32(aligned, val),
        }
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
            let mut next = val;
            if (self.func.read_u32(aligned) as u16 & ICH9_LPC_SMI_LOCK) != 0 {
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

#[derive(Clone)]
pub struct PciDeviceSnapshot {
    pub bdf: (u8, u8, u8),
    pub config: Box<[u8; 4096]>,
    pub virtio: Option<VirtioTransportSnapshot>,
}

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
        (self.config[0x3c], self.config[0x3d]) = (line, pin);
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
        let link_slot = if self.last_cap_offset == 0 {
            0x34
        } else {
            usize::from(self.last_cap_offset) + 1
        };
        self.config[link_slot] = offset;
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
        self.config
            .get(aligned..aligned + 4)
            .map_or(0xffff_ffff, |s| {
                u32::from_le_bytes([s[0], s[1], s[2], s[3]])
            })
    }

    pub fn write_u32(&mut self, offset: usize, val: u32) {
        let aligned = offset & !3;
        if aligned + 4 > self.config.len()
            || matches!(aligned, 0x00 | 0x08 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38)
        {
            return;
        }
        match aligned {
            0x04 => self.config[0x04..0x06].copy_from_slice(&((val as u16) & 0x0547).to_le_bytes()),
            0x0c => {
                let b = val.to_le_bytes();
                (self.config[0x0c], self.config[0x0d], self.config[0x0f]) = (b[0], b[1], b[3]);
            }
            0x3c => self.config[0x3c] = val as u8,
            0x10..0x28 => {
                let bar = self.bars[(aligned - 0x10) / 4];
                if bar.size == 0 {
                    return;
                }
                let mask64 = !(bar.size - 1);
                let out = if bar.is_high_half {
                    let mh = (mask64 >> 32) as u32;
                    if val == 0xffff_ffff { mh } else { val & mh }
                } else {
                    let flags = u32::from(self.config[aligned] & 0x0f);
                    let ml = (mask64 as u32) & !0x0f;
                    (if val == 0xffff_ffff { ml } else { val & ml }) | flags
                };
                self.write_u32_raw(aligned, out);
            }
            _ => self.write_u32_raw(aligned, val),
        }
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
    bar0_base: Option<Arc<AtomicU64>>,
    bar0_size: u64,
    endpoint: Mutex<Box<dyn PciEndpoint>>,
}

/// Lock-free-routed PCIe Root Complex supporting `0xCF8`/`0xCFC`, ECAM (`0xE000_0000`),
/// and per-endpoint locking.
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
        let (slot, bar_base, irq) = (self.next_slot, self.next_bar_addr, self.next_irq);
        self.next_slot = self.next_slot.saturating_add(1);
        self.next_bar_addr += VIRTIO_PCI_BAR_SIZE;
        self.next_irq = if irq >= 15 { 10 } else { irq + 1 };
        (slot, bar_base, irq)
    }

    fn push_virtio_ep(&mut self, ep: VirtioPciDevice) {
        let tracker = ep.bar0_tracker();
        self.push_endpoint(Box::new(ep), Some(tracker), VIRTIO_PCI_BAR_SIZE);
    }

    pub fn add_vhost_device(&mut self, backend: VhostBackend) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        self.push_virtio_ep(VirtioPciDevice::new_vhost(slot, bar_base, irq, backend));
        (slot, irq)
    }

    pub fn add_virtio_device(
        &mut self,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
    ) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        self.push_virtio_ep(VirtioPciDevice::new(
            slot, bar_base, irq, class, subclass, device,
        ));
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
        self.push_virtio_ep(ep);
        (slot, irq)
    }

    fn find(&self, bdf: (u8, u8, u8)) -> Option<&Mutex<Box<dyn PciEndpoint>>> {
        self.endpoints
            .iter()
            .find(|s| s.bdf == bdf)
            .map(|s| &s.endpoint)
    }

    fn read_cfg(&self, bdf: (u8, u8, u8), reg: usize, byte_off: usize, data: &mut [u8]) {
        let bytes = self
            .find(bdf)
            .map_or(0xffff_ffff, |ep| ep.lock().config_read(reg))
            .to_le_bytes();
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = bytes.get(byte_off + i).copied().unwrap_or(0xff);
        }
    }

    fn write_cfg(&self, bdf: (u8, u8, u8), reg: usize, byte_off: usize, data: &[u8]) {
        if let Some(ep_lock) = self.find(bdf) {
            let mut ep = ep_lock.lock();
            let mut bytes = ep.config_read(reg).to_le_bytes();
            for (i, &b) in data.iter().enumerate() {
                if let Some(dst) = bytes.get_mut(byte_off + i) {
                    *dst = b;
                }
            }
            ep.config_write(reg, u32::from_le_bytes(bytes));
        }
    }

    fn cf8_target(cfg: u32) -> Option<((u8, u8, u8), usize)> {
        ((cfg & 0x8000_0000) != 0).then_some((
            (
                ((cfg >> 16) & 0xff) as u8,
                ((cfg >> 11) & 0x1f) as u8,
                ((cfg >> 8) & 0x07) as u8,
            ),
            (cfg & 0xfc) as usize,
        ))
    }

    fn ecam_target(addr: u64) -> Option<((u8, u8, u8), usize)> {
        (PCIE_ECAM_BASE..PCIE_ECAM_BASE + PCIE_ECAM_SIZE)
            .contains(&addr)
            .then(|| {
                let rel = addr - PCIE_ECAM_BASE;
                (
                    (
                        ((rel >> 20) & 0xff) as u8,
                        ((rel >> 15) & 0x1f) as u8,
                        ((rel >> 12) & 0x07) as u8,
                    ),
                    (rel & 0xfff) as usize,
                )
            })
    }

    pub fn io_read(&self, port: u16, data: &mut [u8]) -> bool {
        if port == PCI_CONFIG_ADDRESS_PORT {
            let bytes = self.config_address.load(Ordering::Acquire).to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&bytes[..n]);
            return true;
        }
        if (PCI_CONFIG_DATA_PORT..PCI_CONFIG_DATA_PORT + 4).contains(&port) {
            match Self::cf8_target(self.config_address.load(Ordering::Acquire)) {
                Some((bdf, reg)) => {
                    self.read_cfg(bdf, reg, usize::from(port - PCI_CONFIG_DATA_PORT), data)
                }
                None => data.fill(0xff),
            }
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
            if let Some((bdf, reg)) = Self::cf8_target(self.config_address.load(Ordering::Acquire))
            {
                self.write_cfg(bdf, reg, usize::from(port - PCI_CONFIG_DATA_PORT), data);
            }
            return true;
        }
        false
    }

    pub fn ecam_read(&self, addr: u64, data: &mut [u8]) -> bool {
        let Some((bdf, reg)) = Self::ecam_target(addr) else {
            return false;
        };
        self.read_cfg(bdf, reg & !3, reg & 3, data);
        true
    }

    pub fn ecam_write(&self, addr: u64, data: &[u8]) -> bool {
        let Some((bdf, reg)) = Self::ecam_target(addr) else {
            return false;
        };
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
        self.find_mmio_slot(addr)
            .is_some_and(|ep| ep.lock().mmio_read(addr, data))
    }

    pub fn mmio_write(
        &self,
        addr: u64,
        data: &[u8],
        mem: &Arc<GuestMemory>,
        irqs: Option<&Arc<IrqRouter>>,
    ) -> Result<bool> {
        self.find_mmio_slot(addr)
            .map_or(Ok(false), |ep| ep.lock().mmio_write(addr, data, mem, irqs))
    }

    pub fn snapshot_blockers(&self) -> Vec<(String, SnapshotSupport)> {
        self.endpoints
            .iter()
            .filter_map(|s| {
                let (name, sup) = s.endpoint.lock().snapshot_support();
                (!sup.is_rewindable()).then_some((name, sup))
            })
            .collect()
    }

    pub fn quiesce_all(&self) {
        self.endpoints
            .iter()
            .for_each(|s| s.endpoint.lock().quiesce());
    }
    pub fn resume_all(&self) {
        self.endpoints
            .iter()
            .for_each(|s| s.endpoint.lock().resume());
    }

    pub fn capture_state(&self) -> (u32, Vec<PciDeviceSnapshot>) {
        (
            self.config_address.load(Ordering::Acquire),
            self.endpoints
                .iter()
                .filter_map(|s| s.endpoint.lock().capture_state())
                .collect(),
        )
    }

    pub fn restore_state(&self, cfg_addr: u32, devices: &[PciDeviceSnapshot]) -> Result<()> {
        self.config_address.store(cfg_addr, Ordering::Release);
        for snap in devices {
            if let Some(ep) = self.find(snap.bdf) {
                ep.lock().restore_state(snap)?;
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

        let mut lpc_id = [0u8; 4];
        assert!(bus.ecam_read(PCIE_ECAM_BASE + (0x1f << 15), &mut lpc_id));
        assert_eq!(u32::from_le_bytes(lpc_id), 0x2918_8086);
    }

    #[test]
    fn virtio_pci_bar64_sizing_and_capabilities_work() {
        let mut bus = PciBus::new_q35_modern();
        let (slot, _) = bus.add_virtio_device(
            0x00,
            0xff,
            Box::new(VirtioRng::new().expect("open urandom")),
        );
        let ecam = PCIE_ECAM_BASE + (u64::from(slot) << 15);
        let mut id = [0u8; 4];
        assert!(bus.ecam_read(ecam, &mut id) && u32::from_le_bytes(id) == 0x1044_1af4);
        assert!(bus.ecam_write(ecam + 0x10, &0xffff_ffffu32.to_le_bytes()));
        let mut bar_sz = [0u8; 4];
        assert!(
            bus.ecam_read(ecam + 0x10, &mut bar_sz) && u32::from_le_bytes(bar_sz) == 0xffff_0004
        );
    }

    #[test]
    fn pci_function_protects_readonly_header_fields() {
        let mut func = PciFunction::new(0, 1, 0, 0x1af4, 0x1044);
        func.set_class(0x00, 0xff, 0x00, 0x01);
        func.set_header_type(0x00);
        func.set_subsystem(0x1af4, 0x0044);
        func.set_interrupt(11, 1);
        let cap_off = func.add_capability(&[0x09, 0x00, 0x04, 0x01]);
        assert_eq!(cap_off, 0x40);
        for off in [0x00, 0x08, 0x2c, 0x34] {
            let before = func.read_u32(off);
            func.write_u32(off, 0xdead_beef);
            assert_eq!(func.read_u32(off), before);
        }
        func.write_u32(0x04, 0xffff_ffff);
        assert_eq!(func.read_u32(0x04) & 0xffff, 0x0547);
        assert_ne!(func.read_u32(0x04) & 0x0010_0000, 0);
        func.write_u32(0x3c, 0xdead_be07);
        assert_eq!(func.read_u32(0x3c) & 0xffff, 0x0107);
    }
}
