use std::fs;
use std::path::Path;

use kvm_bindings::{kvm_regs, kvm_segment};
use kvm_ioctls::{Kvm, VcpuFd};

use crate::error::{Result, VmmError};
use crate::kvm::{GuestOsFamily, KvmResultExt, build_vcpu_cpuid};
use crate::memory::GuestMemory;

pub const GDT_ADDR: u64 = 0x0000_0500;
pub const IDT_ADDR: u64 = 0x0000_0520;
pub const BOOT_PARAMS_ADDR: u64 = 0x0000_7000;
pub const PML4_ADDR: u64 = 0x0000_9000;
pub const PDPT_ADDR: u64 = 0x0000_a000;
pub const PD_BASE_ADDR: u64 = 0x0000_b000;
pub const CMDLINE_ADDR: u64 = 0x0002_0000;
pub const KERNEL_LOAD_ADDR: u64 = 0x0010_0000;
pub const KERNEL_64BIT_ENTRY: u64 = KERNEL_LOAD_ADDR + 0x200;

pub use crate::layout::{KVM_IDENTITY_MAP_ADDR, KVM_TSS_ADDR};

const BZIMAGE_MAGIC: u32 = 0x5372_6448; // "HdrS"

#[derive(Debug, Clone)]
pub struct LoadedKernel {
    pub entry_rip: u64,
    pub boot_params_gpa: u64,
    pub kernel_size: usize,
    pub initrd_gpa: Option<u64>,
    pub initrd_size: usize,
}

pub fn load_linux_bzimage(
    mem: &GuestMemory,
    kernel_path: &Path,
    initrd_path: Option<&Path>,
    cmdline: &str,
) -> Result<LoadedKernel> {
    let kernel_bytes = fs::read(kernel_path)?;
    if kernel_bytes.len() < 0x268 {
        return Err(VmmError::InvalidKernel(
            "kernel image is smaller than the x86 boot header".into(),
        ));
    }
    let magic = u32::from_le_bytes([
        kernel_bytes[0x202],
        kernel_bytes[0x203],
        kernel_bytes[0x204],
        kernel_bytes[0x205],
    ]);
    if magic != BZIMAGE_MAGIC {
        return Err(VmmError::InvalidKernel(format!(
            "missing Linux bzImage 'HdrS' magic (found {magic:#x})"
        )));
    }
    let setup_sects = match kernel_bytes[0x1f1] {
        0 => 4usize,
        n => usize::from(n),
    };
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= kernel_bytes.len() {
        return Err(VmmError::InvalidKernel(format!(
            "setup_sects ({setup_sects}) exceeds file length ({})",
            kernel_bytes.len()
        )));
    }

    let payload = &kernel_bytes[payload_offset..];
    mem.write_slice(KERNEL_LOAD_ADDR, payload)?;

    let mut boot_params = vec![0u8; 4096];
    let header_end = (0x202 + usize::from(kernel_bytes[0x201])).min(0x290);
    boot_params[0x1f1..header_end].copy_from_slice(&kernel_bytes[0x1f1..header_end]);

    let mut cmd_bytes = cmdline.as_bytes().to_vec();
    cmd_bytes.push(0);
    mem.write_slice(CMDLINE_ADDR, &cmd_bytes)?;

    boot_params[0x210] = 0xff;
    boot_params[0x211] |= 0x81;
    boot_params[0x224..0x226].copy_from_slice(&0xfe00u16.to_le_bytes());
    boot_params[0x228..0x22c].copy_from_slice(&(CMDLINE_ADDR as u32).to_le_bytes());

    let (initrd_gpa, initrd_size) = if let Some(path) = initrd_path {
        let initrd_bytes = fs::read(path)?;
        let len = initrd_bytes.len();
        let aligned = (mem.size() as u64).saturating_sub(len as u64) & !0xfff;
        if aligned <= KERNEL_LOAD_ADDR + (payload.len() as u64) {
            return Err(VmmError::Memory(
                "guest RAM is too small to hold both kernel and initrd".into(),
            ));
        }
        mem.write_slice(aligned, &initrd_bytes)?;
        boot_params[0x218..0x21c].copy_from_slice(&(aligned as u32).to_le_bytes());
        boot_params[0x21c..0x220].copy_from_slice(&(len as u32).to_le_bytes());
        (Some(aligned), len)
    } else {
        (None, 0)
    };

    let entries = [
        (0u64, 0x9_fc00u64, 1u32),
        (0x9_fc00, 0x6_0400, 2),
        (
            KERNEL_LOAD_ADDR,
            (mem.size() as u64).saturating_sub(KERNEL_LOAD_ADDR),
            1,
        ),
    ];
    boot_params[0x1e8] = entries.len() as u8;
    for (idx, (addr, size, ty)) in entries.iter().enumerate() {
        let off = 0x2d0 + idx * 20;
        boot_params[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        boot_params[off + 8..off + 16].copy_from_slice(&size.to_le_bytes());
        boot_params[off + 16..off + 20].copy_from_slice(&ty.to_le_bytes());
    }

    mem.write_slice(BOOT_PARAMS_ADDR, &boot_params)?;
    write_gdt_and_page_tables(mem)?;
    Ok(LoadedKernel {
        entry_rip: KERNEL_64BIT_ENTRY,
        boot_params_gpa: BOOT_PARAMS_ADDR,
        kernel_size: payload.len(),
        initrd_gpa,
        initrd_size,
    })
}

pub fn write_gdt_and_page_tables(mem: &GuestMemory) -> Result<()> {
    let gdt: [u64; 4] = [
        0,
        0x00af_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x0000_8900_0000_0067,
    ];
    for (i, &entry) in gdt.iter().enumerate() {
        mem.write_u64(GDT_ADDR + (i as u64) * 8, entry)?;
    }
    mem.write_u64(PML4_ADDR, PDPT_ADDR | 0x03)?;
    for pd_idx in 0u64..4 {
        let pd_addr = PD_BASE_ADDR + pd_idx * 4096;
        mem.write_u64(PDPT_ADDR + pd_idx * 8, pd_addr | 0x03)?;
        for entry_idx in 0u64..512 {
            mem.write_u64(
                pd_addr + entry_idx * 8,
                (pd_idx << 30) | (entry_idx << 21) | 0x83,
            )?;
        }
    }
    Ok(())
}

fn seg(selector: u16, limit: u32, type_: u8, s: u8, l: u8, db: u8, g: u8) -> kvm_segment {
    kvm_segment {
        base: 0,
        limit,
        selector,
        type_,
        present: 1,
        s,
        l,
        db,
        g,
        ..Default::default()
    }
}

pub fn configure_vcpu_for_linux_64bit(
    kvm: &Kvm,
    vcpu: &VcpuFd,
    vcpu_id: u32,
    num_vcpus: u32,
    entry_rip: u64,
    boot_params_gpa: u64,
) -> Result<()> {
    let cpuid = build_vcpu_cpuid(kvm, vcpu_id, num_vcpus, GuestOsFamily::LinuxKvm)?;
    vcpu.set_cpuid2(&cpuid).kvm("KVM_SET_CPUID2")?;

    let mut sregs = vcpu.get_sregs().kvm("KVM_GET_SREGS")?;
    (sregs.gdt.base, sregs.gdt.limit) = (GDT_ADDR, 31);
    (sregs.idt.base, sregs.idt.limit) = (IDT_ADDR, 0);
    sregs.cs = seg(0x08, 0xffff_ffff, 11, 1, 1, 0, 1);
    let data = seg(0x10, 0xffff_ffff, 3, 1, 0, 1, 1);
    (sregs.ds, sregs.es, sregs.fs, sregs.gs, sregs.ss) = (data, data, data, data, data);
    sregs.tr = seg(0x18, 0x67, 11, 0, 0, 0, 0);
    (sregs.cr3, sregs.cr4, sregs.cr0, sregs.efer) = (PML4_ADDR, 0x20, 0x8005_0033, 0x0500);
    vcpu.set_sregs(&sregs).kvm("KVM_SET_SREGS")?;

    vcpu.set_regs(&kvm_regs {
        rip: entry_rip,
        rsi: boot_params_gpa,
        rflags: 0x2,
        ..Default::default()
    })
    .kvm("KVM_SET_REGS")
}
