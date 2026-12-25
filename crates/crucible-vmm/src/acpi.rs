use crate::pci::PCIE_ECAM_BASE;

/// Computes the standard ACPI 8-bit wrapping checksum (sum of all bytes == 0 mod 256).
pub fn acpi_checksum(table: &[u8]) -> u8 {
    let sum = table.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn build_sdt_header(sig: &[u8; 4], len: u32, revision: u8) -> Vec<u8> {
    let mut buf = vec![0u8; len as usize];
    buf[0..4].copy_from_slice(sig);
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[8] = revision;
    // OEM ID "CRUCBL"
    buf[10..16].copy_from_slice(b"CRUCBL");
    // OEM Table ID "CRUCVMM "
    buf[16..24].copy_from_slice(b"CRUCVMM ");
    // OEM Revision = 1
    buf[24..28].copy_from_slice(&1u32.to_le_bytes());
    // Creator ID "CRUC"
    buf[28..32].copy_from_slice(b"CRUC");
    // Creator Revision = 1
    buf[32..36].copy_from_slice(&1u32.to_le_bytes());
    buf
}

fn finalize_sdt(mut table: Vec<u8>) -> Vec<u8> {
    table[9] = 0;
    let csum = acpi_checksum(&table);
    table[9] = csum;
    table
}

/// Builds an ACPI MCFG table describing the PCIe ECAM window at `PCIE_ECAM_BASE`.
pub fn build_mcfg() -> Vec<u8> {
    let mut table = build_sdt_header(b"MCFG", 60, 1);
    // 8 reserved bytes at 36..44, followed by one 16-byte allocation entry at 44..60:
    table[44..52].copy_from_slice(&PCIE_ECAM_BASE.to_le_bytes());
    table[52..54].copy_from_slice(&0u16.to_le_bytes()); // Segment group 0
    table[54] = 0; // Start PCI bus
    table[55] = 255; // End PCI bus
    finalize_sdt(table)
}

/// Builds an ACPI MADT (APIC) table for `num_vcpus` local APICs + 1 IOAPIC (`0xFEC0_0000`).
pub fn build_madt(num_vcpus: u8) -> Vec<u8> {
    let lapic_count = usize::from(num_vcpus.max(1));
    let total_len = 44 + lapic_count * 8 + 12;
    let mut table = build_sdt_header(b"APIC", total_len as u32, 3);
    // Local APIC address = 0xFEE0_0000, flags = PCAT_COMPAT (1)
    table[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    table[40..44].copy_from_slice(&1u32.to_le_bytes());

    let mut off = 44;
    for cpu_id in 0..num_vcpus.max(1) {
        // Type 0: Processor Local APIC (len = 8)
        table[off] = 0;
        table[off + 1] = 8;
        table[off + 2] = cpu_id; // ACPI Processor UID
        table[off + 3] = cpu_id; // APIC ID
        table[off + 4..off + 8].copy_from_slice(&1u32.to_le_bytes()); // Enabled
        off += 8;
    }

    // Type 1: I/O APIC (len = 12)
    table[off] = 1;
    table[off + 1] = 12;
    table[off + 2] = 0; // IOAPIC ID
    table[off + 3] = 0;
    table[off + 4..off + 8].copy_from_slice(&0xfec0_0000u32.to_le_bytes());
    table[off + 8..off + 12].copy_from_slice(&0u32.to_le_bytes()); // GSI base 0

    finalize_sdt(table)
}

/// Builds an ACPI 2.0 RSDP pointing to an XSDT at `xsdt_addr`.
pub fn build_rsdp(xsdt_addr: u64) -> Vec<u8> {
    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"CRUCBL");
    rsdp[15] = 2; // ACPI 2.0+
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes()); // Length
    rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    rsdp[8] = acpi_checksum(&rsdp[..20]);
    rsdp[32] = acpi_checksum(&rsdp);
    rsdp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_have_valid_checksums() {
        let mcfg = build_mcfg();
        assert_eq!(acpi_checksum(&mcfg), 0);
        assert_eq!(&mcfg[0..4], b"MCFG");

        let madt = build_madt(4);
        assert_eq!(acpi_checksum(&madt), 0);
        assert_eq!(&madt[0..4], b"APIC");

        let rsdp = build_rsdp(0x000e_0100);
        assert_eq!(acpi_checksum(&rsdp[..20]), 0);
        assert_eq!(acpi_checksum(&rsdp), 0);
    }
}
