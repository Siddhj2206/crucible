#![allow(unsafe_code, reason = "Audited /dev/kvm kernel ioctl ABI boundary")]

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use crate::error::{Result, VmmError};

const KVM_API_VERSION: i32 = 12;

// Linux ioctl direction/encoding helpers (x86_64)
const IOC_NONE: libc::c_ulong = 0;
const IOC_WRITE: libc::c_ulong = 1;
const IOC_READ: libc::c_ulong = 2;

const fn ioc(
    dir: libc::c_ulong,
    ty: libc::c_ulong,
    nr: libc::c_ulong,
    size: usize,
) -> libc::c_ulong {
    (dir << 30) | (ty << 8) | nr | ((size as libc::c_ulong) << 16)
}

const KVMIO: libc::c_ulong = 0xAE;

const KVM_GET_API_VERSION: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x00, 0);
const KVM_CREATE_VM: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x01, 0);
const KVM_CHECK_EXTENSION: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x03, 0);
const KVM_GET_VCPU_MMAP_SIZE: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x04, 0);
const KVM_GET_SUPPORTED_CPUID: libc::c_ulong = ioc(
    IOC_READ | IOC_WRITE,
    KVMIO,
    0x05,
    std::mem::size_of::<KvmCpuid2Header>(),
);
const KVM_CREATE_VCPU: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x41, 0);
const KVM_SET_USER_MEMORY_REGION: libc::c_ulong = ioc(
    IOC_WRITE,
    KVMIO,
    0x46,
    std::mem::size_of::<KvmUserspaceMemoryRegion>(),
);
const KVM_SET_TSS_ADDR: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x47, 0);
const KVM_SET_IDENTITY_MAP_ADDR: libc::c_ulong =
    ioc(IOC_WRITE, KVMIO, 0x48, std::mem::size_of::<u64>());
const KVM_CREATE_IRQCHIP: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x60, 0);
const KVM_IRQ_LINE: libc::c_ulong = ioc(IOC_WRITE, KVMIO, 0x61, std::mem::size_of::<KvmIrqLevel>());
const KVM_IRQFD: libc::c_ulong = ioc(IOC_WRITE, KVMIO, 0x76, std::mem::size_of::<KvmIrqfd>());
const KVM_CREATE_PIT2: libc::c_ulong =
    ioc(IOC_WRITE, KVMIO, 0x77, std::mem::size_of::<KvmPitConfig>());
const KVM_IOEVENTFD: libc::c_ulong =
    ioc(IOC_WRITE, KVMIO, 0x79, std::mem::size_of::<KvmIoeventfd>());
const KVM_RUN: libc::c_ulong = ioc(IOC_NONE, KVMIO, 0x80, 0);
const KVM_GET_REGS: libc::c_ulong = ioc(IOC_READ, KVMIO, 0x81, std::mem::size_of::<KvmRegs>());
const KVM_SET_REGS: libc::c_ulong = ioc(IOC_WRITE, KVMIO, 0x82, std::mem::size_of::<KvmRegs>());
const KVM_GET_SREGS: libc::c_ulong = ioc(IOC_READ, KVMIO, 0x83, std::mem::size_of::<KvmSregs>());
const KVM_SET_SREGS: libc::c_ulong = ioc(IOC_WRITE, KVMIO, 0x84, std::mem::size_of::<KvmSregs>());
const KVM_SET_CPUID2: libc::c_ulong = ioc(
    IOC_WRITE,
    KVMIO,
    0x90,
    std::mem::size_of::<KvmCpuid2Header>(),
);
const KVM_SIGNAL_MSI: libc::c_ulong = ioc(IOC_WRITE, KVMIO, 0xa5, std::mem::size_of::<KvmMsi>());

// KVM exit reasons
const KVM_EXIT_IO: u32 = 2;
const KVM_EXIT_HLT: u32 = 5;
const KVM_EXIT_MMIO: u32 = 6;
const KVM_EXIT_SHUTDOWN: u32 = 8;
const KVM_EXIT_FAIL_ENTRY: u32 = 9;
const KVM_EXIT_INTR: u32 = 10;
const KVM_EXIT_INTERNAL_ERROR: u32 = 17;
const KVM_EXIT_SYSTEM_EVENT: u32 = 24;

const KVM_EXIT_IO_IN: u8 = 0;
const KVM_EXIT_IO_OUT: u8 = 1;

pub const KVM_PIT_SPEAKER_DUMMY: u32 = 1;
pub const KVM_IOEVENTFD_FLAG_DATAMATCH: u32 = 1 << 0;
pub const KVM_IOEVENTFD_FLAG_PIO: u32 = 1 << 1;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KvmPitConfig {
    pub flags: u32,
    pub pad: [u32; 15],
}

impl Default for KvmPitConfig {
    fn default() -> Self {
        Self {
            flags: KVM_PIT_SPEAKER_DUMMY,
            pad: [0; 15],
        }
    }
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmIrqLevel {
    pub irq: u32,
    pub level: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KvmIoeventfd {
    pub datamatch: u64,
    pub addr: u64,
    pub len: u32,
    pub fd: i32,
    pub flags: u32,
    pub pad: [u8; 36],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmIrqfd {
    pub fd: u32,
    pub gsi: u32,
    pub flags: u32,
    pub resamplefd: u32,
    pub pad: [u8; 16],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmMsi {
    pub address_lo: u32,
    pub address_hi: u32,
    pub data: u32,
    pub flags: u32,
    pub devid: u32,
    pub pad: [u8; 12],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmDtable {
    pub base: u64,
    pub limit: u16,
    pub padding: [u16; 3],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmSregs {
    pub cs: KvmSegment,
    pub ds: KvmSegment,
    pub es: KvmSegment,
    pub fs: KvmSegment,
    pub gs: KvmSegment,
    pub ss: KvmSegment,
    pub tr: KvmSegment,
    pub ldt: KvmSegment,
    pub gdt: KvmDtable,
    pub idt: KvmDtable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct KvmCpuidEntry2 {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub padding: [u32; 3],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct KvmCpuid2Header {
    nent: u32,
    padding: u32,
}

const MAX_CPUID_ENTRIES: usize = 256;

#[repr(C)]
#[derive(Debug, Clone)]
pub struct KvmCpuid2 {
    pub nent: u32,
    pub padding: u32,
    pub entries: [KvmCpuidEntry2; MAX_CPUID_ENTRIES],
}

impl Default for KvmCpuid2 {
    fn default() -> Self {
        Self {
            nent: MAX_CPUID_ENTRIES as u32,
            padding: 0,
            entries: [KvmCpuidEntry2::default(); MAX_CPUID_ENTRIES],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunHeader {
    request_interrupt_window: u8,
    immediate_exit: u8,
    padding1: [u8; 6],
    exit_reason: u32,
    ready_for_interrupt_injection: u8,
    if_flag: u8,
    flags: u16,
    cr8: u64,
    apic_base: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunIo {
    direction: u8,
    size: u8,
    port: u16,
    count: u32,
    data_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunMmio {
    phys_addr: u64,
    data: [u8; 8],
    len: u32,
    is_write: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunFailEntry {
    hardware_entry_failure_reason: u64,
    cpu: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunInternal {
    suberror: u32,
    ndata: u32,
    data: [u64; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KvmRunSystemEvent {
    type_: u32,
    ndata: u32,
    data: [u64; 16],
}

/// Safe Rust representation of a single `KVM_RUN` vCPU exit.
#[derive(Debug)]
pub enum VcpuExit<'a> {
    IoIn { port: u16, data: &'a mut [u8] },
    IoOut { port: u16, data: &'a [u8] },
    MmioRead { addr: u64, data: &'a mut [u8] },
    MmioWrite { addr: u64, data: &'a [u8] },
    Hlt,
    Shutdown,
    Intr,
    SystemEvent { event_type: u32 },
    FailEntry { reason: u64, cpu: u32 },
    InternalError { suberror: u32 },
    Unknown(u32),
}

fn ioctl_ret(op: &'static str, ret: libc::c_int) -> Result<libc::c_int> {
    if ret < 0 {
        Err(VmmError::KvmIoctl {
            op,
            source: io::Error::last_os_error(),
        })
    } else {
        Ok(ret)
    }
}

/// Handle to `/dev/kvm`.
pub struct Kvm {
    fd: OwnedFd,
}

impl Kvm {
    pub fn open() -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(VmmError::KvmOpen)?;
        let fd = OwnedFd::from(file);

        // SAFETY: `fd` is a valid open `/dev/kvm` descriptor; `KVM_GET_API_VERSION` takes no arg.
        let version = ioctl_ret("KVM_GET_API_VERSION", unsafe {
            libc::ioctl(fd.as_raw_fd(), KVM_GET_API_VERSION, 0)
        })?;
        if version != KVM_API_VERSION {
            return Err(VmmError::UnsupportedKvmApi(version));
        }

        Ok(Self { fd })
    }

    pub fn check_extension(&self, cap: i32) -> Result<i32> {
        // SAFETY: `self.fd` is a valid `/dev/kvm` fd and `KVM_CHECK_EXTENSION` takes an integer cap.
        ioctl_ret("KVM_CHECK_EXTENSION", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_CHECK_EXTENSION, cap)
        })
    }

    pub fn vcpu_mmap_size(&self) -> Result<usize> {
        // SAFETY: `self.fd` is a valid `/dev/kvm` fd and `KVM_GET_VCPU_MMAP_SIZE` takes no arg.
        let size = ioctl_ret("KVM_GET_VCPU_MMAP_SIZE", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0)
        })?;
        usize::try_from(size)
            .map_err(|_| VmmError::Config(format!("invalid vcpu mmap size: {size}")))
    }

    pub fn supported_cpuid(&self) -> Result<KvmCpuid2> {
        let mut cpuid = KvmCpuid2::default();
        // SAFETY: `cpuid` is a properly sized `KvmCpuid2` with `nent = MAX_CPUID_ENTRIES`.
        ioctl_ret("KVM_GET_SUPPORTED_CPUID", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_GET_SUPPORTED_CPUID,
                &mut cpuid as *mut KvmCpuid2,
            )
        })?;
        Ok(cpuid)
    }

    pub fn create_vm(&self) -> Result<KvmVm> {
        let vcpu_mmap_size = self.vcpu_mmap_size()?;
        // SAFETY: `self.fd` is a valid `/dev/kvm` fd; `KVM_CREATE_VM` with 0 returns a new VM fd.
        let raw = ioctl_ret("KVM_CREATE_VM", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_CREATE_VM, 0)
        })?;
        // SAFETY: `raw` is a newly created valid fd returned by `KVM_CREATE_VM`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(KvmVm { fd, vcpu_mmap_size })
    }
}

/// Handle to a KVM virtual machine instance.
pub struct KvmVm {
    fd: OwnedFd,
    vcpu_mmap_size: usize,
}

impl KvmVm {
    pub fn set_tss_addr(&self, addr: u64) -> Result<()> {
        // SAFETY: `self.fd` is a valid KVM VM fd; `KVM_SET_TSS_ADDR` takes a guest physical address.
        ioctl_ret("KVM_SET_TSS_ADDR", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_SET_TSS_ADDR, addr as libc::c_ulong)
        })?;
        Ok(())
    }

    pub fn set_identity_map_addr(&self, addr: u64) -> Result<()> {
        // SAFETY: `addr` points to a valid u64 for `KVM_SET_IDENTITY_MAP_ADDR`.
        ioctl_ret("KVM_SET_IDENTITY_MAP_ADDR", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_SET_IDENTITY_MAP_ADDR,
                &addr as *const u64,
            )
        })?;
        Ok(())
    }

    pub fn create_irqchip(&self) -> Result<()> {
        // SAFETY: `self.fd` is a valid KVM VM fd; `KVM_CREATE_IRQCHIP` takes no arguments.
        ioctl_ret("KVM_CREATE_IRQCHIP", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_CREATE_IRQCHIP, 0)
        })?;
        Ok(())
    }

    pub fn create_pit2(&self) -> Result<()> {
        let cfg = KvmPitConfig::default();
        // SAFETY: `cfg` is a valid `KvmPitConfig` struct passed to `KVM_CREATE_PIT2`.
        ioctl_ret("KVM_CREATE_PIT2", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_CREATE_PIT2,
                &cfg as *const KvmPitConfig,
            )
        })?;
        Ok(())
    }

    /// Registers a guest physical memory slot backed by a host userspace pointer.
    ///
    /// # Safety
    /// The caller must guarantee the memory range `[userspace_addr, userspace_addr + memory_size)`
    /// remains valid and mapped for the lifetime of this VM (or until the slot is unmapped).
    pub unsafe fn set_user_memory_region(&self, region: KvmUserspaceMemoryRegion) -> Result<()> {
        // SAFETY: Caller upholds lifetime of `region.userspace_addr` for `region.memory_size`.
        ioctl_ret("KVM_SET_USER_MEMORY_REGION", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                &region as *const KvmUserspaceMemoryRegion,
            )
        })?;
        Ok(())
    }

    pub fn set_irq_line(&self, irq: u32, active: bool) -> Result<()> {
        let level = KvmIrqLevel {
            irq,
            level: u32::from(active),
        };
        // SAFETY: `level` is a valid `KvmIrqLevel` struct for `KVM_IRQ_LINE`.
        ioctl_ret("KVM_IRQ_LINE", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_IRQ_LINE,
                &level as *const KvmIrqLevel,
            )
        })?;
        Ok(())
    }

    /// Pulses an edge-triggered IRQ line (high then low).
    pub fn pulse_irq(&self, irq: u32) -> Result<()> {
        self.set_irq_line(irq, true)?;
        self.set_irq_line(irq, false)
    }

    pub fn register_ioeventfd(&self, fd: RawFd, addr: u64, len: u32, flags: u32) -> Result<()> {
        let req = KvmIoeventfd {
            datamatch: 0,
            addr,
            len,
            fd,
            flags,
            pad: [0; 36],
        };
        // SAFETY: `req` is a valid `KvmIoeventfd` struct for `KVM_IOEVENTFD`.
        ioctl_ret("KVM_IOEVENTFD", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_IOEVENTFD,
                &req as *const KvmIoeventfd,
            )
        })?;
        Ok(())
    }

    pub fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<()> {
        let req = KvmIrqfd {
            fd: fd as u32,
            gsi,
            flags: 0,
            resamplefd: 0,
            pad: [0; 16],
        };
        // SAFETY: `req` is a valid `KvmIrqfd` struct for `KVM_IRQFD`.
        ioctl_ret("KVM_IRQFD", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_IRQFD, &req as *const KvmIrqfd)
        })?;
        Ok(())
    }

    /// Injects an MSI/MSI-X message directly into the in-kernel LAPIC (`KVM_SIGNAL_MSI`).
    pub fn signal_msi(&self, addr: u64, data: u32) -> Result<()> {
        let req = KvmMsi {
            address_lo: addr as u32,
            address_hi: (addr >> 32) as u32,
            data,
            flags: 0,
            devid: 0,
            pad: [0; 12],
        };
        // SAFETY: `req` is a valid `KvmMsi` struct for `KVM_SIGNAL_MSI`.
        ioctl_ret("KVM_SIGNAL_MSI", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_SIGNAL_MSI, &req as *const KvmMsi)
        })?;
        Ok(())
    }

    pub fn create_vcpu(&self, id: u32) -> Result<KvmVcpu> {
        // SAFETY: `self.fd` is a valid KVM VM fd; `KVM_CREATE_VCPU` returns a vCPU fd.
        let raw = ioctl_ret("KVM_CREATE_VCPU", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_CREATE_VCPU, id as libc::c_ulong)
        })?;
        // SAFETY: `raw` is a newly created vCPU fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        // SAFETY: `fd` is a valid vCPU fd and `self.vcpu_mmap_size` came from `KVM_GET_VCPU_MMAP_SIZE`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.vcpu_mmap_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(VmmError::KvmIoctl {
                op: "mmap(kvm_run)",
                source: io::Error::last_os_error(),
            });
        }

        Ok(KvmVcpu {
            fd,
            run_ptr: ptr.cast::<u8>(),
            run_size: self.vcpu_mmap_size,
        })
    }
}

/// Handle to a single KVM vCPU and its mmapped `kvm_run` shared page.
pub struct KvmVcpu {
    fd: OwnedFd,
    run_ptr: *mut u8,
    run_size: usize,
}

// SAFETY: A `KvmVcpu` owns its fd and mmap exclusively; it can be moved to a dedicated vCPU thread.
unsafe impl Send for KvmVcpu {}

impl Drop for KvmVcpu {
    fn drop(&mut self) {
        // SAFETY: `self.run_ptr` was mmapped with `self.run_size` bytes in `create_vcpu`.
        unsafe {
            let _ = libc::munmap(self.run_ptr.cast::<libc::c_void>(), self.run_size);
        }
    }
}

impl KvmVcpu {
    pub fn get_regs(&self) -> Result<KvmRegs> {
        let mut regs = KvmRegs::default();
        // SAFETY: `regs` is a valid `KvmRegs` buffer for `KVM_GET_REGS`.
        ioctl_ret("KVM_GET_REGS", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_GET_REGS, &mut regs as *mut KvmRegs)
        })?;
        Ok(regs)
    }

    pub fn set_regs(&self, regs: &KvmRegs) -> Result<()> {
        // SAFETY: `regs` is a valid `KvmRegs` struct for `KVM_SET_REGS`.
        ioctl_ret("KVM_SET_REGS", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_SET_REGS, regs as *const KvmRegs)
        })?;
        Ok(())
    }

    pub fn get_sregs(&self) -> Result<KvmSregs> {
        let mut sregs = KvmSregs::default();
        // SAFETY: `sregs` is a valid `KvmSregs` buffer for `KVM_GET_SREGS`.
        ioctl_ret("KVM_GET_SREGS", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_GET_SREGS,
                &mut sregs as *mut KvmSregs,
            )
        })?;
        Ok(sregs)
    }

    pub fn set_sregs(&self, sregs: &KvmSregs) -> Result<()> {
        // SAFETY: `sregs` is a valid `KvmSregs` struct for `KVM_SET_SREGS`.
        ioctl_ret("KVM_SET_SREGS", unsafe {
            libc::ioctl(self.fd.as_raw_fd(), KVM_SET_SREGS, sregs as *const KvmSregs)
        })?;
        Ok(())
    }

    pub fn set_cpuid2(&self, cpuid: &KvmCpuid2) -> Result<()> {
        // SAFETY: `cpuid` is a valid `KvmCpuid2` struct with `nent <= MAX_CPUID_ENTRIES`.
        ioctl_ret("KVM_SET_CPUID2", unsafe {
            libc::ioctl(
                self.fd.as_raw_fd(),
                KVM_SET_CPUID2,
                cpuid as *const KvmCpuid2,
            )
        })?;
        Ok(())
    }

    /// Runs the vCPU until the next KVM exit and returns a safe borrowed view into `kvm_run`.
    pub fn run(&mut self) -> Result<VcpuExit<'_>> {
        // SAFETY: `self.fd` is a valid vCPU fd and `&mut self` guarantees exclusive access to `run_ptr`.
        let ret = unsafe { libc::ioctl(self.fd.as_raw_fd(), KVM_RUN, 0) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(VcpuExit::Intr);
            }
            return Err(VmmError::KvmIoctl {
                op: "KVM_RUN",
                source: err,
            });
        }

        // SAFETY: `self.run_ptr` is mapped for at least `size_of::<KvmRunHeader>() + 256` bytes.
        let header = unsafe { *self.run_ptr.cast::<KvmRunHeader>() };
        // SAFETY: The exit union begins immediately after `KvmRunHeader` (offset 32 on x86_64).
        let union_ptr = unsafe { self.run_ptr.add(std::mem::size_of::<KvmRunHeader>()) };

        match header.exit_reason {
            KVM_EXIT_IO => {
                // SAFETY: `exit_reason == KVM_EXIT_IO` means the union holds `KvmRunIo`.
                let io_exit = unsafe { *union_ptr.cast::<KvmRunIo>() };
                let total_len = usize::from(io_exit.size) * (io_exit.count as usize);
                let offset = io_exit.data_offset as usize;
                if offset + total_len > self.run_size {
                    return Err(VmmError::Memory(format!(
                        "KVM_EXIT_IO data out of bounds: offset={offset}, len={total_len}"
                    )));
                }
                // SAFETY: Bounds checked against `self.run_size`; `&mut self` guarantees exclusivity.
                let slice =
                    unsafe { std::slice::from_raw_parts_mut(self.run_ptr.add(offset), total_len) };
                match io_exit.direction {
                    KVM_EXIT_IO_IN => Ok(VcpuExit::IoIn {
                        port: io_exit.port,
                        data: slice,
                    }),
                    KVM_EXIT_IO_OUT => Ok(VcpuExit::IoOut {
                        port: io_exit.port,
                        data: slice,
                    }),
                    _ => Ok(VcpuExit::Unknown(header.exit_reason)),
                }
            }
            KVM_EXIT_MMIO => {
                // SAFETY: `exit_reason == KVM_EXIT_MMIO` means the union holds `KvmRunMmio`.
                let mmio = unsafe { &mut *union_ptr.cast::<KvmRunMmio>() };
                let len = (mmio.len as usize).min(8);
                if mmio.is_write != 0 {
                    Ok(VcpuExit::MmioWrite {
                        addr: mmio.phys_addr,
                        data: &mmio.data[..len],
                    })
                } else {
                    Ok(VcpuExit::MmioRead {
                        addr: mmio.phys_addr,
                        data: &mut mmio.data[..len],
                    })
                }
            }
            KVM_EXIT_HLT => Ok(VcpuExit::Hlt),
            KVM_EXIT_SHUTDOWN => Ok(VcpuExit::Shutdown),
            KVM_EXIT_INTR => Ok(VcpuExit::Intr),
            KVM_EXIT_SYSTEM_EVENT => {
                // SAFETY: `exit_reason == KVM_EXIT_SYSTEM_EVENT` means the union holds `KvmRunSystemEvent`.
                let ev = unsafe { *union_ptr.cast::<KvmRunSystemEvent>() };
                Ok(VcpuExit::SystemEvent {
                    event_type: ev.type_,
                })
            }
            KVM_EXIT_FAIL_ENTRY => {
                // SAFETY: `exit_reason == KVM_EXIT_FAIL_ENTRY` means the union holds `KvmRunFailEntry`.
                let fail = unsafe { *union_ptr.cast::<KvmRunFailEntry>() };
                Ok(VcpuExit::FailEntry {
                    reason: fail.hardware_entry_failure_reason,
                    cpu: fail.cpu,
                })
            }
            KVM_EXIT_INTERNAL_ERROR => {
                // SAFETY: `exit_reason == KVM_EXIT_INTERNAL_ERROR` means the union holds `KvmRunInternal`.
                let internal = unsafe { *union_ptr.cast::<KvmRunInternal>() };
                Ok(VcpuExit::InternalError {
                    suberror: internal.suberror,
                })
            }
            other => Ok(VcpuExit::Unknown(other)),
        }
    }
}
