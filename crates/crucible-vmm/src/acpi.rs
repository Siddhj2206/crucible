use crate::memory::{HIGH_RAM_START, PCI_MMIO_HOLE_START};
use crate::pci::{ACPI_PM_IO_BASE, ACPI_PM_TIMER_PORT, ACPI_PM1A_CNT_PORT, PCIE_ECAM_BASE};

/// Standard x86 PCI Reset Control Register (`0xCF9`).
pub const PCI_RESET_PORT: u16 = 0x0cf9;
pub const PCI_RESET_VALUE: u8 = 0x06;

/// Size of the 64-bit prefetchable PCIe MMIO window advertised in ACPI `DSDT` `_CRS` (16 GiB).
pub const HIGH_PCI_MMIO_SIZE: u64 = 16 * 1024 * 1024 * 1024;

/// Computes the 4 GiB-aligned base address of the 64-bit PCIe MMIO aperture above high RAM.
pub fn high_pci_mmio_base(ram_bytes: u64) -> u64 {
    let high_ram = ram_bytes.saturating_sub(PCI_MMIO_HOLE_START);
    let ram_top = HIGH_RAM_START.saturating_add(high_ram);
    let align = 4 * 1024 * 1024 * 1024u64;
    (ram_top + align - 1) & !(align - 1)
}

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

/// Encodes an ACPI AML PkgLength prefix for `body_len` bytes (including the PkgLength field itself).
fn aml_pkg(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    let len1 = body.len() + 1;
    if len1 < 0x40 {
        out.push(len1 as u8);
    } else {
        let len2 = body.len() + 2;
        if len2 < 0x1000 {
            out.push(0x40 | ((len2 & 0x0f) as u8));
            out.push((len2 >> 4) as u8);
        } else {
            let len3 = body.len() + 3;
            out.push(0x80 | ((len3 & 0x0f) as u8));
            out.push(((len3 >> 4) & 0xff) as u8);
            out.push(((len3 >> 12) & 0xff) as u8);
        }
    }
    out.extend_from_slice(body);
    out
}

/// Encodes an EISA ID (e.g. `"PNP0A08"`, `"PNP0A03"`, `"PNP0C0C"`) as an AML DWordPrefix.
fn aml_eisaid(id: &str) -> [u8; 5] {
    let b = id.as_bytes();
    let c0 = u32::from(b[0].saturating_sub(0x40)) & 0x1f;
    let c1 = u32::from(b[1].saturating_sub(0x40)) & 0x1f;
    let c2 = u32::from(b[2].saturating_sub(0x40)) & 0x1f;
    let hex = |c: u8| -> u32 {
        match c {
            b'0'..=b'9' => u32::from(c - b'0'),
            b'A'..=b'F' => u32::from(c - b'A' + 10),
            b'a'..=b'f' => u32::from(c - b'a' + 10),
            _ => 0,
        }
    };
    let d0 = hex(b[3]);
    let d1 = hex(b[4]);
    let d2 = hex(b[5]);
    let d3 = hex(b[6]);
    let encoded: u32 = ((c0 << 2) | (c1 >> 3))
        | ((((c1 & 0x07) << 5) | c2) << 8)
        | (((d0 << 4) | d1) << 16)
        | (((d2 << 4) | d3) << 24);
    let bytes = encoded.to_le_bytes();
    [0x0c, bytes[0], bytes[1], bytes[2], bytes[3]]
}

fn aml_package(num_elements: u8, elements: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + elements.len());
    body.push(num_elements);
    body.extend_from_slice(elements);
    let mut out = vec![0x12]; // PackageOp
    out.extend_from_slice(&aml_pkg(&body));
    out
}

fn aml_name_obj(name: &[u8; 4], value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + value.len());
    out.push(0x08); // NameOp
    out.extend_from_slice(name);
    out.extend_from_slice(value);
    out
}

fn aml_device(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(4 + body.len());
    inner.extend_from_slice(name);
    inner.extend_from_slice(body);
    let mut out = vec![0x5b, 0x82]; // ExtOpPrefix + DeviceOp
    out.extend_from_slice(&aml_pkg(&inner));
    out
}

fn aml_scope(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(4 + body.len());
    inner.extend_from_slice(name);
    inner.extend_from_slice(body);
    let mut out = vec![0x10]; // ScopeOp
    out.extend_from_slice(&aml_pkg(&inner));
    out
}

fn aml_buffer(data: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(data.len() + 3);
    if data.len() <= 0xff {
        inner.push(0x0a); // BytePrefix
        inner.push(data.len() as u8);
    } else {
        inner.push(0x0b); // WordPrefix
        inner.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    inner.extend_from_slice(data);
    let mut out = vec![0x11]; // BufferOp
    out.extend_from_slice(&aml_pkg(&inner));
    out
}

fn res_word_address_space(res_type: u8, type_flags: u8, min: u16, max: u16) -> Vec<u8> {
    let len = max.wrapping_sub(min).wrapping_add(1);
    let mut out = vec![0x88, 13, 0, res_type, 0x0c, type_flags];
    out.extend_from_slice(&0u16.to_le_bytes()); // granularity
    out.extend_from_slice(&min.to_le_bytes());
    out.extend_from_slice(&max.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // translation
    out.extend_from_slice(&len.to_le_bytes());
    out
}

fn res_dword_memory(cacheable: bool, min: u32, max: u32) -> Vec<u8> {
    let len = max.wrapping_sub(min).wrapping_add(1);
    let type_flags = if cacheable { 0x03 } else { 0x01 }; // RW + optional prefetch/cache
    let mut out = vec![0x87, 23, 0, 0x00, 0x0c, type_flags];
    out.extend_from_slice(&0u32.to_le_bytes()); // granularity
    out.extend_from_slice(&min.to_le_bytes());
    out.extend_from_slice(&max.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // translation
    out.extend_from_slice(&len.to_le_bytes());
    out
}

fn res_qword_memory(cacheable: bool, min: u64, max: u64) -> Vec<u8> {
    let len = max.wrapping_sub(min).wrapping_add(1);
    let type_flags = if cacheable { 0x07 } else { 0x01 }; // RW + prefetchable
    let mut out = vec![0x8a, 43, 0, 0x00, 0x0c, type_flags];
    out.extend_from_slice(&0u64.to_le_bytes()); // granularity
    out.extend_from_slice(&min.to_le_bytes());
    out.extend_from_slice(&max.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // translation
    out.extend_from_slice(&len.to_le_bytes());
    out
}

/// Builds an ACPI DSDT containing:
/// - `\_S5_` sleep package (clean Linux/Windows `poweroff`)
/// - `\_SB_.PWRB` (`PNP0C0C` ACPI Power Button)
/// - `\_SB_.PCI0` (`PNP0A08` PCIe Root Bridge with 32-bit and 64-bit `_CRS` windows)
pub fn build_dsdt(ram_bytes: u64) -> Vec<u8> {
    let mut aml = Vec::new();

    // 1. Name(_S5_, Package(4) { 0x05, 0x00, 0x00, 0x00 })
    aml.extend_from_slice(&[
        0x08, b'_', b'S', b'5', b'_', // NameOp "_S5_"
        0x12, 0x08, 0x04, // PackageOp, PkgLength=8, NumElements=4
        0x0a, 0x05, // BytePrefix 0x05 (SLP_TYP_A)
        0x00, // ZeroOp (SLP_TYP_B)
        0x00, // ZeroOp
        0x00, // ZeroOp
    ]);

    // 2. Scope(\_SB_) { Device(PWRB) { ... } Device(PCI0) { ... } }
    let mut sb_body = Vec::new();

    // Device(PWRB) { Name(_HID, EisaId("PNP0C0C")) }
    let pwrb_body = aml_name_obj(b"_HID", &aml_eisaid("PNP0C0C"));
    sb_body.extend_from_slice(&aml_device(b"PWRB", &pwrb_body));

    // Device(PCI0)
    let mut pci0_body = Vec::new();
    pci0_body.extend_from_slice(&aml_name_obj(b"_HID", &aml_eisaid("PNP0A08")));
    pci0_body.extend_from_slice(&aml_name_obj(b"_CID", &aml_eisaid("PNP0A03")));
    pci0_body.extend_from_slice(&aml_name_obj(b"_ADR", &[0x00])); // ZeroOp
    pci0_body.extend_from_slice(&aml_name_obj(b"_UID", &[0x00])); // ZeroOp
    pci0_body.extend_from_slice(&aml_name_obj(b"_BBN", &[0x00])); // ZeroOp

    // _CRS ResourceTemplate: Bus 0..255, I/O ports, 32-bit MMIO, 64-bit prefetchable MMIO
    let mut crs = Vec::new();
    crs.extend_from_slice(&res_word_address_space(0x02, 0x00, 0x0000, 0x00ff)); // Bus 0..255
    crs.extend_from_slice(&res_word_address_space(0x01, 0x03, 0x0000, 0x0cf7)); // I/O low
    crs.extend_from_slice(&res_word_address_space(0x01, 0x03, 0x0d00, 0xffff)); // I/O high
    crs.extend_from_slice(&res_dword_memory(
        false,
        PCI_MMIO_HOLE_START as u32,
        (PCIE_ECAM_BASE - 1) as u32,
    ));
    let high_base = high_pci_mmio_base(ram_bytes);
    crs.extend_from_slice(&res_qword_memory(
        true,
        high_base,
        high_base + HIGH_PCI_MMIO_SIZE - 1,
    ));
    crs.extend_from_slice(&[0x79, 0x00]); // EndTag (checksum 0)
    pci0_body.extend_from_slice(&aml_name_obj(b"_CRS", &aml_buffer(&crs)));

    // _PRT (PCI Routing Table): route slots 1..30 INTA# (pin 0) -> GSIs 10..15
    // matching `PciBus::alloc_slot_bar_irq`.
    let mut prt_entries = Vec::new();
    for slot in 1u32..31 {
        let gsi = 10 + ((slot - 1) % 6);
        let addr = (slot << 16) | 0xffff;
        let mut entry = Vec::new();
        entry.push(0x0c); // DWordPrefix
        entry.extend_from_slice(&addr.to_le_bytes());
        entry.push(0x00); // Pin 0 = INTA#
        entry.push(0x00); // Source = 0 (direct GSI)
        entry.push(0x0a); // BytePrefix
        entry.push(gsi as u8);
        prt_entries.extend_from_slice(&aml_package(4, &entry));
    }
    pci0_body.extend_from_slice(&aml_name_obj(b"_PRT", &aml_package(30, &prt_entries)));

    sb_body.extend_from_slice(&aml_device(b"PCI0", &pci0_body));
    aml.extend_from_slice(&aml_scope(b"_SB_", &sb_body));

    let mut table = build_sdt_header(b"DSDT", (36 + aml.len()) as u32, 2);
    table[36..].copy_from_slice(&aml);
    finalize_sdt(table)
}

/// Builds an ACPI 2.0+ FADT (`FACP`) with PM Timer (`0x608`), PM1a_CNT (`0x604`),
/// and `RESET_REG` (`0xCF9` = `0x06`).
/// `dsdt_offset` is filled as a relative offset inside `etc/acpi/tables` and patched by OVMF.
pub fn build_fadt(dsdt_offset: u32) -> Vec<u8> {
    let mut table = build_sdt_header(b"FACP", 244, 4);
    // 32-bit DSDT pointer (offset 40)
    table[40..44].copy_from_slice(&dsdt_offset.to_le_bytes());
    // SCI_INT = 9 (offset 46)
    table[46..48].copy_from_slice(&9u16.to_le_bytes());
    // PM1a_EVT_BLK (offset 56) = ACPI_PM_IO_BASE (0x0600, 4 bytes)
    table[56..60].copy_from_slice(&u32::from(ACPI_PM_IO_BASE).to_le_bytes());
    // PM1a_CNT_BLK (offset 64)
    table[64..68].copy_from_slice(&u32::from(ACPI_PM1A_CNT_PORT).to_le_bytes());
    // PM_TMR_BLK (offset 76)
    table[76..80].copy_from_slice(&u32::from(ACPI_PM_TIMER_PORT).to_le_bytes());
    // PM1_EVT_LEN = 4 (offset 88), PM1_CNT_LEN = 2 (offset 89), PM_TMR_LEN = 4 (offset 91)
    table[88] = 4;
    table[89] = 2;
    table[91] = 4;
    // Flags (offset 112): WBINVD (0) | PROC_C1 (2) | PWR_BUTTON (4) | SLP_BUTTON (5) | TMR_VAL_EXT (8) | RESET_REG_SUP (10)
    let flags: u32 = (1 << 0) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 8) | (1 << 10);
    table[112..116].copy_from_slice(&flags.to_le_bytes());
    // RESET_REG GAS (offset 116..128): SystemIO (1), 8-bit, byte access (1), port 0xCF9
    write_io_gas(&mut table[116..128], 8, 1, u64::from(PCI_RESET_PORT));
    // RESET_VALUE (offset 128)
    table[128] = PCI_RESET_VALUE;
    // X_DSDT (offset 140)
    table[140..148].copy_from_slice(&u64::from(dsdt_offset).to_le_bytes());
    // X_PM1a_EVT_BLK GAS (offset 148, 12 bytes): SystemIO (1), 32-bit, dword access (3)
    write_io_gas(&mut table[148..160], 32, 3, u64::from(ACPI_PM_IO_BASE));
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
pub fn build_fw_cfg_bundle(num_vcpus: u8, ram_bytes: u64) -> AcpiFwCfgBundle {
    let mut tables = Vec::new();
    let mut loader = Vec::new();

    // 1. ALLOCATE etc/acpi/tables (HIGH zone = 1) and etc/acpi/rsdp (FSEG zone = 2)
    push_loader_allocate(&mut loader, TABLES_FILE, 64, 1);
    push_loader_allocate(&mut loader, RSDP_FILE, 16, 2);

    // 2. Pack DSDT, FADT, MADT, MCFG, XSDT into `etc/acpi/tables` (16-byte aligned)
    let dsdt_off = append_aligned(&mut tables, &build_dsdt(ram_bytes));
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

        let dsdt = build_dsdt(4 * 1024 * 1024 * 1024);
        assert_eq!(acpi_checksum(&dsdt), 0);
        assert_eq!(&dsdt[0..4], b"DSDT");
        assert!(dsdt.windows(4).any(|w| w == b"PCI0"));
        assert!(dsdt.windows(4).any(|w| w == b"PWRB"));

        let fadt = build_fadt(0);
        assert_eq!(acpi_checksum(&fadt), 0);
        assert_eq!(&fadt[0..4], b"FACP");
        assert_eq!(fadt[128], PCI_RESET_VALUE);

        let rsdp = build_rsdp(0x000e_0100);
        assert_eq!(acpi_checksum(&rsdp[..20]), 0);
        assert_eq!(acpi_checksum(&rsdp), 0);

        let bundle = build_fw_cfg_bundle(4, 4 * 1024 * 1024 * 1024);
        assert!(bundle.table_loader.len().is_multiple_of(128));
        assert!(!bundle.tables.is_empty());
        assert_eq!(bundle.rsdp.len(), 36);
    }
}
