//! Immutable x86_64 Q35/OVMF machine address-space and topology layout.
//!
//! Single source of truth for guest RAM splits, PCIe ECAM & MMIO apertures,
//! firmware/pflash placement, ACPI PM ports, IRQ assignments, and CPUID topology.
//! Every platform subsystem (`memory`, `pci`, `acpi`, `kvm`, `firmware`, `boot`,
//! `machine`) derives its constants from [`MachineLayout`] so firmware tables,
//! KVM slots, and PCI apertures cannot silently diverge.

/// Start of the 32-bit PCI MMIO hole (2 GiB).
pub const PCI_MMIO_HOLE_START: u64 = 0x8000_0000;
/// PCIe ECAM configuration space base (256 MiB window at 3.5 GiB).
pub const PCIE_ECAM_BASE: u64 = 0xe000_0000;
pub const PCIE_ECAM_SIZE: u64 = 0x1000_0000;
/// Start of high guest RAM above the 32-bit MMIO hole (4 GiB).
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;
/// Size of the 64-bit high PCI MMIO aperture (16 GiB, covers Venus GPU BAR4).
pub const HIGH_PCI_MMIO_SIZE: u64 = 16 * 1024 * 1024 * 1024;
/// Top of 32-bit address space where OVMF code/vars pflash is mapped downward.
pub const FIRMWARE_TOP_GPA: u64 = HIGH_RAM_START;

/// Q35 ICH9 ACPI PM I/O base and registers.
pub const ACPI_PM_IO_BASE: u16 = 0x0600;
pub const ACPI_PM_TIMER_PORT: u16 = ACPI_PM_IO_BASE + 0x08;
pub const ACPI_SMI_EN_PORT: u16 = ACPI_PM_IO_BASE + 0x30;
pub const ACPI_SMI_STS_PORT: u16 = ACPI_PM_IO_BASE + 0x34;
/// Q35 reset control register port and cold-reset value.
pub const PCI_RESET_PORT: u16 = 0x0cf9;
pub const PCI_RESET_VALUE: u8 = 0x06;

/// KVM internal TSS and identity-map pages below the 4 GiB firmware region.
pub const KVM_TSS_ADDR: u64 = 0xfffb_d000;
pub const KVM_IDENTITY_MAP_ADDR: u64 = 0xfffb_c000;

/// First dynamic MSI/MSI-X GSI above the 24 IOAPIC pins.
pub const FIRST_MSI_GSI: u32 = 24;
/// KVM address space 1 used for x86 SMM (SMRAM / TSEG).
pub const KVM_SMM_ADDRESS_SPACE: u32 = 1;

/// Immutable computed layout for a single VM instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineLayout {
    pub vcpus: u32,
    pub total_ram_bytes: u64,
    pub low_ram_size: u64,
    pub high_ram_start: u64,
    pub high_ram_size: u64,
    pub low_pci_mmio_start: u64,
    pub low_pci_mmio_end: u64,
    pub ecam_base: u64,
    pub ecam_size: u64,
    pub high_pci_mmio_start: u64,
    pub high_pci_mmio_size: u64,
}

impl MachineLayout {
    /// Computes the canonical Q35 x86_64 layout for `vcpus` and `total_ram_bytes`.
    pub const fn new(vcpus: u32, total_ram_bytes: u64) -> Self {
        let low_ram_size = if total_ram_bytes > PCI_MMIO_HOLE_START {
            PCI_MMIO_HOLE_START
        } else {
            total_ram_bytes
        };
        let high_ram_size = total_ram_bytes.saturating_sub(low_ram_size);
        let high_ram_end = HIGH_RAM_START + high_ram_size;
        // Align 64-bit PCI MMIO aperture to 4 GiB above high RAM (matches OVMF/ACPI).
        const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
        let high_pci_mmio_start = (high_ram_end + (FOUR_GIB - 1)) & !(FOUR_GIB - 1);
        Self {
            vcpus,
            total_ram_bytes,
            low_ram_size,
            high_ram_start: HIGH_RAM_START,
            high_ram_size,
            low_pci_mmio_start: PCI_MMIO_HOLE_START,
            low_pci_mmio_end: PCIE_ECAM_BASE - 1,
            ecam_base: PCIE_ECAM_BASE,
            ecam_size: PCIE_ECAM_SIZE,
            high_pci_mmio_start,
            high_pci_mmio_size: HIGH_PCI_MMIO_SIZE,
        }
    }

    /// End address (exclusive) of high guest RAM (`HIGH_RAM_START` if no high RAM).
    pub const fn high_ram_end(&self) -> u64 {
        self.high_ram_start + self.high_ram_size
    }

    /// End address (inclusive) of the 64-bit PCI MMIO aperture.
    pub const fn high_pci_mmio_end_inclusive(&self) -> u64 {
        self.high_pci_mmio_start + self.high_pci_mmio_size - 1
    }

    /// Returns `(smt_shift, core_shift)` for x86 CPUID topology leaves `0x0B`/`0x1F`
    /// assuming 1 thread per core and `vcpus` cores per package.
    pub const fn cpuid_topology_shifts(vcpus: u32) -> (u32, u32) {
        let logical = if vcpus == 0 { 1 } else { vcpus };
        let core_shift = if logical <= 1 {
            0
        } else {
            32 - (logical - 1).leading_zeros()
        };
        (0, core_shift)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_apertures_are_non_overlapping() {
        for ram_mib in [256u64, 2048, 4096, 8192] {
            let layout = MachineLayout::new(4, ram_mib << 20);
            assert!(layout.low_ram_size <= layout.low_pci_mmio_start);
            assert!(layout.low_pci_mmio_end < layout.ecam_base);
            assert!(layout.ecam_base + layout.ecam_size <= HIGH_RAM_START);
            assert!(layout.high_ram_end() <= layout.high_pci_mmio_start);
            assert_eq!(layout.high_pci_mmio_start % (1 << 30), 0);
        }
    }

    #[test]
    fn cpuid_topology_shifts_cover_vcpu_count() {
        assert_eq!(MachineLayout::cpuid_topology_shifts(1), (0, 0));
        assert_eq!(MachineLayout::cpuid_topology_shifts(2), (0, 1));
        assert_eq!(MachineLayout::cpuid_topology_shifts(4), (0, 2));
        assert_eq!(MachineLayout::cpuid_topology_shifts(5), (0, 3));
        assert_eq!(MachineLayout::cpuid_topology_shifts(8), (0, 3));
    }
}
