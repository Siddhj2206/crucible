use std::fs;
use std::path::Path;

use kvm_bindings::{kvm_regs, kvm_segment};
use kvm_ioctls::{Kvm, VcpuFd};

use crate::error::{Result, VmmError};
use crate::kvm::{GuestOsFamily, build_vcpu_cpuid, map_kvm_err};
use crate::memory::GuestMemory;

// Standard x86_64 guest physical memory layout (inspired by Firecracker & crosvm):
pub const GDT_ADDR: u64 = 0x0000_0500;
pub const IDT_ADDR: u64 = 0x0000_0520;
pub const BOOT_PARAMS_ADDR: u64 = 0x0000_7000;
pub const PML4_ADDR: u64 = 0x0000_9000;
pub const PDPT_ADDR: u64 = 0x0000_a000;
pub const PD_BASE_ADDR: u64 = 0x0000_b000; // 4 x 4 KiB PDs -> 4 GiB identity map
pub const CMDLINE_ADDR: u64 = 0x0002_0000;
pub const KERNEL_LOAD_ADDR: u64 = 0x0010_0000; // 1 MiB
pub const KERNEL_64BIT_ENTRY: u64 = KERNEL_LOAD_ADDR + 0x200; // startup_64

/// KVM TSS & identity map addresses in the 32-bit PCI/MMIO hole (below 4 GiB).
pub const KVM_TSS_ADDR: u64 = 0xfffb_d000;
pub const KVM_IDENTITY_MAP_ADDR: u64 = 0xfffb_c000;

const BZIMAGE_MAGIC: u32 = 0x5372_6448; // "HdrS"
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

/// Parsed metadata from an x86_64 Linux `bzImage`.
#[derive(Debug, Clone)]
pub struct LoadedKernel {
    pub entry_rip: u64,
    pub boot_params_gpa: u64,
    pub kernel_size: usize,
    pub initrd_gpa: Option<u64>,
    pub initrd_size: usize,
}

/// Loads an x86_64 Linux `bzImage` (and optional `initrd`) into `GuestMemory`,
/// populates `boot_params` + E820 memory map + kernel command line, and builds
/// 4-level identity page tables and a 64-bit GDT.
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

    // Build zeroed 4 KiB boot_params and copy the kernel's setup_header verbatim.
    let mut boot_params = vec![0u8; 4096];
    let header_end = (0x202usize + usize::from(kernel_bytes[0x201])).min(0x290);
    boot_params[0x1f1..header_end].copy_from_slice(&kernel_bytes[0x1f1..header_end]);

    // Write NUL-terminated command line at CMDLINE_ADDR.
    let mut cmd_bytes = cmdline.as_bytes().to_vec();
    cmd_bytes.push(0);
    mem.write_slice(CMDLINE_ADDR, &cmd_bytes)?;

    // Patch boot_params header fields (x86 boot protocol).
    boot_params[0x210] = 0xff; // type_of_loader = undefined/custom VMM
    boot_params[0x211] |= 0x81; // LOADED_HIGH (bit 0) | CAN_USE_HEAP (bit 7)
    boot_params[0x224..0x226].copy_from_slice(&0xfe00u16.to_le_bytes()); // heap_end_ptr
    boot_params[0x228..0x22c].copy_from_slice(&(CMDLINE_ADDR as u32).to_le_bytes());

    // Optional initrd loaded near top of RAM (4 KiB aligned).
    let (initrd_gpa, initrd_size) = if let Some(path) = initrd_path {
        let initrd_bytes = fs::read(path)?;
        let len = initrd_bytes.len();
        let ram_end = mem.size() as u64;
        let aligned_start = (ram_end.saturating_sub(len as u64)) & !0xfff;
        if aligned_start <= KERNEL_LOAD_ADDR + (payload.len() as u64) {
            return Err(VmmError::Memory(
                "guest RAM is too small to hold both kernel and initrd".into(),
            ));
        }
        mem.write_slice(aligned_start, &initrd_bytes)?;
        boot_params[0x218..0x21c].copy_from_slice(&(aligned_start as u32).to_le_bytes());
        boot_params[0x21c..0x220].copy_from_slice(&(len as u32).to_le_bytes());
        (Some(aligned_start), len)
    } else {
        (None, 0)
    };

    // Populate E820 memory map:
    //  1) Low RAM:  0x0000_0000 .. 0x0009_fc00
    //  2) Reserved: 0x0009_fc00 .. 0x0010_0000 (EBDA / VGA / BIOS hole)
    //  3) Main RAM: 0x0010_0000 .. mem.size()
    let main_ram_size = (mem.size() as u64).saturating_sub(KERNEL_LOAD_ADDR);
    let entries: [(u64, u64, u32); 3] = [
        (0, 0x9_fc00, E820_RAM),
        (0x9_fc00, 0x6_0400, E820_RESERVED),
        (KERNEL_LOAD_ADDR, main_ram_size, E820_RAM),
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

/// Writes a minimal 64-bit GDT and 4-level identity page tables (2 MiB huge pages,
/// covering `0..4 GiB`) into guest physical memory.
pub fn write_gdt_and_page_tables(mem: &GuestMemory) -> Result<()> {
    // GDT entries: null (0x00), 64-bit code (0x08), 64-bit data (0x10), TSS (0x18)
    let gdt: [u64; 4] = [
        0x0000_0000_0000_0000,
        0x00af_9b00_0000_ffff, // 64-bit code segment (L=1, D=0, P=1, S=1, G=1)
        0x00cf_9300_0000_ffff, // 64-bit data segment
        0x0000_8900_0000_0067, // 64-bit available TSS
    ];
    for (i, entry) in gdt.iter().enumerate() {
        mem.write_u64(GDT_ADDR + (i as u64) * 8, *entry)?;
    }

    // PML4[0] -> PDPT (Present | Writable)
    mem.write_u64(PML4_ADDR, PDPT_ADDR | 0x03)?;

    // Map 4 GiB via 4 PDPT entries -> 4 Page Directories (512 x 2 MiB huge pages each)
    for pd_idx in 0u64..4 {
        let pd_addr = PD_BASE_ADDR + pd_idx * 4096;
        mem.write_u64(PDPT_ADDR + pd_idx * 8, pd_addr | 0x03)?;
        for entry_idx in 0u64..512 {
            let phys = (pd_idx << 30) | (entry_idx << 21);
            // Present (0x1) | Writable (0x2) | Page Size 2 MiB (0x80)
            mem.write_u64(pd_addr + entry_idx * 8, phys | 0x83)?;
        }
    }

    Ok(())
}

/// Configures a vCPU with host-supported CPUID, 64-bit long mode segments/control registers,
/// and initial general-purpose registers for Linux `startup_64`.
pub fn configure_vcpu_for_linux_64bit(
    kvm: &Kvm,
    vcpu: &VcpuFd,
    vcpu_id: u32,
    num_vcpus: u32,
    entry_rip: u64,
    boot_params_gpa: u64,
) -> Result<()> {
    let cpuid = build_vcpu_cpuid(kvm, vcpu_id, num_vcpus, GuestOsFamily::LinuxKvm)?;
    vcpu.set_cpuid2(&cpuid)
        .map_err(|e| map_kvm_err("KVM_SET_CPUID2", e))?;

    let mut sregs = vcpu
        .get_sregs()
        .map_err(|e| map_kvm_err("KVM_GET_SREGS", e))?;
    sregs.gdt.base = GDT_ADDR;
    sregs.gdt.limit = 31;
    sregs.idt.base = IDT_ADDR;
    sregs.idt.limit = 0;

    let code_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x08,
        type_: 11, // Execute/Read, accessed
        present: 1,
        dpl: 0,
        db: 0,
        s: 1,
        l: 1, // 64-bit code segment
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let data_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x10,
        type_: 3, // Read/Write, accessed
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let tss_seg = kvm_segment {
        base: 0,
        limit: 0x67,
        selector: 0x18,
        type_: 11, // 64-bit busy TSS
        present: 1,
        dpl: 0,
        db: 0,
        s: 0,
        l: 0,
        g: 0,
        avl: 0,
        unusable: 0,
        padding: 0,
    };

    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.tr = tss_seg;

    // Enable Protected Mode + Paging + PAE + Long Mode Active
    sregs.cr3 = PML4_ADDR;
    sregs.cr4 = 0x20; // PAE
    sregs.cr0 = 0x8005_0033; // PG | AM | WP | NE | ET | MP | PE
    sregs.efer = 0x0000_0500; // LMA | LME
    vcpu.set_sregs(&sregs)
        .map_err(|e| map_kvm_err("KVM_SET_SREGS", e))?;

    let regs = kvm_regs {
        rip: entry_rip,
        rsi: boot_params_gpa,
        rflags: 0x2,
        ..Default::default()
    };
    vcpu.set_regs(&regs)
        .map_err(|e| map_kvm_err("KVM_SET_REGS", e))?;

    Ok(())
}
