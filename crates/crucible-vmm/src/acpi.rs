use acpi_tables::Aml;
use acpi_tables::aml::{
    AddressSpace, AddressSpaceCacheable, Device, EISAName, Memory32Fixed, Name, ONE, Package, Path,
    ResourceTemplate, Scope, ZERO,
};
use acpi_tables::facs::FACS;
use acpi_tables::fadt::{FADTBuilder, Flags as FadtFlags};
use acpi_tables::gas::{AccessSize, AddressSpace as GasSpace, GAS};
use acpi_tables::mcfg::MCFG;
use acpi_tables::rsdp::Rsdp;
use acpi_tables::sdt::Sdt;
use acpi_tables::tpm2::{PlatformClass, StartMethod, Tpm2};

use crate::layout::MachineLayout;
pub use crate::layout::{HIGH_PCI_MMIO_SIZE, PCI_RESET_PORT, PCI_RESET_VALUE};
use crate::memory::PCI_MMIO_HOLE_START;
use crate::pci::{ACPI_PM_IO_BASE, ACPI_PM_TIMER_PORT, ACPI_PM1A_CNT_PORT, PCIE_ECAM_BASE};
use crate::tpm::{TPM_CRB_BASE, TPM_CRB_CTRL_AREA_ADDR, TPM_CRB_SIZE};

const OEM_ID: [u8; 6] = *b"CRUCBL";
const OEM_TABLE_ID: [u8; 8] = *b"CRUCVMM ";
const TABLES_FILE: &str = "etc/acpi/tables";
const RSDP_FILE: &str = "etc/acpi/rsdp";

/// Computes the 4 GiB-aligned base address of the 64-bit PCIe MMIO aperture above high RAM.
pub fn high_pci_mmio_base(ram_bytes: u64) -> u64 {
    MachineLayout::new(1, ram_bytes).high_pci_mmio_start
}

/// Computes the standard ACPI 8-bit wrapping checksum (sum of all bytes == 0 mod 256).
pub fn acpi_checksum(table: &[u8]) -> u8 {
    0u8.wrapping_sub(table.iter().fold(0u8, |a, &b| a.wrapping_add(b)))
}

fn to_bytes(aml: &dyn Aml) -> Vec<u8> {
    let mut out = Vec::new();
    aml.to_aml_bytes(&mut out);
    out
}

/// Builds an ACPI DSDT with `\_S5_`, `PWRB`, `PCI0`, and optional `TPM0` (`MSFT0101`).
pub fn build_dsdt(ram_bytes: u64) -> Vec<u8> {
    build_dsdt_with_options(ram_bytes, false)
}

pub fn build_dsdt_with_options(ram_bytes: u64, enable_tpm: bool) -> Vec<u8> {
    let s5_val: u8 = 0x05;
    let s5 = Name::new(
        "_S5_".into(),
        &Package::new(vec![&s5_val, &ZERO, &ZERO, &ZERO]),
    );

    let pwrb_hid = Name::new("_HID".into(), &EISAName::new("PNP0C0C"));
    let pwrb = Device::new("PWRB".into(), vec![&pwrb_hid]);

    let pci_hid = Name::new("_HID".into(), &EISAName::new("PNP0A08"));
    let pci_cid = Name::new("_CID".into(), &EISAName::new("PNP0A03"));
    let pci_adr = Name::new("_ADR".into(), &ZERO);
    let pci_uid = Name::new("_UID".into(), &ZERO);
    let pci_bbn = Name::new("_BBN".into(), &ZERO);

    let high_base = high_pci_mmio_base(ram_bytes);
    let bus_res = AddressSpace::new_bus_number(0u16, 0x00ffu16);
    let io_lo = AddressSpace::new_io(0x0000u16, 0x0cf7u16, None);
    let io_hi = AddressSpace::new_io(0x0d00u16, 0xffffu16, None);
    let mem32 = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        PCI_MMIO_HOLE_START as u32,
        (PCIE_ECAM_BASE - 1) as u32,
        None,
    );
    let mem64 = AddressSpace::new_memory(
        AddressSpaceCacheable::PreFetchable,
        true,
        high_base,
        high_base + HIGH_PCI_MMIO_SIZE - 1,
        None,
    );
    let pci_crs = Name::new(
        "_CRS".into(),
        &ResourceTemplate::new(vec![&bus_res, &io_lo, &io_hi, &mem32, &mem64]),
    );

    // _PRT: slots 1..30 INTA# (pin 0) -> GSIs 10..15 matching PciBus::alloc_slot_bar_irq.
    let prt_data: Vec<(u32, u8)> = (1u32..31)
        .map(|slot| ((slot << 16) | 0xffff, (10 + ((slot - 1) % 6)) as u8))
        .collect();
    let prt_pkgs: Vec<Package<'_>> = prt_data
        .iter()
        .map(|(addr, gsi)| Package::new(vec![addr, &ZERO, &ZERO, gsi]))
        .collect();
    let prt_refs: Vec<&dyn Aml> = prt_pkgs.iter().map(|p| p as &dyn Aml).collect();
    let pci_prt = Name::new("_PRT".into(), &Package::new(prt_refs));

    let pci0 = Device::new(
        "PCI0".into(),
        vec![
            &pci_hid, &pci_cid, &pci_adr, &pci_uid, &pci_bbn, &pci_crs, &pci_prt,
        ],
    );

    let tpm_hid_str = "MSFT0101";
    let tpm_sta_val: u8 = 0x0f;
    let tpm_hid = Name::new("_HID".into(), &tpm_hid_str);
    let tpm_uid = Name::new("_UID".into(), &ONE);
    let tpm_sta = Name::new("_STA".into(), &tpm_sta_val);
    let tpm_mem = Memory32Fixed::new(true, TPM_CRB_BASE as u32, TPM_CRB_SIZE as u32);
    let tpm_crs = Name::new("_CRS".into(), &ResourceTemplate::new(vec![&tpm_mem]));
    let tpm0 = Device::new("TPM0".into(), vec![&tpm_hid, &tpm_uid, &tpm_sta, &tpm_crs]);

    let mut sb_children: Vec<&dyn Aml> = vec![&pwrb, &pci0];
    if enable_tpm {
        sb_children.push(&tpm0);
    }
    let sb = Scope::new(Path::new("_SB_"), sb_children);

    let mut sdt = Sdt::new(*b"DSDT", 36, 2, OEM_ID, OEM_TABLE_ID, 1);
    let mut aml = Vec::new();
    s5.to_aml_bytes(&mut aml);
    sb.to_aml_bytes(&mut aml);
    sdt.append_slice(&aml);
    sdt.as_slice().to_vec()
}

/// Builds a 64-byte ACPI FACS table.
pub fn build_facs() -> Vec<u8> {
    let mut facs = FACS::new();
    facs.version = 2;
    to_bytes(&facs)
}

/// Builds an ACPI FADT (`FACP`) with PM Timer, PM1a_CNT, and `RESET_REG` (`0xCF9` = `0x06`).
pub fn build_fadt(dsdt_offset: u32) -> Vec<u8> {
    build_fadt_with_facs(0, dsdt_offset)
}

pub fn build_fadt_with_facs(facs_offset: u32, dsdt_offset: u32) -> Vec<u8> {
    let mut fadt = FADTBuilder::new(OEM_ID, OEM_TABLE_ID, 1);
    fadt.major_version = 3;
    fadt.fadt_minor_version = 0;
    fadt.firmware_ctrl = facs_offset.into();
    fadt.dsdt = dsdt_offset.into();
    fadt.sci_int = 9u16.into();
    fadt.pm1a_evt_blk = u32::from(ACPI_PM_IO_BASE).into();
    fadt.pm1a_cnt_blk = u32::from(ACPI_PM1A_CNT_PORT).into();
    fadt.pm_tmr_blk = u32::from(ACPI_PM_TIMER_PORT).into();
    fadt.pm1_evt_len = 4;
    fadt.pm1_cnt_len = 2;
    fadt.pm_tmr_len = 4;
    let flags = FadtFlags::Wbinvd as u32
        | FadtFlags::ProcC1 as u32
        | FadtFlags::PwrButton as u32
        | FadtFlags::SlpButton as u32
        | FadtFlags::TmrValExt as u32
        | FadtFlags::ResetRegSup as u32;
    fadt.flags = flags.into();
    fadt.reset_reg = GAS::new(
        GasSpace::SystemIo,
        8,
        0,
        AccessSize::ByteAccess,
        u64::from(PCI_RESET_PORT),
    );
    fadt.reset_value = PCI_RESET_VALUE;
    fadt.x_dsdt = u64::from(dsdt_offset).into();
    fadt.x_pm1a_evt_blk = GAS::new(
        GasSpace::SystemIo,
        32,
        0,
        AccessSize::DwordAccess,
        u64::from(ACPI_PM_IO_BASE),
    );
    fadt.x_pm1a_cnt_blk = GAS::new(
        GasSpace::SystemIo,
        16,
        0,
        AccessSize::WordAccess,
        u64::from(ACPI_PM1A_CNT_PORT),
    );
    fadt.x_pm_tmr_blk = GAS::new(
        GasSpace::SystemIo,
        32,
        0,
        AccessSize::DwordAccess,
        u64::from(ACPI_PM_TIMER_PORT),
    );
    to_bytes(&fadt.finalize())
}

/// Builds an ACPI `TPM2` table (StartMethod = 7 CRB, ControlArea = `0xFED4_0040`).
pub fn build_tpm2() -> Vec<u8> {
    let tpm2 = Tpm2::new(
        OEM_ID,
        OEM_TABLE_ID,
        1,
        PlatformClass::Client,
        TPM_CRB_CTRL_AREA_ADDR,
        StartMethod::Crb,
    );
    to_bytes(&tpm2)
}

/// Builds an ACPI MCFG table describing the PCIe ECAM window at `PCIE_ECAM_BASE`.
pub fn build_mcfg() -> Vec<u8> {
    let mut mcfg = MCFG::new(OEM_ID, OEM_TABLE_ID, 1);
    mcfg.add_ecam(PCIE_ECAM_BASE, 0, 0, 255);
    to_bytes(&mcfg)
}

/// Builds an ACPI MADT (`APIC`) for `num_vcpus` local APICs + IOAPIC + IRQ0->GSI2 override.
pub fn build_madt(num_vcpus: u8) -> Vec<u8> {
    let mut sdt = Sdt::new(*b"APIC", 44, 3, OEM_ID, OEM_TABLE_ID, 1);
    sdt.write_u32(36, 0xfee0_0000);
    sdt.write_u32(40, 1); // PCAT_COMPAT
    for cpu in 0..num_vcpus.max(1) {
        sdt.append_slice(&[0, 8, cpu, cpu, 1, 0, 0, 0]);
    }
    sdt.append_slice(&[1, 12, 0, 0, 0x00, 0x00, 0xc0, 0xfe, 0, 0, 0, 0]); // IOAPIC 0xFEC0_0000
    sdt.append_slice(&[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]); // ISO ISA IRQ0 -> GSI2
    sdt.as_slice().to_vec()
}

/// Builds an ACPI 2.0 RSDP pointing to an XSDT at `xsdt_addr`.
pub fn build_rsdp(xsdt_addr: u64) -> Vec<u8> {
    to_bytes(&Rsdp::new(OEM_ID, xsdt_addr))
}

/// Complete fw_cfg ACPI payload (`etc/acpi/tables`, `etc/acpi/rsdp`, `etc/table-loader`).
pub struct AcpiFwCfgBundle {
    pub tables: Vec<u8>,
    pub rsdp: Vec<u8>,
    pub table_loader: Vec<u8>,
}

pub fn build_fw_cfg_bundle(num_vcpus: u8, ram_bytes: u64) -> AcpiFwCfgBundle {
    build_fw_cfg_bundle_with_options(num_vcpus, ram_bytes, false)
}

pub fn build_fw_cfg_bundle_with_options(
    num_vcpus: u8,
    ram_bytes: u64,
    enable_tpm: bool,
) -> AcpiFwCfgBundle {
    let (mut tables, mut loader) = (Vec::new(), Vec::new());
    push_loader_allocate(&mut loader, TABLES_FILE, 64, 1);
    push_loader_allocate(&mut loader, RSDP_FILE, 16, 2);

    let facs_off = append_aligned(&mut tables, &build_facs());
    let dsdt_off = append_aligned(&mut tables, &build_dsdt_with_options(ram_bytes, enable_tpm));
    let mut fadt = build_fadt_with_facs(facs_off as u32, dsdt_off as u32);
    fadt[9] = 0; // Cleared before OVMF COMMAND_ADD_CHECKSUM.
    let fadt_len = fadt.len() as u32;
    let fadt_off = append_aligned(&mut tables, &fadt);
    let madt_off = append_aligned(&mut tables, &build_madt(num_vcpus));
    let mcfg_off = append_aligned(&mut tables, &build_mcfg());
    let mut rsdt_entries = vec![fadt_off as u32, madt_off as u32, mcfg_off as u32];
    if enable_tpm {
        rsdt_entries.push(append_aligned(&mut tables, &build_tpm2()) as u32);
    }

    let mut rsdt = Sdt::new(*b"RSDT", 36, 1, OEM_ID, OEM_TABLE_ID, 1);
    for &entry_off in &rsdt_entries {
        rsdt.append(entry_off);
    }
    let mut rsdt_bytes = rsdt.as_slice().to_vec();
    rsdt_bytes[9] = 0;
    let rsdt_len = rsdt_bytes.len() as u32;
    let rsdt_off = append_aligned(&mut tables, &rsdt_bytes);

    for i in 0..(rsdt_entries.len() as u32) {
        push_loader_add_pointer(
            &mut loader,
            TABLES_FILE,
            TABLES_FILE,
            rsdt_off as u32 + 36 + i * 4,
            4,
        );
    }
    push_loader_add_checksum(
        &mut loader,
        TABLES_FILE,
        rsdt_off as u32 + 9,
        rsdt_off as u32,
        rsdt_len,
    );

    for (off, sz) in [(36u32, 4u8), (40, 4), (140, 8)] {
        push_loader_add_pointer(
            &mut loader,
            TABLES_FILE,
            TABLES_FILE,
            fadt_off as u32 + off,
            sz,
        );
    }
    push_loader_add_checksum(
        &mut loader,
        TABLES_FILE,
        fadt_off as u32 + 9,
        fadt_off as u32,
        fadt_len,
    );

    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(&OEM_ID);
    rsdp[15] = 2;
    rsdp[16..20].copy_from_slice(&(rsdt_off as u32).to_le_bytes());
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    push_loader_add_pointer(&mut loader, RSDP_FILE, TABLES_FILE, 16, 4);
    push_loader_add_checksum(&mut loader, RSDP_FILE, 8, 0, 20);
    push_loader_add_checksum(&mut loader, RSDP_FILE, 32, 0, 36);

    AcpiFwCfgBundle {
        tables,
        rsdp,
        table_loader: loader,
    }
}

fn append_aligned(buf: &mut Vec<u8>, data: &[u8]) -> usize {
    buf.resize((buf.len() + 15) & !15, 0);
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
    let mut e = [0u8; 128];
    e[0..4].copy_from_slice(&1u32.to_le_bytes());
    write_name56(&mut e[4..60], file);
    e[60..64].copy_from_slice(&alignment.to_le_bytes());
    e[64] = zone;
    loader.extend_from_slice(&e);
}

fn push_loader_add_pointer(loader: &mut Vec<u8>, dest: &str, src: &str, offset: u32, size: u8) {
    let mut e = [0u8; 128];
    e[0..4].copy_from_slice(&2u32.to_le_bytes());
    write_name56(&mut e[4..60], dest);
    write_name56(&mut e[60..116], src);
    e[116..120].copy_from_slice(&offset.to_le_bytes());
    e[120] = size;
    loader.extend_from_slice(&e);
}

fn push_loader_add_checksum(
    loader: &mut Vec<u8>,
    file: &str,
    offset: u32,
    start: u32,
    length: u32,
) {
    let mut e = [0u8; 128];
    e[0..4].copy_from_slice(&3u32.to_le_bytes());
    write_name56(&mut e[4..60], file);
    e[60..64].copy_from_slice(&offset.to_le_bytes());
    e[64..68].copy_from_slice(&start.to_le_bytes());
    e[68..72].copy_from_slice(&length.to_le_bytes());
    loader.extend_from_slice(&e);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_tables_and_loader_bundle_are_valid() {
        for (tbl, sig) in [
            (build_mcfg(), b"MCFG"),
            (build_madt(4), b"APIC"),
            (build_dsdt(4 * 1024 * 1024 * 1024), b"DSDT"),
            (build_fadt(0), b"FACP"),
            (build_tpm2(), b"TPM2"),
        ] {
            assert_eq!(acpi_checksum(&tbl), 0);
            assert_eq!(&tbl[0..4], sig);
        }
        let dsdt = build_dsdt(4 * 1024 * 1024 * 1024);
        assert!(dsdt.windows(4).any(|w| w == b"PCI0") && dsdt.windows(4).any(|w| w == b"PWRB"));
        assert_eq!(build_fadt(0)[128], PCI_RESET_VALUE);
        assert_eq!(build_tpm2().len(), 52);

        let rsdp = build_rsdp(0x000e_0100);
        assert_eq!(acpi_checksum(&rsdp[..20]), 0);
        assert_eq!(acpi_checksum(&rsdp), 0);

        let bundle = build_fw_cfg_bundle(4, 4 * 1024 * 1024 * 1024);
        assert!(bundle.table_loader.len().is_multiple_of(128));
        assert!(!bundle.tables.is_empty() && bundle.rsdp.len() == 36);

        let dsdt_tpm = build_dsdt_with_options(4 * 1024 * 1024 * 1024, true);
        assert_eq!(acpi_checksum(&dsdt_tpm), 0);
        assert!(
            dsdt_tpm.windows(4).any(|w| w == b"TPM0")
                && dsdt_tpm.windows(8).any(|w| w == b"MSFT0101")
        );
    }
}
