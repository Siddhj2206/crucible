use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::boot::{
    KVM_IDENTITY_MAP_ADDR, KVM_TSS_ADDR, configure_vcpu_for_linux_64bit, load_linux_bzimage,
};
use crate::cua::FrameSurface;
use crate::error::{Result, VmmError};
use crate::firmware::{AcpiPm, CMOS_DATA_PORT, CMOS_INDEX_PORT, CmosRtc, FwCfg, OVMF_DEBUG_PORT};
use crate::kvm::{Kvm, KvmRegs, KvmUserspaceMemoryRegion, KvmVcpu, KvmVm, VcpuExit};
use crate::memory::{GuestMemory, HIGH_RAM_START};
use crate::pci::{PciBus, PciInterrupt};
use crate::serial::{COM1_IRQ, COM1_PORT_BASE, COM1_PORT_END, Serial16550};
use crate::virtio::blk::VirtioBlk;
use crate::virtio::gpu::VirtioGpu;
use crate::virtio::{VirtioMmioBus, VirtioRng};

const KVM_MEM_READONLY: u32 = 1 << 1;
const FOUR_GIB: u64 = 0x1_0000_0000;

/// A block device (bootable ISO or virtual disk) attached via VirtIO-PCI (`virtio-blk`).
#[derive(Debug, Clone)]
pub struct DiskSpec {
    pub path: PathBuf,
    pub read_only: bool,
    pub serial: String,
}

/// How the VM boots.
#[derive(Debug, Clone)]
pub enum BootSource {
    /// Direct 64-bit Linux `bzImage` boot (instant startup for agent sandboxes & tests).
    LinuxDirect {
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        cmdline: String,
    },
    /// Raw 16-bit real-mode code loaded at `load_addr` (for unit/self-tests).
    RealModePayload { load_addr: u64, code: Vec<u8> },
    /// UEFI firmware (`OVMF_CODE.fd` + `OVMF_VARS.fd`) mapped right below 4 GiB.
    UefiFirmware { code: PathBuf, vars: PathBuf },
}

/// Configuration for a Crucible native VMM instance.
#[derive(Debug, Clone)]
pub struct VmSpec {
    pub memory_mib: u32,
    pub boot: BootSource,
    pub enable_rng: bool,
    pub enable_gpu: bool,
    pub display_size: (u32, u32),
    pub disks: Vec<DiskSpec>,
}

/// Stop condition for deterministic runs and automated tests.
#[derive(Debug, Clone)]
pub struct RunBudget {
    pub max_exits: u64,
    pub timeout: Duration,
    pub stop_on_serial_contains: Option<String>,
    pub stop_on_firmware_log_contains: Option<String>,
    pub stop_on_first_frame: bool,
    pub trace_firmware_log: bool,
}

impl Default for RunBudget {
    fn default() -> Self {
        Self {
            max_exits: 2_000_000,
            timeout: Duration::from_secs(10),
            stop_on_serial_contains: None,
            stop_on_firmware_log_contains: None,
            stop_on_first_frame: false,
            trace_firmware_log: false,
        }
    }
}

/// Summary returned when `VmmMachine::run` finishes.
#[derive(Debug, Clone)]
pub struct VmRunSummary {
    pub exits: u64,
    pub elapsed: Duration,
    pub stop_reason: StopReason,
    pub serial_output: String,
    pub firmware_log: String,
    pub frame_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Halted,
    Shutdown,
    SerialMatched,
    FirmwareLogMatched,
    FirstFrameRendered,
    MaxExitsReached,
    TimedOut,
}

/// Crucible's native Rust KVM Virtual Machine Monitor instance.
pub struct VmmMachine {
    _kvm: Kvm,
    vm: KvmVm,
    memory: GuestMemory,
    _pflash_code: Option<GuestMemory>,
    _pflash_vars: Option<GuestMemory>,
    vcpu: KvmVcpu,
    serial: Serial16550,
    pci_bus: PciBus,
    cmos: CmosRtc,
    acpi_pm: AcpiPm,
    fw_cfg: FwCfg,
    virtio_bus: VirtioMmioBus,
    firmware_log: Vec<u8>,
    surface: Arc<FrameSurface>,
}

impl VmmMachine {
    /// Creates and initializes a KVM virtual machine from `spec`.
    pub fn create(spec: &VmSpec) -> Result<Self> {
        if spec.memory_mib == 0 {
            return Err(VmmError::Config("memory_mib must be > 0".into()));
        }

        let kvm = Kvm::open()?;
        let vm = kvm.create_vm()?;

        // Standard x86_64 KVM setup: TSS + identity map + in-kernel LAPIC/IOAPIC + PIT2.
        vm.set_tss_addr(KVM_TSS_ADDR)?;
        vm.set_identity_map_addr(KVM_IDENTITY_MAP_ADDR)?;
        vm.create_irqchip()?;
        vm.create_pit2()?;

        let mem_size = (spec.memory_mib as usize) * 1024 * 1024;
        let memory = GuestMemory::new(mem_size)?;

        // Slot 0: Low RAM below 3 GiB PCI MMIO hole.
        let low_region = KvmUserspaceMemoryRegion {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: memory.low_ram_size() as u64,
            userspace_addr: memory.host_addr(),
        };
        #[allow(unsafe_code, reason = "Registering owned GuestMemory slot 0 with KVM")]
        // SAFETY: `memory` is owned by `VmmMachine` for the lifetime of `vm`.
        unsafe {
            vm.set_user_memory_region(low_region)?;
        }

        // Slot 3: High RAM above 4 GiB when memory_mib > 3072.
        if memory.high_ram_size() > 0 {
            let high_region = KvmUserspaceMemoryRegion {
                slot: 3,
                flags: 0,
                guest_phys_addr: HIGH_RAM_START,
                memory_size: memory.high_ram_size() as u64,
                userspace_addr: memory.high_ram_host_addr(),
            };
            #[allow(unsafe_code, reason = "Registering owned GuestMemory slot 3 with KVM")]
            // SAFETY: `memory` is owned by `VmmMachine` for the lifetime of `vm`.
            unsafe {
                vm.set_user_memory_region(high_region)?;
            }
        }

        let vcpu = vm.create_vcpu(0)?;
        let (disp_w, disp_h) = spec.display_size;
        let surface = Arc::new(FrameSurface::new(disp_w.max(64), disp_h.max(64)));

        let mut virtio_bus = VirtioMmioBus::new();
        let mut pci_bus = PciBus::new_q35_modern();

        for disk in &spec.disks {
            let blk = VirtioBlk::open(&disk.path, disk.read_only, &disk.serial)?;
            pci_bus.add_virtio_device(0x01, 0x00, Box::new(blk));
        }
        if spec.enable_gpu {
            let gpu = VirtioGpu::new(disp_w.max(64), disp_h.max(64), Arc::clone(&surface));
            // Class 0x03 / Subclass 0x80 = non-VGA Display Controller (`virtio-gpu-pci`),
            // so OVMF binds `VirtioGpuDxe` directly instead of legacy `QemuVideoDxe`.
            pci_bus.add_virtio_device(0x03, 0x80, Box::new(gpu));
        }
        if spec.enable_rng {
            if matches!(spec.boot, BootSource::LinuxDirect { .. }) {
                virtio_bus.add_device(Box::new(VirtioRng::new()?));
            } else {
                pci_bus.add_virtio_device(0x00, 0xff, Box::new(VirtioRng::new()?));
            }
        }

        let cmos = CmosRtc::new(mem_size as u64);
        let acpi_pm = AcpiPm::new();
        let fw_cfg = FwCfg::new(1, mem_size as u64);
        let mut pflash_code = None;
        let mut pflash_vars = None;

        match &spec.boot {
            BootSource::LinuxDirect {
                kernel,
                initrd,
                cmdline,
            } => {
                let mut full_cmdline = cmdline.clone();
                for arg in virtio_bus.kernel_cmdline_args() {
                    if !full_cmdline.is_empty() {
                        full_cmdline.push(' ');
                    }
                    full_cmdline.push_str(&arg);
                }
                let loaded = load_linux_bzimage(&memory, kernel, initrd.as_deref(), &full_cmdline)?;
                configure_vcpu_for_linux_64bit(
                    &kvm,
                    &vcpu,
                    loaded.entry_rip,
                    loaded.boot_params_gpa,
                )?;
            }
            BootSource::RealModePayload { load_addr, code } => {
                memory.write_slice(*load_addr, code)?;
                let mut sregs = vcpu.get_sregs()?;
                sregs.cs.base = 0;
                sregs.cs.selector = 0;
                vcpu.set_sregs(&sregs)?;
                let regs = KvmRegs {
                    rip: *load_addr,
                    rflags: 0x2,
                    ..Default::default()
                };
                vcpu.set_regs(&regs)?;
            }
            BootSource::UefiFirmware { code, vars } => {
                let code_bytes = fs::read(code)?;
                let vars_bytes = fs::read(vars)?;
                if code_bytes.is_empty() || !code_bytes.len().is_multiple_of(4096) {
                    return Err(VmmError::Config(
                        "OVMF_CODE.fd must be a non-empty multiple of 4096 bytes".into(),
                    ));
                }
                if vars_bytes.is_empty() || !vars_bytes.len().is_multiple_of(4096) {
                    return Err(VmmError::Config(
                        "OVMF_VARS.fd must be a non-empty multiple of 4096 bytes".into(),
                    ));
                }

                let code_gpa = FOUR_GIB - (code_bytes.len() as u64);
                let vars_gpa = code_gpa - (vars_bytes.len() as u64);

                let code_mem = GuestMemory::new(code_bytes.len())?;
                code_mem.write_slice(0, &code_bytes)?;
                let code_region = KvmUserspaceMemoryRegion {
                    slot: 1,
                    flags: KVM_MEM_READONLY,
                    guest_phys_addr: code_gpa,
                    memory_size: code_bytes.len() as u64,
                    userspace_addr: code_mem.host_addr(),
                };
                #[allow(
                    unsafe_code,
                    reason = "Registering OVMF_CODE read-only slot 1 with KVM"
                )]
                // SAFETY: `code_mem` is stored in `VmmMachine` for the lifetime of `vm`.
                unsafe {
                    vm.set_user_memory_region(code_region)?;
                }

                let vars_mem = GuestMemory::new(vars_bytes.len())?;
                vars_mem.write_slice(0, &vars_bytes)?;
                let vars_region = KvmUserspaceMemoryRegion {
                    slot: 2,
                    flags: 0,
                    guest_phys_addr: vars_gpa,
                    memory_size: vars_bytes.len() as u64,
                    userspace_addr: vars_mem.host_addr(),
                };
                #[allow(unsafe_code, reason = "Registering OVMF_VARS writable slot 2 with KVM")]
                // SAFETY: `vars_mem` is stored in `VmmMachine` for the lifetime of `vm`.
                unsafe {
                    vm.set_user_memory_region(vars_region)?;
                }

                pflash_code = Some(code_mem);
                pflash_vars = Some(vars_mem);

                // Pass through host CPUID with per-vCPU APIC IDs (0 for BSP) so OVMF's
                // MpInitLib matches CPUID APIC ID against the in-kernel LAPIC ID.
                let mut cpuid = kvm.supported_cpuid()?;
                for entry in &mut cpuid.entries[..cpuid.nent as usize] {
                    match entry.function {
                        0x01 => {
                            // Clear Initial APIC ID (bits 31:24) -> vCPU 0, set logical count = 1,
                            // and advertise hypervisor presence (ECX bit 31).
                            entry.ebx = (entry.ebx & 0x0000_ffff) | (1 << 16);
                            entry.ecx |= 1 << 31;
                        }
                        0x0b | 0x1f => {
                            // Extended Topology Enumeration: x2APIC ID = 0 for BSP.
                            entry.edx = 0;
                        }
                        _ => {}
                    }
                }
                vcpu.set_cpuid2(&cpuid)?;

                // Standard x86 reset vector at 0xFFFF_FFF0 (inside OVMF_CODE.fd).
                let mut sregs = vcpu.get_sregs()?;
                sregs.cs.selector = 0xf000;
                sregs.cs.base = 0xffff_0000;
                vcpu.set_sregs(&sregs)?;

                let regs = KvmRegs {
                    rip: 0xfff0,
                    rflags: 0x2,
                    ..Default::default()
                };
                vcpu.set_regs(&regs)?;
            }
        }

        Ok(Self {
            _kvm: kvm,
            vm,
            memory,
            _pflash_code: pflash_code,
            _pflash_vars: pflash_vars,
            vcpu,
            serial: Serial16550::new(),
            pci_bus,
            cmos,
            acpi_pm,
            fw_cfg,
            virtio_bus,
            firmware_log: Vec::new(),
            surface,
        })
    }

    pub fn surface(&self) -> Arc<FrameSurface> {
        Arc::clone(&self.surface)
    }

    pub fn serial_output(&self) -> String {
        self.serial.output_string()
    }

    pub fn firmware_log(&self) -> String {
        String::from_utf8_lossy(&self.firmware_log).into_owned()
    }

    /// Runs the vCPU loop until halt, shutdown, serial/firmware match, or budget exhaustion.
    pub fn run(&mut self, budget: &RunBudget) -> Result<VmRunSummary> {
        let start = Instant::now();
        let mut exits = 0u64;

        let stop_reason = loop {
            if exits >= budget.max_exits {
                break StopReason::MaxExitsReached;
            }
            if start.elapsed() >= budget.timeout {
                break StopReason::TimedOut;
            }

            let exit = self.vcpu.run()?;
            exits += 1;

            match exit {
                VcpuExit::IoOut { port, data } => {
                    if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
                        for &byte in data {
                            if self.serial.write(port - COM1_PORT_BASE, byte) {
                                let _ = self.vm.pulse_irq(COM1_IRQ);
                            }
                        }
                        if let Some(needle) = &budget.stop_on_serial_contains
                            && self.serial.output_string().contains(needle)
                        {
                            break StopReason::SerialMatched;
                        }
                    } else if port == OVMF_DEBUG_PORT {
                        self.firmware_log.extend_from_slice(data);
                        if budget.trace_firmware_log {
                            eprint!("{}", String::from_utf8_lossy(data));
                        }
                        if let Some(needle) = &budget.stop_on_firmware_log_contains
                            && self.firmware_log().contains(needle)
                        {
                            break StopReason::FirmwareLogMatched;
                        }
                    } else if port == CMOS_INDEX_PORT || port == CMOS_DATA_PORT {
                        for &byte in data {
                            self.cmos.write(port, byte);
                        }
                    } else if self.pci_bus.io_write(port, data)
                        || self.fw_cfg.io_write(port, data, &self.memory)?
                    {
                        // Handled by PCI config or fw_cfg.
                    } else {
                        let (handled, shutdown) = self.acpi_pm.write(port, data);
                        if handled && shutdown {
                            break StopReason::Shutdown;
                        }
                        if port == 0x64 && data.first() == Some(&0xfe) {
                            break StopReason::Shutdown;
                        }
                    }
                }
                VcpuExit::IoIn { port, data } => {
                    if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
                        for byte in data.iter_mut() {
                            *byte = self.serial.read(port - COM1_PORT_BASE);
                        }
                    } else if port == OVMF_DEBUG_PORT {
                        data.fill(0xe9); // OVMF debugcon presence signature
                    } else if port == CMOS_INDEX_PORT || port == CMOS_DATA_PORT {
                        for byte in data.iter_mut() {
                            *byte = self.cmos.read(port);
                        }
                    } else if self.pci_bus.io_read(port, data)
                        || self.acpi_pm.read(port, data)
                        || self.fw_cfg.io_read(port, data)
                    {
                        // Handled by PCI config, ACPI PM, or fw_cfg.
                    } else {
                        data.fill(0xff);
                    }
                }
                VcpuExit::MmioRead { addr, data } => {
                    if !self.pci_bus.ecam_read(addr, data)
                        && !self.pci_bus.mmio_read(addr, data)
                        && !self.virtio_bus.read(addr, data)
                    {
                        data.fill(0xff);
                    }
                }
                VcpuExit::MmioWrite { addr, data } => {
                    if !self.pci_bus.ecam_write(addr, data) {
                        let (handled, pci_irq) =
                            self.pci_bus.mmio_write(addr, data, &self.memory)?;
                        if handled {
                            if let Some(irq) = pci_irq {
                                match irq {
                                    PciInterrupt::Msi { addr, data } => {
                                        let _ = self.vm.signal_msi(addr, data);
                                    }
                                    PciInterrupt::Intx(gsi) => {
                                        let _ = self.vm.pulse_irq(gsi);
                                    }
                                }
                            }
                            if budget.stop_on_first_frame
                                && self.surface.snapshot_meta().generation > 0
                            {
                                break StopReason::FirstFrameRendered;
                            }
                        } else if let Some(irq) = self.virtio_bus.write(addr, data, &self.memory)? {
                            let _ = self.vm.pulse_irq(irq);
                        }
                    }
                }
                VcpuExit::Hlt => break StopReason::Halted,
                VcpuExit::Shutdown | VcpuExit::SystemEvent { .. } => break StopReason::Shutdown,
                VcpuExit::Intr => continue,
                VcpuExit::FailEntry { reason, cpu } => {
                    return Err(VmmError::VcpuFailEntry { reason, cpu });
                }
                VcpuExit::InternalError { suberror } => {
                    return Err(VmmError::VcpuInternalError { suberror });
                }
                VcpuExit::Unknown(_) => continue,
            }
        };

        Ok(VmRunSummary {
            exits,
            elapsed: start.elapsed(),
            stop_reason,
            serial_output: self.serial.output_string(),
            firmware_log: self.firmware_log(),
            frame_generation: self.surface.snapshot_meta().generation,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn kvm_runs_real_x86_payload_and_streams_serial() {
        if !Path::new("/dev/kvm").exists() {
            return;
        }

        let code: Vec<u8> = vec![
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb0, b'O', // mov al, 'O'
            0xee, // out dx, al
            0xb0, b'K', // mov al, 'K'
            0xee, // out dx, al
            0xb0, b'\n', // mov al, '\n'
            0xee,  // out dx, al
            0xb0, 0xfe, // mov al, 0xfe
            0xe6, 0x64, // out 0x64, al
        ];

        let mut vm = VmmMachine::create(&VmSpec {
            memory_mib: 16,
            boot: BootSource::RealModePayload {
                load_addr: 0x1000,
                code,
            },
            enable_rng: false,
            enable_gpu: false,
            display_size: (1280, 720),
            disks: Vec::new(),
        })
        .expect("create KVM VM");

        let summary = vm.run(&RunBudget::default()).expect("run VM");
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
        assert_eq!(summary.serial_output, "OK\n");
    }

    #[test]
    fn kvm_boots_real_host_linux_kernel_to_serial_console() {
        if !Path::new("/dev/kvm").exists() {
            return;
        }
        let Some(kernel_path) = find_host_vmlinuz() else {
            return;
        };

        let mut vm = VmmMachine::create(&VmSpec {
            memory_mib: 512,
            boot: BootSource::LinuxDirect {
                kernel: kernel_path,
                initrd: None,
                cmdline: "console=ttyS0 earlyprintk=ttyS0,keep nokaslr noapic reboot=k panic=1"
                    .into(),
            },
            enable_rng: true,
            enable_gpu: false,
            display_size: (1280, 720),
            disks: Vec::new(),
        })
        .expect("create Linux KVM VM");

        let summary = vm
            .run(&RunBudget {
                max_exits: 500_000,
                timeout: Duration::from_secs(5),
                stop_on_serial_contains: Some("Linux version".into()),
                stop_on_firmware_log_contains: None,
                stop_on_first_frame: false,
                trace_firmware_log: false,
            })
            .expect("boot real Linux kernel on KVM");

        assert_eq!(
            summary.stop_reason,
            StopReason::SerialMatched,
            "expected Linux banner on COM1, got: {:?}",
            summary.serial_output
        );
        assert!(summary.serial_output.contains("Linux version"));
    }

    #[test]
    fn kvm_boots_real_ovmf_uefi_with_virtio_gpu_and_iso_disk() {
        if !Path::new("/dev/kvm").exists() {
            return;
        }
        let Some((code_path, vars_path)) = find_host_ovmf() else {
            return;
        };

        let mut disks = Vec::new();
        if let Some(iso) = find_host_iso() {
            disks.push(DiskSpec {
                path: iso,
                read_only: true,
                serial: "crucible-iso".into(),
            });
        }

        let mut vm = VmmMachine::create(&VmSpec {
            memory_mib: 1024,
            boot: BootSource::UefiFirmware {
                code: code_path,
                vars: vars_path,
            },
            enable_rng: true,
            enable_gpu: true,
            display_size: (1280, 720),
            disks,
        })
        .expect("create UEFI KVM VM with VirtIO-GPU & VirtIO-BLK");

        let summary = vm
            .run(&RunBudget {
                max_exits: 5_000_000,
                timeout: Duration::from_secs(10),
                stop_on_serial_contains: None,
                stop_on_firmware_log_contains: None,
                stop_on_first_frame: true,
                trace_firmware_log: false,
            })
            .expect("boot OVMF UEFI firmware on KVM");

        assert_eq!(
            summary.stop_reason,
            StopReason::FirstFrameRendered,
            "expected OVMF VirtIO-GPU GOP to flush a live frame, got {:?}\nframe_gen={}\nfirmware_log (tail):\n{}",
            summary.stop_reason,
            summary.frame_generation,
            &summary.firmware_log[summary.firmware_log.len().saturating_sub(2000)..]
        );
        assert!(summary.frame_generation >= 1);
        assert!(
            summary
                .firmware_log
                .contains("InstallQemuFwCfgTables: installed 3 tables")
        );
        assert!(
            summary
                .firmware_log
                .contains("VirtioGpuDriverBindingStart: produced GOP")
        );
    }

    fn find_host_vmlinuz() -> Option<PathBuf> {
        let entries = fs::read_dir("/usr/lib/modules").ok()?;
        for entry in entries.flatten() {
            let candidate = entry.path().join("vmlinuz");
            if candidate.is_file() && fs::File::open(&candidate).is_ok() {
                return Some(candidate);
            }
        }
        None
    }

    fn find_host_iso() -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        let candidate = PathBuf::from(home).join("Downloads/mercury-live-x86_64.iso");
        candidate.is_file().then_some(candidate)
    }

    fn find_host_ovmf() -> Option<(PathBuf, PathBuf)> {
        let home = std::env::var("HOME").ok();
        let mut candidates = vec![
            (
                PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.fd"),
                PathBuf::from("/usr/share/edk2/ovmf/OVMF_VARS.fd"),
            ),
            (
                PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"),
                PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd"),
            ),
        ];
        if let Some(h) = home {
            let nix_dir = PathBuf::from(h).join(".nix-profile/share/qemu");
            candidates.insert(
                0,
                (
                    nix_dir.join("edk2-x86_64-code.fd"),
                    nix_dir.join("edk2-i386-vars.fd"),
                ),
            );
        }
        candidates
            .into_iter()
            .find(|(code, vars)| code.is_file() && vars.is_file())
    }
}
