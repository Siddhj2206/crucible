/// PCIe ECAM base address (256 MiB window: bus 0..255, matching Q35 / crosvm conventions).
pub const PCIE_ECAM_BASE: u64 = 0xb000_0000;
pub const PCIE_ECAM_SIZE: u64 = 0x1000_0000;

/// Standard x86 PCI configuration mechanism #1 I/O ports.
pub const PCI_CONFIG_ADDRESS_PORT: u16 = 0xcf8;
pub const PCI_CONFIG_DATA_PORT: u16 = 0xcfc;

/// ACPI PM I/O base exposed via the minimal LPC bridge (`00:1f.0` PMBASE).
pub const ACPI_PM_IO_BASE: u16 = 0x0600;
pub const ACPI_PM1A_CNT_PORT: u16 = ACPI_PM_IO_BASE + 0x04;
pub const ACPI_PM_TIMER_PORT: u16 = ACPI_PM_IO_BASE + 0x08;

/// A single PCIe function's 4 KiB configuration space.
pub struct PciFunction {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    config: [u8; 4096],
    /// Writable bitmask for BARs / command register (kept simple for Phase 3).
    bar_sizes: [u32; 6],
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
            bar_sizes: [0; 6],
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
        self.bar_sizes[idx] = size;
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
        // BAR sizing probe (writing 0xFFFF_FFFF returns ~(size - 1)).
        if (0x10..0x28).contains(&aligned) {
            let idx = (aligned - 0x10) / 4;
            let size = self.bar_sizes[idx];
            if size == 0 {
                return;
            }
            let flags = self.config[aligned] & 0x0f;
            let masked = if val == 0xffff_ffff {
                (!(size - 1) & !0x0f) | u32::from(flags)
            } else {
                (val & !(size - 1)) | u32::from(flags)
            };
            self.write_u32_raw(aligned, masked);
            return;
        }
        self.write_u32_raw(aligned, val);
    }
}

/// Modern PCIe Root Complex supporting both `0xCF8`/`0xCFC` and MMIO ECAM (`0xB000_0000`).
pub struct PciBus {
    config_address: u32,
    functions: Vec<PciFunction>,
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
        let mut host_bridge = PciFunction::new(0, 0, 0, 0x8086, 0x29c0);
        host_bridge.set_class(0x06, 0x00, 0x00, 0x00); // Host bridge
        host_bridge.set_subsystem(0x1af4, 0x1100);
        // PCIEXBAR (0x60): base address + enable bit (bit 0)
        host_bridge.write_u32_raw(0x60, (PCIE_ECAM_BASE as u32) | 0x01);

        let mut lpc_bridge = PciFunction::new(0, 0x1f, 0, 0x8086, 0x2918);
        lpc_bridge.set_class(0x06, 0x01, 0x00, 0x02); // ISA/LPC bridge
        lpc_bridge.set_header_type(0x80); // Multi-function
        // PMBASE (0x40): ACPI PM I/O base | I/O space bit (bit 0)
        lpc_bridge.write_u32_raw(0x40, u32::from(ACPI_PM_IO_BASE) | 0x01);
        // ACPI_CNTL (0x44): bit 7 enables ACPI I/O space
        lpc_bridge.write_u32_raw(0x44, 0x80);

        Self {
            config_address: 0,
            functions: vec![host_bridge, lpc_bridge],
        }
    }

    pub fn add_function(&mut self, func: PciFunction) {
        self.functions.push(func);
    }

    /// Creates a VirtIO 1.1+ modern PCIe device function (`vendor = 0x1af4`, `device = 0x1040 + id`).
    pub fn add_virtio_pci_device(
        &mut self,
        slot: u8,
        virtio_device_id: u16,
        class: u8,
        subclass: u8,
    ) {
        let mut func = PciFunction::new(0, slot, 0, 0x1af4, 0x1040 + virtio_device_id);
        func.set_class(class, subclass, 0x00, 0x01);
        func.set_subsystem(0x1af4, 0x0040 + virtio_device_id);
        self.add_function(func);
    }

    fn find(&self, bus: u8, dev: u8, func: u8) -> Option<&PciFunction> {
        self.functions
            .iter()
            .find(|f| f.bus == bus && f.device == dev && f.function == func)
    }

    fn find_mut(&mut self, bus: u8, dev: u8, func: u8) -> Option<&mut PciFunction> {
        self.functions
            .iter_mut()
            .find(|f| f.bus == bus && f.device == dev && f.function == func)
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
                .map_or(0xffff_ffff, |f| f.read_u32(reg));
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
                let mut bytes = f.read_u32(reg).to_le_bytes();
                for (i, &b) in data.iter().enumerate() {
                    if let Some(dst) = bytes.get_mut(byte_off + i) {
                        *dst = b;
                    }
                }
                f.write_u32(reg, u32::from_le_bytes(bytes));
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
            .map_or(0xffff_ffff, |f| f.read_u32(reg & !3));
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
            let mut bytes = f.read_u32(reg & !3).to_le_bytes();
            for (i, &b) in data.iter().enumerate() {
                if let Some(dst) = bytes.get_mut(byte_off + i) {
                    *dst = b;
                }
            }
            f.write_u32(reg & !3, u32::from_le_bytes(bytes));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
