//! SMBIOS 3.0 table generator exposed to OVMF via `fw_cfg`
//! (`etc/smbios/smbios-anchor` and `etc/smbios/smbios-tables`).
//!
//! Satisfies `systemd-detect-virt`, GNOME Settings -> About, Fedora Anaconda,
//! and Windows 11 hardware checks (Types 0, 1, 3, 4, 16, 17, 19, 127).

use crate::acpi::acpi_checksum;

/// Complete SMBIOS 3.0 payload for `fw_cfg`.
pub struct SmbiosBundle {
    pub anchor: Vec<u8>,
    pub tables: Vec<u8>,
}

/// Builds a valid SMBIOS 3.0 64-bit entry point (`_SM3_`) and structure table.
pub fn build_smbios_bundle(num_vcpus: u16, ram_bytes: u64) -> SmbiosBundle {
    let mut tables = Vec::new();
    let ram_mib = (ram_bytes / (1024 * 1024)).max(1);

    // Type 0: BIOS Information (handle 0x0000)
    let mut t0 = vec![0u8; 24];
    t0[0] = 0;
    t0[1] = 24;
    t0[2..4].copy_from_slice(&0x0000u16.to_le_bytes());
    t0[4] = 1; // Vendor string #1
    t0[5] = 2; // Version string #2
    t0[8] = 3; // Release Date string #3
    t0[10..18].copy_from_slice(&(1u64 << 3).to_le_bytes()); // BIOS characteristics not supported
    t0[19] = 0x18; // UEFI supported (bit 3) | Virtual Machine (bit 4)
    append_structure(&mut tables, &t0, &["Crucible", "0.1.0", "01/01/2026"]);

    // Type 1: System Information (handle 0x0100)
    let mut t1 = vec![0u8; 27];
    t1[0] = 1;
    t1[1] = 27;
    t1[2..4].copy_from_slice(&0x0100u16.to_le_bytes());
    t1[4] = 1; // Manufacturer
    t1[5] = 2; // Product Name
    t1[6] = 3; // Version
    t1[7] = 4; // Serial Number
    // Deterministic non-zero RFC 4122 UUID
    t1[8..24].copy_from_slice(&[
        0x43, 0x52, 0x55, 0x43, 0x1b, 0x1e, 0x40, 0x00, 0x80, 0x00, 0x56, 0x4d, 0x4d, 0x00, 0x00,
        0x01,
    ]);
    t1[24] = 0x06; // Wake-up type: Power Switch
    t1[26] = 5; // Family
    append_structure(
        &mut tables,
        &t1,
        &[
            "Crucible",
            "Crucible Virtual Machine",
            "1.0",
            "CRUCIBLE-VM-01",
            "Crucible VMM",
        ],
    );

    // Type 3: System Enclosure / Chassis (handle 0x0300)
    let mut t3 = vec![0u8; 21];
    t3[0] = 3;
    t3[1] = 21;
    t3[2..4].copy_from_slice(&0x0300u16.to_le_bytes());
    t3[4] = 1; // Manufacturer
    t3[5] = 0x01; // Other
    t3[6] = 2; // Version
    t3[9] = 0x03; // Boot-up state: Safe
    t3[10] = 0x03; // Power supply: Safe
    t3[11] = 0x03; // Thermal: Safe
    t3[12] = 0x02; // Security: Unknown
    append_structure(&mut tables, &t3, &["Crucible", "1.0"]);

    // Type 4: Processor Information (handle 0x0400)
    let mut t4 = vec![0u8; 48];
    t4[0] = 4;
    t4[1] = 48;
    t4[2..4].copy_from_slice(&0x0400u16.to_le_bytes());
    t4[4] = 1; // Socket Designation
    t4[5] = 0x03; // Central Processor
    t4[6] = 0xfe; // Family2 indicator
    t4[7] = 2; // Manufacturer
    t4[16] = 3; // Version
    t4[20..22].copy_from_slice(&3000u16.to_le_bytes()); // Max Speed MHz
    t4[22..24].copy_from_slice(&3000u16.to_le_bytes()); // Current Speed MHz
    t4[24] = 0x41; // CPU Populated & Enabled
    t4[35] = num_vcpus.min(255) as u8; // Core Count
    t4[36] = num_vcpus.min(255) as u8; // Core Enabled
    t4[37] = num_vcpus.min(255) as u8; // Thread Count
    t4[38..40].copy_from_slice(&0x0004u16.to_le_bytes()); // 64-bit capable
    append_structure(
        &mut tables,
        &t4,
        &["CPU0", "Crucible", "Crucible Virtual CPU"],
    );

    // Type 16: Physical Memory Array (handle 0x1000)
    let mut t16 = vec![0u8; 23];
    t16[0] = 16;
    t16[1] = 23;
    t16[2..4].copy_from_slice(&0x1000u16.to_le_bytes());
    t16[4] = 0x01; // Location: Other
    t16[5] = 0x03; // Use: System Memory
    t16[6] = 0x06; // Multi-bit ECC
    let max_kib = (ram_bytes / 1024).min(u64::from(u32::MAX)) as u32;
    t16[7..11].copy_from_slice(&max_kib.to_le_bytes());
    t16[11..13].copy_from_slice(&0xfffeu16.to_le_bytes()); // Error info: Not Provided
    t16[13..15].copy_from_slice(&1u16.to_le_bytes()); // Number of memory devices = 1
    append_structure(&mut tables, &t16, &[]);

    // Type 17: Memory Device (handle 0x1100)
    let mut t17 = vec![0u8; 40];
    t17[0] = 17;
    t17[1] = 40;
    t17[2..4].copy_from_slice(&0x1100u16.to_le_bytes());
    t17[4..6].copy_from_slice(&0x1000u16.to_le_bytes()); // Physical Memory Array Handle
    t17[6..8].copy_from_slice(&0xfffeu16.to_le_bytes());
    t17[8..10].copy_from_slice(&64u16.to_le_bytes()); // Total Width
    t17[10..12].copy_from_slice(&64u16.to_le_bytes()); // Data Width
    if ram_mib < 0x7fff {
        t17[12..14].copy_from_slice(&(ram_mib as u16).to_le_bytes());
    } else {
        t17[12..14].copy_from_slice(&0x7fffu16.to_le_bytes());
        t17[28..32].copy_from_slice(&(ram_mib as u32).to_le_bytes());
    }
    t17[14] = 0x09; // DIMM
    t17[16] = 1; // Device Locator
    t17[18] = 0x07; // RAM
    t17[23] = 2; // Manufacturer
    append_structure(&mut tables, &t17, &["DIMM 0", "Crucible"]);

    // Type 19: Memory Array Mapped Address (handle 0x1300)
    let mut t19 = vec![0u8; 31];
    t19[0] = 19;
    t19[1] = 31;
    t19[2..4].copy_from_slice(&0x1300u16.to_le_bytes());
    let end_kib = (ram_bytes / 1024)
        .saturating_sub(1)
        .min(u64::from(u32::MAX)) as u32;
    t19[8..12].copy_from_slice(&end_kib.to_le_bytes());
    t19[12..14].copy_from_slice(&0x1000u16.to_le_bytes());
    t19[14] = 1; // Partition Width
    append_structure(&mut tables, &t19, &[]);

    // Type 127: End-of-Table (handle 0x7f00)
    let t127 = [127u8, 4, 0x00, 0x7f];
    append_structure(&mut tables, &t127, &[]);

    // SMBIOS 3.0 64-bit Entry Point Structure (24 bytes, "_SM3_")
    let mut anchor = vec![0u8; 24];
    anchor[0..5].copy_from_slice(b"_SM3_");
    anchor[6] = 24; // Entry point length
    anchor[7] = 3; // Major version 3
    anchor[8] = 0; // Minor version 0
    anchor[9] = 0; // Docrev
    anchor[10] = 1; // Entry point revision = SMBIOS 3.0
    anchor[12..16].copy_from_slice(&(tables.len() as u32).to_le_bytes());
    anchor[5] = acpi_checksum(&anchor);

    SmbiosBundle { anchor, tables }
}

fn append_structure(dst: &mut Vec<u8>, header: &[u8], strings: &[&str]) {
    dst.extend_from_slice(header);
    if strings.is_empty() {
        dst.extend_from_slice(&[0, 0]);
    } else {
        for s in strings {
            dst.extend_from_slice(s.as_bytes());
            dst.push(0);
        }
        dst.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smbios_3_0_anchor_and_tables_are_valid() {
        let bundle = build_smbios_bundle(4, 4 * 1024 * 1024 * 1024);
        assert_eq!(&bundle.anchor[0..5], b"_SM3_");
        assert_eq!(bundle.anchor.len(), 24);
        assert_eq!(acpi_checksum(&bundle.anchor), 0);
        assert!(bundle.tables.windows(8).any(|w| w == b"Crucible"));
    }
}
