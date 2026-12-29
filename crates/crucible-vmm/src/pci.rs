use std::sync::Arc;

use crate::error::Result;
use crate::kvm::{IrqRouter, SmmController};
use crate::memory::GuestMemory;
use crate::virtio::VirtioDevice;
use crate::virtio::pci::{VIRTIO_PCI_BAR_SIZE, VirtioPciDevice};
use crate::virtio::vhost::VhostBackend;

/// PCIe ECAM base address (256 MiB window: `0xE000_0000..0xF000_0000`, matching Q35 / OVMF).
pub const PCIE_ECAM_BASE: u64 = 0xe000_0000;
pub const PCIE_ECAM_SIZE: u64 = 0x1000_0000;

/// Base guest physical address for 32-bit PCI MMIO BARs (inside the 1.5 GiB window `0x8000_0000..0xE000_0000`).
pub const PCI_MMIO_BAR_BASE: u64 = 0x8000_0000;

/// Standard x86 PCI configuration mechanism #1 I/O ports.
pub const PCI_CONFIG_ADDRESS_PORT: u16 = 0xcf8;
pub const PCI_CONFIG_DATA_PORT: u16 = 0xcfc;

/// ACPI PM I/O base exposed via the minimal LPC bridge (`00:1f.0` PMBASE).
pub const ACPI_PM_IO_BASE: u16 = 0x0600;
pub const ACPI_PM1A_CNT_PORT: u16 = ACPI_PM_IO_BASE + 0x04;
pub const ACPI_PM_TIMER_PORT: u16 = ACPI_PM_IO_BASE + 0x08;
pub const ACPI_SMI_EN_PORT: u16 = ACPI_PM_IO_BASE + 0x30;
pub const ACPI_SMI_STS_PORT: u16 = ACPI_PM_IO_BASE + 0x34;

// Q35 MCH (`00:00.0`) SMRAM / TSEG register offsets and bits.
const MCH_EXT_TSEG_MBYTES: usize = 0x50;
const MCH_SMRAM_DWORD: usize = 0x9c; // byte 1 = SMRAMC (0x9D), byte 2 = ESMRAMC (0x9E)
const SMRAMC_G_SMRAME: u8 = 1 << 3;
const SMRAMC_D_LCK: u8 = 1 << 4;
const SMRAMC_D_OPEN: u8 = 1 << 6;
const SMRAMC_C_BASE_SEG: u8 = 0x02;
const ESMRAMC_T_EN: u8 = 1 << 0;
const ESMRAMC_TSEG_SZ_MASK: u8 = 0x06;
const ESMRAMC_DEFAULT: u8 = 0x38; // SM_CACHE | SM_L1 | SM_L2 (read-only 1 on Intel Q35)

// ICH9 LPC (`00:1f.0`) GEN_PMCON_1 offset and SMI_LOCK bit (bit 4 = 0x10).
const ICH9_LPC_GEN_PMCON_1: usize = 0xa0;
const ICH9_LPC_SMI_LOCK: u16 = 1 << 4;

/// Q35 MCH Host Bridge (`00:00.0`, `8086:29c0`) with PCIEXBAR and optional SMM/TSEG registers.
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
        // PCIEXBAR (0x60): base address + enable bit (bit 0)
        func.write_u32_raw(0x60, (PCIE_ECAM_BASE as u32) | 0x01);
        // Reset values on Intel Q35 MCH: SMRAMC (0x9D) = C_BASE_SEG (0x02),
        // ESMRAMC (0x9E) = SM_CACHE | SM_L1 | SM_L2 (0x38).
        let smramc = SMRAMC_C_BASE_SEG;
        let esmramc = ESMRAMC_DEFAULT;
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
            2 => 8 * 1024 * 1024,
            3 => {
                let mb = u64::from(self.ext_tseg_mbytes);
                if (1..=64).contains(&mb) {
                    mb * 1024 * 1024
                } else {
                    8 * 1024 * 1024
                }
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
            let cur = self.func.read_u32(aligned);
            return (cur & 0xffff_0000) | u32::from(self.ext_tseg_mbytes);
        }
        if aligned == MCH_SMRAM_DWORD {
            let mut bytes = self.func.read_u32(aligned).to_le_bytes();
            bytes[1] = self.smramc;
            bytes[2] = self.esmramc;
            return u32::from_le_bytes(bytes);
        }
        self.func.read_u32(aligned)
    }

    fn config_write(&mut self, offset: usize, val: u32) {
        let aligned = offset & !3;
        if aligned == MCH_EXT_TSEG_MBYTES {
            if self.smm.is_some() && !self.is_locked() {
                let req = (val & 0xffff) as u16;
                // OVMF probes extended TSEG support by writing 0xFFFF (`EXT_TSEG_MBYTES_QUERY`)
                // and reading back the max supported MiB (< 0xFFFF).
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
            let mut new_smramc = bytes[1];
            let mut new_esmramc = bytes[2];
            if self.is_locked() {
                // Once D_LCK is set, SMRAMC and ESMRAMC TSEG bits are immutable until reset.
                new_smramc = self.smramc;
                new_esmramc = self.esmramc;
            } else {
                // Preserve C_BASE_SEG = 0b010; setting D_LCK automatically clears D_OPEN.
                new_smramc = (new_smramc & !0x07) | SMRAMC_C_BASE_SEG;
                if (new_smramc & SMRAMC_D_LCK) != 0 {
                    new_smramc &= !SMRAMC_D_OPEN;
                }
                // Preserve read-only Q35 ESMRAMC cache bits (0x38).
                new_esmramc = (new_esmramc & !ESMRAMC_DEFAULT) | ESMRAMC_DEFAULT;
            }
            self.smramc = new_smramc;
            self.esmramc = new_esmramc;
            let mut stored = val.to_le_bytes();
            stored[1] = self.smramc;
            stored[2] = self.esmramc;
            self.func.write_u32_raw(aligned, u32::from_le_bytes(stored));

            if let Some(smm) = &self.smm {
                // On Intel Q35 MCH, TSEG is hidden from non-SMM (AS 0) iff BOTH
                // SMRAMC.G_SMRAME (bit 3) AND ESMRAMC.T_EN (bit 0) are set.
                // OVMF SmmAccess.Open() clears ESMRAMC.T_EN to expose TSEG to DXE,
                // and SmmAccess.Close() sets ESMRAMC.T_EN to hide it again.
                let tseg_closed =
                    (self.esmramc & ESMRAMC_T_EN) != 0 && (self.smramc & SMRAMC_G_SMRAME) != 0;
                if let Err(err) = smm.update_tseg(self.tseg_size_bytes(), !tseg_closed) {
                    eprintln!("[crucible-vmm] fatal: SMM TSEG protection update failed: {err}");
                }
            }
            return;
        }
        self.func.write_u32(aligned, val);
    }
}

/// ICH9 LPC Bridge (`00:1f.0`, `8086:2918`) with ACPI `PMBASE` and `GEN_PMCON_1.SMI_LOCK`.
struct Ich9LpcBridge {
    func: PciFunction,
    smm: Option<Arc<SmmController>>,
}

impl Ich9LpcBridge {
    fn new(smm: Option<Arc<SmmController>>) -> Self {
        let mut func = PciFunction::new(0, 0x1f, 0, 0x8086, 0x2918);
        func.set_class(0x06, 0x01, 0x00, 0x02); // ISA/LPC bridge
        func.set_header_type(0x80); // Multi-function
        // PMBASE (0x40): ACPI PM I/O base | I/O space bit (bit 0)
        func.write_u32_raw(0x40, u32::from(ACPI_PM_IO_BASE) | 0x01);
        // ACPI_CNTL (0x44): bit 7 enables ACPI I/O space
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
            // SMI_LOCK (bit 4) is write-once until reset.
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

/// Generic PCIe endpoint trait implemented by host/LPC bridges, VirtIO 1.1+ devices,
/// and future non-VirtIO PCIe controllers (NVMe 1.4, USB 3.0 xHCI for Windows 11).
pub trait PciEndpoint: Send {
    /// Returns `(bus, device, function)` address on the PCIe topology.
    fn bdf(&self) -> (u8, u8, u8);

    /// Reads a 32-bit aligned dword from this function's 4 KiB PCIe config space.
    fn config_read(&self, offset: usize) -> u32;

    /// Writes a 32-bit aligned dword into this function's 4 KiB PCIe config space.
    fn config_write(&mut self, offset: usize, val: u32);

    /// Handles an MMIO read if `addr` falls within one of this endpoint's active BARs.
    fn mmio_read(&mut self, _addr: u64, _data: &mut [u8]) -> bool {
        false
    }

    /// Handles an MMIO write if `addr` falls within one of this endpoint's active BARs.
    fn mmio_write(
        &mut self,
        _addr: u64,
        _data: &[u8],
        _mem: &Arc<GuestMemory>,
        _irqs: Option<&Arc<IrqRouter>>,
    ) -> Result<bool> {
        Ok(false)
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
        self.config[0x08] = revision;
        self.config[0x09] = prog_if;
        self.config[0x0a] = subclass;
        self.config[0x0b] = class;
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

    /// Appends a PCI capability to the linked capability list starting at `0x40`.
    /// Returns the config-space offset where the capability was placed.
    pub fn add_capability(&mut self, cap: &[u8]) -> u8 {
        let offset = self.next_cap_offset;
        let off = usize::from(offset);
        assert!(cap.len() >= 2 && off + cap.len() <= 256);

        // Set Status bit 4 (Capabilities List present).
        self.config[0x06] |= 0x10;
        if self.last_cap_offset == 0 {
            self.config[0x34] = offset;
        } else {
            self.config[usize::from(self.last_cap_offset) + 1] = offset;
        }

        self.config[off..off + cap.len()].copy_from_slice(cap);
        self.config[off + 1] = 0; // Next pointer = end of list

        self.last_cap_offset = offset;
        let aligned_len = (cap.len() + 3) & !3;
        self.next_cap_offset = offset.saturating_add(aligned_len as u8);
        offset
    }

    pub fn write_u32_raw(&mut self, offset: usize, val: u32) {
        if offset + 4 <= self.config.len() {
            self.config[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
        }
    }

    pub fn set_bar(&mut self, idx: usize, addr: u32, size: u32, is_io: bool) {
        if idx >= 6 {
            return;
        }
        let reg = 0x10 + idx * 4;
        let flags = if is_io { 0x1 } else { 0x0 };
        self.write_u32_raw(reg, (addr & !0xf) | flags);
        self.bars[idx] = BarInfo {
            size: u64::from(size),
            is_high_half: false,
        };
    }

    /// Configures a 64-bit MMIO BAR spanning `idx` (low) and `idx + 1` (high).
    pub fn set_bar64(&mut self, idx: usize, addr: u64, size: u64) {
        self.set_bar64_with_flags(idx, addr, size, false);
    }

    /// Configures a 64-bit prefetchable MMIO BAR spanning `idx` (low) and `idx + 1` (high),
    /// required by PCIe/Linux for large host-visible shared memory apertures (`virtio-gpu` BAR2).
    pub fn set_bar64_prefetchable(&mut self, idx: usize, addr: u64, size: u64) {
        self.set_bar64_with_flags(idx, addr, size, true);
    }

    fn set_bar64_with_flags(&mut self, idx: usize, addr: u64, size: u64, prefetchable: bool) {
        if idx >= 5 {
            return;
        }
        let reg_lo = 0x10 + idx * 4;
        let reg_hi = 0x10 + (idx + 1) * 4;
        // Type = 0b10 (64-bit memory BAR -> 0x04), bit 3 = prefetchable (0x08).
        let flags = if prefetchable { 0x0c } else { 0x04 };
        self.write_u32_raw(reg_lo, ((addr as u32) & !0xf) | flags);
        self.write_u32_raw(reg_hi, (addr >> 32) as u32);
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
        let enabled = (ctrl & (1 << 15)) != 0;
        let func_masked = (ctrl & (1 << 14)) != 0;
        (enabled, func_masked)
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
        if aligned + 4 > self.config.len() {
            return;
        }
        // Vendor/Device ID (0x00) and Class/Rev (0x08) are read-only.
        if aligned == 0x00 || aligned == 0x08 {
            return;
        }
        // Command (low 16) is writable; Status (high 16) keeps Capabilities List bit read-only.
        if aligned == 0x04 {
            let cur_status = u16::from_le_bytes([self.config[0x06], self.config[0x07]]);
            let new_cmd = (val & 0xffff) as u16;
            self.config[0x04..0x06].copy_from_slice(&new_cmd.to_le_bytes());
            self.config[0x06..0x08].copy_from_slice(&cur_status.to_le_bytes());
            return;
        }
        // BAR sizing probe (writing 0xFFFF_FFFF returns ~(size - 1)).
        if (0x10..0x28).contains(&aligned) {
            let idx = (aligned - 0x10) / 4;
            let bar = self.bars[idx];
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
                return;
            }
            let flags = u32::from(self.config[aligned] & 0x0f);
            let mask_lo = (mask64 as u32) & !0x0f;
            let masked = if val == 0xffff_ffff {
                mask_lo | flags
            } else {
                (val & mask_lo) | flags
            };
            self.write_u32_raw(aligned, masked);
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

/// Modern PCIe Root Complex supporting `0xCF8`/`0xCFC`, MMIO ECAM (`0xE000_0000`),
/// and arbitrary `PciEndpoint` devices (VirtIO 1.1+, future NVMe/xHCI).
pub struct PciBus {
    config_address: u32,
    endpoints: Vec<Box<dyn PciEndpoint>>,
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
    /// Creates a minimal modern Q35 PCIe topology for UEFI (OVMF) without legacy ISA/IDE bloat:
    /// - `00:00.0` Intel Q35 MCH Host Bridge (`8086:29c0`) with PCIEXBAR pointing to `PCIE_ECAM_BASE`
    /// - `00:1f.0` Intel ICH9 LPC Bridge (`8086:2918`) with ACPI `PMBASE = 0x0600`
    pub fn new_q35_modern() -> Self {
        Self::new_q35_modern_with_smm(None)
    }

    /// Creates a Q35 PCIe topology with optional SMM/TSEG controller wired to MCH & ICH9 LPC.
    pub fn new_q35_modern_with_smm(smm: Option<Arc<SmmController>>) -> Self {
        let host_bridge = Q35HostBridge::new(smm.clone());
        let lpc_bridge = Ich9LpcBridge::new(smm);

        Self {
            config_address: 0,
            endpoints: vec![Box::new(host_bridge), Box::new(lpc_bridge)],
            next_slot: 1,
            next_bar_addr: PCI_MMIO_BAR_BASE,
            next_irq: 10,
        }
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

    pub fn add_endpoint(&mut self, endpoint: Box<dyn PciEndpoint>) {
        self.endpoints.push(endpoint);
    }

    /// Attaches a `VhostBackend` onto the PCIe root bus using the unified VirtIO 1.2 transport.
    /// Returns the assigned `(slot, irq)`.
    pub fn add_vhost_device(&mut self, backend: VhostBackend) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        let endpoint = VirtioPciDevice::new_vhost(slot, bar_base, irq, backend);
        self.endpoints.push(Box::new(endpoint));
        (slot, irq)
    }

    /// Attaches a `VirtioDevice` onto the PCIe root bus using modern VirtIO 1.1+ transport.
    /// Returns the assigned `(slot, irq)`.
    pub fn add_virtio_device(
        &mut self,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
    ) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        let endpoint = VirtioPciDevice::new(slot, bar_base, irq, class, subclass, device);
        self.endpoints.push(Box::new(endpoint));
        (slot, irq)
    }

    /// Attaches a `VirtioDevice` with an additional 64-bit prefetchable PCIe Shared Memory
    /// BAR (`bar_idx = 2`, `VIRTIO_PCI_CAP_SHARED_MEMORY_CFG`, `shmid = 1` =
    /// `VIRTIO_GPU_SHM_ID_HOST_VISIBLE`) for host-visible `RESOURCE_BLOB` mappings (Vulkan Venus / Virgl).
    pub fn add_virtio_device_with_shm(
        &mut self,
        class: u8,
        subclass: u8,
        device: Box<dyn VirtioDevice>,
        shm_base_gpa: u64,
        shm_size: u64,
        shm_gpa_tracker: Arc<std::sync::atomic::AtomicU64>,
    ) -> (u8, u32) {
        let (slot, bar_base, irq) = self.alloc_slot_bar_irq();
        let endpoint = VirtioPciDevice::new(slot, bar_base, irq, class, subclass, device)
            .with_shm_bar(2, 1, shm_base_gpa, shm_size, shm_gpa_tracker);
        self.endpoints.push(Box::new(endpoint));
        (slot, irq)
    }

    fn find(&self, bus: u8, dev: u8, func: u8) -> Option<&dyn PciEndpoint> {
        self.endpoints
            .iter()
            .find(|e| e.bdf() == (bus, dev, func))
            .map(AsRef::as_ref)
    }

    fn find_mut(&mut self, bus: u8, dev: u8, func: u8) -> Option<&mut Box<dyn PciEndpoint>> {
        self.endpoints
            .iter_mut()
            .find(|e| e.bdf() == (bus, dev, func))
    }

    pub fn io_read(&self, port: u16, data: &mut [u8]) -> bool {
        if port == PCI_CONFIG_ADDRESS_PORT {
            let bytes = self.config_address.to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&bytes[..n]);
            return true;
        }
        if (PCI_CONFIG_DATA_PORT..PCI_CONFIG_DATA_PORT + 4).contains(&port) {
            if (self.config_address & 0x8000_0000) == 0 {
                data.fill(0xff);
                return true;
            }
            let bus = ((self.config_address >> 16) & 0xff) as u8;
            let dev = ((self.config_address >> 11) & 0x1f) as u8;
            let func = ((self.config_address >> 8) & 0x07) as u8;
            let reg = (self.config_address & 0xfc) as usize;
            let byte_off = usize::from(port - PCI_CONFIG_DATA_PORT);
            let val = self
                .find(bus, dev, func)
                .map_or(0xffff_ffff, |f| f.config_read(reg));
            let bytes = val.to_le_bytes();
            for (i, slot) in data.iter_mut().enumerate() {
                *slot = bytes.get(byte_off + i).copied().unwrap_or(0xff);
            }
            return true;
        }
        false
    }

    pub fn io_write(&mut self, port: u16, data: &[u8]) -> bool {
        if port == PCI_CONFIG_ADDRESS_PORT {
            let mut bytes = self.config_address.to_le_bytes();
            let n = data.len().min(4);
            bytes[..n].copy_from_slice(&data[..n]);
            self.config_address = u32::from_le_bytes(bytes);
            return true;
        }
        if (PCI_CONFIG_DATA_PORT..PCI_CONFIG_DATA_PORT + 4).contains(&port) {
            if (self.config_address & 0x8000_0000) == 0 {
                return true;
            }
            let bus = ((self.config_address >> 16) & 0xff) as u8;
            let dev = ((self.config_address >> 11) & 0x1f) as u8;
            let func = ((self.config_address >> 8) & 0x07) as u8;
            let reg = (self.config_address & 0xfc) as usize;
            let byte_off = usize::from(port - PCI_CONFIG_DATA_PORT);
            if let Some(f) = self.find_mut(bus, dev, func) {
                let mut bytes = f.config_read(reg).to_le_bytes();
                for (i, &b) in data.iter().enumerate() {
                    if let Some(dst) = bytes.get_mut(byte_off + i) {
                        *dst = b;
                    }
                }
                f.config_write(reg, u32::from_le_bytes(bytes));
            }
            return true;
        }
        false
    }

    /// Handles MMIO reads inside the PCIe ECAM window (`PCIE_ECAM_BASE..+PCIE_ECAM_SIZE`).
    pub fn ecam_read(&self, addr: u64, data: &mut [u8]) -> bool {
        if !(PCIE_ECAM_BASE..PCIE_ECAM_BASE + PCIE_ECAM_SIZE).contains(&addr) {
            return false;
        }
        let rel = addr - PCIE_ECAM_BASE;
        let bus = ((rel >> 20) & 0xff) as u8;
        let dev = ((rel >> 15) & 0x1f) as u8;
        let func = ((rel >> 12) & 0x07) as u8;
        let reg = (rel & 0xfff) as usize;
        let byte_off = reg & 3;
        let val = self
            .find(bus, dev, func)
            .map_or(0xffff_ffff, |f| f.config_read(reg & !3));
        let bytes = val.to_le_bytes();
        for (i, slot) in data.iter_mut().enumerate() {
            *slot = bytes.get(byte_off + i).copied().unwrap_or(0xff);
        }
        true
    }

    /// Handles MMIO writes inside the PCIe ECAM window.
    pub fn ecam_write(&mut self, addr: u64, data: &[u8]) -> bool {
        if !(PCIE_ECAM_BASE..PCIE_ECAM_BASE + PCIE_ECAM_SIZE).contains(&addr) {
            return false;
        }
        let rel = addr - PCIE_ECAM_BASE;
        let bus = ((rel >> 20) & 0xff) as u8;
        let dev = ((rel >> 15) & 0x1f) as u8;
        let func = ((rel >> 12) & 0x07) as u8;
        let reg = (rel & 0xfff) as usize;
        let byte_off = reg & 3;
        if let Some(f) = self.find_mut(bus, dev, func) {
            let mut bytes = f.config_read(reg & !3).to_le_bytes();
            for (i, &b) in data.iter().enumerate() {
                if let Some(dst) = bytes.get_mut(byte_off + i) {
                    *dst = b;
                }
            }
            f.config_write(reg & !3, u32::from_le_bytes(bytes));
        }
        true
    }

    /// Dispatches an MMIO read against all registered PCIe endpoints.
    pub fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> bool {
        for ep in &mut self.endpoints {
            if ep.mmio_read(addr, data) {
                return true;
            }
        }
        false
    }

    /// Dispatches an MMIO write against all registered PCIe endpoints.
    pub fn mmio_write(
        &mut self,
        addr: u64,
        data: &[u8],
        mem: &Arc<GuestMemory>,
        irqs: Option<&Arc<IrqRouter>>,
    ) -> Result<bool> {
        for ep in &mut self.endpoints {
            if ep.mmio_write(addr, data, mem, irqs)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::VirtioRng;

    #[test]
    fn q35_host_bridge_and_ecam_report_expected_ids() {
        let mut bus = PciBus::new_q35_modern();
        // Read 00:00.0 vendor/device via 0xCF8/0xCFC
        bus.io_write(PCI_CONFIG_ADDRESS_PORT, &0x8000_0000u32.to_le_bytes());
        let mut id = [0u8; 4];
        assert!(bus.io_read(PCI_CONFIG_DATA_PORT, &mut id));
        assert_eq!(u32::from_le_bytes(id), 0x29c0_8086);

        // Read 00:1f.0 via ECAM MMIO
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
        assert_eq!(u32::from_le_bytes(id), 0x1044_1af4); // VirtIO 1.0+ RNG

        // Probe BAR0 size (64 KiB -> 0xFFFF_0004)
        assert!(bus.ecam_write(ecam + 0x10, &0xffff_ffffu32.to_le_bytes()));
        let mut bar_sz = [0u8; 4];
        assert!(bus.ecam_read(ecam + 0x10, &mut bar_sz));
        assert_eq!(u32::from_le_bytes(bar_sz), 0xffff_0004);
    }
}
