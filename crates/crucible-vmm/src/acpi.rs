use crate::pci::{ACPI_PM_TIMER_PORT, ACPI_PM1A_CNT_PORT, PCIE_ECAM_BASE};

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
    buf[10..16].copy_from_slice(b"CRUCBL");
    buf[16..24].copy_from_slice(b"CRUCVMM ");
    buf[24..28].copy_from_slice(&1u32.to_le_bytes());
    buf[28..32].copy_from_slice(b"CRUC");
    buf[32..36].copy_from_slice(&1u32.to_le_bytes());
    buf
}

fn finalize_sdt(mut table: Vec<u8>) -> Vec<u8> {
    table[9] = 0;
    let csum = acpi_checksum(&table);
    table[9] = csum;
    table
}

/// Builds a minimal ACPI DSDT with an `_S5_` sleep package so Linux `poweroff` works cleanly.
pub fn build_dsdt() -> Vec<u8> {
    // Minimal AML: Name(_S5_, Package(4) { 0x05, 0x00, 0x00, 0x00 })
    let aml: &[u8] = &[
        0x08, b'_', b'S', b'5', b'_', // NameOp "_S5_"
        0x12, 0x08, 0x04, // PackageOp, PkgLength=8, NumElements=4
        0x0a, 0x05, // BytePrefix 0x05 (SLP_TYP_A)
        0x00, // ZeroOp (SLP_TYP_B)
        0x00, // ZeroOp (reserved)
        0x00, // ZeroOp (reserved)
    ];
    let mut table = build_sdt_header(b"DSDT", (36 + aml.len()) as u32, 2);
    table[36..].copy_from_slice(aml);
    finalize_sdt(table)
}

/// Builds an ACPI 2.0+ FADT (`FACP`) with PM Timer (`0x608`) and PM1a_CNT (`0x604`).
/// `dsdt_offset` is filled as a relative offset inside `etc/acpi/tables` and patched by OVMF.
pub fn build_fadt(dsdt_offset: u32) -> Vec<u8> {
    let mut table = build_sdt_header(b"FACP", 244, 4);
    // 32-bit DSDT pointer (offset 40)
    table[40..44].copy_from_slice(&dsdt_offset.to_le_bytes());
    // SCI_INT = 9 (offset 46)
    table[46..48].copy_from_slice(&9u16.to_le_bytes());
    // PM1a_CNT_BLK (offset 64)
    table[64..68].copy_from_slice(&u32::from(ACPI_PM1A_CNT_PORT).to_le_bytes());
    // PM_TMR_BLK (offset 76)
    table[76..80].copy_from_slice(&u32::from(ACPI_PM_TIMER_PORT).to_le_bytes());
    // PM1_EVT_LEN = 4 (offset 88), PM1_CNT_LEN = 2 (offset 89), PM_TMR_LEN = 4 (offset 91)
    table[88] = 4;
    table[89] = 2;
    table[91] = 4;
    // Flags (offset 112): WBINVD (0) | PROC_C1 (2) | PWR_BUTTON (4) | SLP_BUTTON (5) | TMR_VAL_EXT (8)
    let flags: u32 = (1 << 0) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 8);
    table[112..116].copy_from_slice(&flags.to_le_bytes());
    // X_DSDT (offset 140)
    table[140..148].copy_from_slice(&u64::from(dsdt_offset).to_le_bytes());
    // X_PM1a_CNT_BLK GAS (offset 172, 12 bytes): SystemIO (1), 16-bit, offset 0, word access (2)
    write_io_gas(&mut table[172..184], 16, 2, u64::from(ACPI_PM1A_CNT_PORT));
    // X_PM_TMR_BLK GAS (offset 208, 12 bytes): SystemIO (1), 32-bit, offset 0, dword access (3)
    write_io_gas(&mut table[208..220], 32, 3, u64::from(ACPI_PM_TIMER_PORT));
    finalize_sdt(table)
}

fn write_io_gas(dst: &mut [u8], bit_width: u8, access_size: u8, addr: u64) {
    dst[0] = 1; // AddressSpaceId = System I/O
    dst[1] = bit_width;
    dst[2] = 0; // BitOffset
    dst[3] = access_size;
    dst[4..12].copy_from_slice(&addr.to_le_bytes());
}

/// Builds an ACPI MCFG table describing the PCIe ECAM window at `PCIE_ECAM_BASE`.
pub fn build_mcfg() -> Vec<u8> {
    let mut table = build_sdt_header(b"MCFG", 60, 1);
    table[44..52].copy_from_slice(&PCIE_ECAM_BASE.to_le_bytes());
    table[52..54].copy_from_slice(&0u16.to_le_bytes()); // Segment group 0
    table[54] = 0; // Start PCI bus
    table[55] = 255; // End PCI bus
    finalize_sdt(table)
}

/// Builds an ACPI MADT (APIC) table for `num_vcpus` local APICs + 1 IOAPIC (`0xFEC0_0000`)
/// + IRQ0->GSI2 Interrupt Source Override.
pub fn build_madt(num_vcpus: u8) -> Vec<u8> {
    let lapic_count = usize::from(num_vcpus.max(1));
    let total_len = 44 + lapic_count * 8 + 12 + 10;
    let mut table = build_sdt_header(b"APIC", total_len as u32, 3);
    table[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    table[40..44].copy_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT

    let mut off = 44;
    for cpu_id in 0..num_vcpus.max(1) {
        table[off] = 0; // Processor Local APIC
        table[off + 1] = 8;
        table[off + 2] = cpu_id;
        table[off + 3] = cpu_id;
        table[off + 4..off + 8].copy_from_slice(&1u32.to_le_bytes()); // Enabled
        off += 8;
    }

    // I/O APIC
    table[off] = 1;
    table[off + 1] = 12;
    table[off + 2] = 0;
    table[off + 3] = 0;
    table[off + 4..off + 8].copy_from_slice(&0xfec0_0000u32.to_le_bytes());
    table[off + 8..off + 12].copy_from_slice(&0u32.to_le_bytes());
    off += 12;

    // Interrupt Source Override: ISA IRQ 0 -> GSI 2
    table[off] = 2;
    table[off + 1] = 10;
    table[off + 2] = 0; // Bus = ISA
    table[off + 3] = 0; // Source = IRQ 0
    table[off + 4..off + 8].copy_from_slice(&2u32.to_le_bytes()); // GSI 2
    table[off + 8..off + 10].copy_from_slice(&0u16.to_le_bytes());

    finalize_sdt(table)
}

/// Builds an ACPI 2.0 RSDP pointing to an XSDT at `xsdt_addr`.
pub fn build_rsdp(xsdt_addr: u64) -> Vec<u8> {
    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"CRUCBL");
    rsdp[15] = 2; // ACPI 2.0+
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    rsdp[8] = acpi_checksum(&rsdp[..20]);
    rsdp[32] = acpi_checksum(&rsdp);
    rsdp
}

/// Complete fw_cfg ACPI payload (`etc/acpi/tables`, `etc/acpi/rsdp`, `etc/table-loader`)
/// consumed directly by OVMF's `AcpiPlatformDxe`.
pub struct AcpiFwCfgBundle {
    pub tables: Vec<u8>,
    pub rsdp: Vec<u8>,
    pub table_loader: Vec<u8>,
}

const TABLES_FILE: &str = "etc/acpi/tables";
const RSDP_FILE: &str = "etc/acpi/rsdp";

/// Builds the full ACPI table set and QEMU/OVMF `etc/table-loader` linker script.
pub fn build_fw_cfg_bundle(num_vcpus: u8) -> AcpiFwCfgBundle {
    let mut tables = Vec::new();
    let mut loader = Vec::new();

    // 1. ALLOCATE etc/acpi/tables (HIGH zone = 1) and etc/acpi/rsdp (FSEG zone = 2)
    push_loader_allocate(&mut loader, TABLES_FILE, 64, 1);
    push_loader_allocate(&mut loader, RSDP_FILE, 16, 2);

    // 2. Pack DSDT, FADT, MADT, MCFG, XSDT into `etc/acpi/tables` (16-byte aligned)
    let dsdt_off = append_aligned(&mut tables, &build_dsdt());
    let fadt = build_fadt(dsdt_off as u32);
    let fadt_len = fadt.len() as u32;
    let fadt_off = append_aligned(&mut tables, &fadt);
    let madt_off = append_aligned(&mut tables, &build_madt(num_vcpus));
    let mcfg_off = append_aligned(&mut tables, &build_mcfg());

    // XSDT with 3 entries: FADT, MADT, MCFG (relative offsets patched by OVMF)
    let xsdt_len = 36 + 3 * 8;
    let mut xsdt = build_sdt_header(b"XSDT", xsdt_len, 1);
    xsdt[36..44].copy_from_slice(&(fadt_off as u64).to_le_bytes());
    xsdt[44..52].copy_from_slice(&(madt_off as u64).to_le_bytes());
    xsdt[52..60].copy_from_slice(&(mcfg_off as u64).to_le_bytes());
    let xsdt_off = append_aligned(&mut tables, &xsdt);

    // 3. Patch FADT -> DSDT pointers and recompute FADT checksum
    push_loader_add_pointer(
        &mut loader,
        TABLES_FILE,
        TABLES_FILE,
        (fadt_off + 40) as u32,
        4,
    );
    push_loader_add_pointer(
        &mut loader,
        TABLES_FILE,
        TABLES_FILE,
        (fadt_off + 140) as u32,
        8,
    );
    push_loader_add_checksum(
        &mut loader,
        TABLES_FILE,
        (fadt_off + 9) as u32,
        fadt_off as u32,
        fadt_len,
    );

    // 4. Patch XSDT -> FADT/MADT/MCFG pointers and recompute XSDT checksum
    for i in 0..3u32 {
        push_loader_add_pointer(
            &mut loader,
            TABLES_FILE,
            TABLES_FILE,
            (xsdt_off as u32) + 36 + i * 8,
            8,
        );
    }
    push_loader_add_checksum(
        &mut loader,
        TABLES_FILE,
        (xsdt_off + 9) as u32,
        xsdt_off as u32,
        xsdt_len,
    );

    // 5. Build RSDP with relative XSDT offset, patch pointer, and recompute v1+v2 checksums
    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"CRUCBL");
    rsdp[15] = 2;
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&(xsdt_off as u64).to_le_bytes());

    push_loader_add_pointer(&mut loader, RSDP_FILE, TABLES_FILE, 24, 8);
    push_loader_add_checksum(&mut loader, RSDP_FILE, 8, 0, 20);
    push_loader_add_checksum(&mut loader, RSDP_FILE, 32, 0, 36);

    AcpiFwCfgBundle {
        tables,
        rsdp,
        table_loader: loader,
    }
}

fn append_aligned(buf: &mut Vec<u8>, data: &[u8]) -> usize {
    let pad = (16 - (buf.len() % 16)) % 16;
    buf.resize(buf.len() + pad, 0);
    let off = buf.len();
    buf.extend_from_slice(data);
    off
}

fn write_name56(dst: &mut [u8], name: &str) {
    let raw = name.as_bytes();
    let n = raw.len().min(55);
    dst[..n].copy_from_slice(&raw[..n]);
}

fn push_loader_allocate(loader: &mut Vec<u8>, file: &str, alignment: u32, zone: u8) {
    let mut entry = [0u8; 128];
    entry[0..4].copy_from_slice(&1u32.to_le_bytes()); // COMMAND_ALLOCATE
    write_name56(&mut entry[4..60], file);
    entry[60..64].copy_from_slice(&alignment.to_le_bytes());
    entry[64] = zone;
    loader.extend_from_slice(&entry);
}

fn push_loader_add_pointer(
    loader: &mut Vec<u8>,
    dest_file: &str,
    src_file: &str,
    offset: u32,
    size: u8,
) {
    let mut entry = [0u8; 128];
    entry[0..4].copy_from_slice(&2u32.to_le_bytes()); // COMMAND_ADD_POINTER
    write_name56(&mut entry[4..60], dest_file);
    write_name56(&mut entry[60..116], src_file);
    entry[116..120].copy_from_slice(&offset.to_le_bytes());
    entry[120] = size;
    loader.extend_from_slice(&entry);
}

fn push_loader_add_checksum(
    loader: &mut Vec<u8>,
    file: &str,
    offset: u32,
    start: u32,
    length: u32,
) {
    let mut entry = [0u8; 128];
    entry[0..4].copy_from_slice(&3u32.to_le_bytes()); // COMMAND_ADD_CHECKSUM
    write_name56(&mut entry[4..60], file);
    entry[60..64].copy_from_slice(&offset.to_le_bytes());
    entry[64..68].copy_from_slice(&start.to_le_bytes());
    entry[68..72].copy_from_slice(&length.to_le_bytes());
    loader.extend_from_slice(&entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_and_loader_bundle_are_valid() {
        let mcfg = build_mcfg();
        assert_eq!(acpi_checksum(&mcfg), 0);
        assert_eq!(&mcfg[0..4], b"MCFG");

        let madt = build_madt(4);
        assert_eq!(acpi_checksum(&madt), 0);
        assert_eq!(&madt[0..4], b"APIC");

        let dsdt = build_dsdt();
        assert_eq!(acpi_checksum(&dsdt), 0);
        assert_eq!(&dsdt[0..4], b"DSDT");

        let fadt = build_fadt(0);
        assert_eq!(acpi_checksum(&fadt), 0);
        assert_eq!(&fadt[0..4], b"FACP");

        let rsdp = build_rsdp(0x000e_0100);
        assert_eq!(acpi_checksum(&rsdp[..20]), 0);
        assert_eq!(acpi_checksum(&rsdp), 0);

        let bundle = build_fw_cfg_bundle(2);
        assert!(bundle.table_loader.len().is_multiple_of(128));
        assert!(!bundle.tables.is_empty());
        assert_eq!(bundle.rsdp.len(), 36);
    }
}
