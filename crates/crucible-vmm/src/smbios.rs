//! SMBIOS 3.0 table generator exposed to OVMF via `fw_cfg`
//! (`etc/smbios/smbios-anchor` and `etc/smbios/smbios-tables`).

use crate::acpi::acpi_checksum;

pub struct SmbiosBundle {
    pub anchor: Vec<u8>,
    pub tables: Vec<u8>,
}

fn smbios_struct(ty: u8, len: usize, handle: u16) -> Vec<u8> {
    let mut b = vec![0u8; len];
    b[0] = ty;
    b[1] = len as u8;
    b[2..4].copy_from_slice(&handle.to_le_bytes());
    b
}

pub fn build_smbios_bundle(num_vcpus: u16, ram_bytes: u64) -> SmbiosBundle {
    let mut tables = Vec::new();
    let ram_mib = (ram_bytes / (1024 * 1024)).max(1);

    let mut t0 = smbios_struct(0, 24, 0x0000);
    (t0[4], t0[5], t0[8], t0[19]) = (1, 2, 3, 0x18);
    t0[10..18].copy_from_slice(&(1u64 << 3).to_le_bytes());
    append_structure(&mut tables, &t0, &["Crucible", "0.1.0", "01/01/2026"]);

    let mut t1 = smbios_struct(1, 27, 0x0100);
    (t1[4], t1[5], t1[6], t1[7], t1[24], t1[26]) = (1, 2, 3, 4, 0x06, 5);
    t1[8..24].copy_from_slice(&[
        0x43, 0x52, 0x55, 0x43, 0x1b, 0x1e, 0x40, 0x00, 0x80, 0x00, 0x56, 0x4d, 0x4d, 0x00, 0x00,
        0x01,
    ]);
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

    let mut t3 = smbios_struct(3, 21, 0x0300);
    (t3[4], t3[5], t3[6], t3[9], t3[10], t3[11], t3[12]) = (1, 1, 2, 3, 3, 3, 2);
    append_structure(&mut tables, &t3, &["Crucible", "1.0"]);

    let mut t4 = smbios_struct(4, 48, 0x0400);
    let cpus = num_vcpus.min(255) as u8;
    (t4[4], t4[5], t4[6], t4[7], t4[16], t4[24]) = (1, 3, 0xfe, 2, 3, 0x41);
    t4[20..24].copy_from_slice(&[0xb8, 0x0b, 0xb8, 0x0b]); // 3000 MHz max/current
    (t4[35], t4[36], t4[37]) = (cpus, cpus, cpus);
    t4[38..40].copy_from_slice(&0x0004u16.to_le_bytes());
    append_structure(
        &mut tables,
        &t4,
        &["CPU0", "Crucible", "Crucible Virtual CPU"],
    );

    let mut t16 = smbios_struct(16, 23, 0x1000);
    (t16[4], t16[5], t16[6]) = (1, 3, 6);
    let max_kib = (ram_bytes / 1024).min(u64::from(u32::MAX)) as u32;
    t16[7..11].copy_from_slice(&max_kib.to_le_bytes());
    t16[11..15].copy_from_slice(&[0xfe, 0xff, 0x01, 0x00]);
    append_structure(&mut tables, &t16, &[]);

    let mut t17 = smbios_struct(17, 40, 0x1100);
    t17[4..12].copy_from_slice(&[0x00, 0x10, 0xfe, 0xff, 64, 0, 64, 0]);
    if ram_mib < 0x7fff {
        t17[12..14].copy_from_slice(&(ram_mib as u16).to_le_bytes());
    } else {
        t17[12..14].copy_from_slice(&0x7fffu16.to_le_bytes());
        t17[28..32].copy_from_slice(&(ram_mib as u32).to_le_bytes());
    }
    (t17[14], t17[16], t17[18], t17[23]) = (0x09, 1, 0x07, 2);
    append_structure(&mut tables, &t17, &["DIMM 0", "Crucible"]);

    let mut t19 = smbios_struct(19, 31, 0x1300);
    let end_kib = (ram_bytes / 1024)
        .saturating_sub(1)
        .min(u64::from(u32::MAX)) as u32;
    t19[8..12].copy_from_slice(&end_kib.to_le_bytes());
    t19[12..15].copy_from_slice(&[0x00, 0x10, 1]);
    append_structure(&mut tables, &t19, &[]);

    append_structure(&mut tables, &[127, 4, 0x00, 0x7f], &[]);

    let mut anchor = vec![0u8; 24];
    anchor[0..5].copy_from_slice(b"_SM3_");
    (anchor[6], anchor[7], anchor[10]) = (24, 3, 1);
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
