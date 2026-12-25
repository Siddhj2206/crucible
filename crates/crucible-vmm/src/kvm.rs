//! Thin KVM helper layer built on `rust-vmm`'s `kvm-ioctls` and `kvm-bindings`.
//!
//! Provides:
//! - `IrqRouter`: manages `KVM_SET_GSI_ROUTING`, `KVM_IRQFD` (MSI-X fast path),
//!   `KVM_IOEVENTFD` (zero-exit VirtIO queue kicks), and INTx / direct MSI injection.
//! - `GuestOsFamily` + `configure_vcpu_cpuid`: per-vCPU SMP APIC topology (`0x01`, `0x0B`, `0x1F`)
//!   with reserved Hyper-V enlightenment namespace (`0x4000_0000+`) for future Windows 11 support.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use kvm_bindings::{
    CpuId, KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_IRQCHIP_IOAPIC,
    KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KvmIrqRouting, kvm_irq_routing_entry, kvm_msi,
};
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VmFd};
use vmm_sys_util::eventfd::EventFd;

use crate::error::{Result, VmmError};

/// First dynamic GSI reserved for MSI/MSI-X `irqfd` routes (GSIs `0..24` belong to PIC/IOAPIC).
const FIRST_MSI_GSI: u32 = 24;

/// Target guest OS family, used to select paravirtualization CPUID/MSR enlightenments.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GuestOsFamily {
    /// Standard Linux guest using KVM paravirtualization (`0x4000_0000` KVM signature).
    #[default]
    LinuxKvm,
    /// Windows 11 guest with Hyper-V enlightenments (`0x4000_0000+` reserved for Hyper-V).
    WindowsHyperV,
}

pub fn map_kvm_err(op: &'static str, err: kvm_ioctls::Error) -> VmmError {
    VmmError::KvmIoctl {
        op,
        source: io::Error::from_raw_os_error(err.errno()),
    }
}

/// Builds per-vCPU CPUID entries from host-supported KVM CPUID.
///
/// Fixes per-vCPU APIC IDs (`0x01:EBX[31:24]`, `0x0B/0x1F:EDX`) and logical processor counts
/// so OVMF `MpInitLib` and Linux/Windows SMP kernels match CPUID against KVM's in-kernel LAPIC.
pub fn build_vcpu_cpuid(
    kvm: &Kvm,
    vcpu_id: u32,
    num_vcpus: u32,
    _os_family: GuestOsFamily,
) -> Result<CpuId> {
    let mut cpuid = kvm
        .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
        .map_err(|e| map_kvm_err("KVM_GET_SUPPORTED_CPUID", e))?;

    let logical_cpus = num_vcpus.clamp(1, 255);
    let apic_id = vcpu_id & 0xff;

    for entry in cpuid.as_mut_slice() {
        match entry.function {
            0x01 => {
                // EBX[31:24] = Initial APIC ID, EBX[23:16] = Max logical processors in package.
                entry.ebx = (entry.ebx & 0x0000_ffff) | (logical_cpus << 16) | (apic_id << 24);
                // ECX bit 31 = Hypervisor present.
                entry.ecx |= 1 << 31;
                if logical_cpus > 1 {
                    // EDX bit 28 = HTT (multi-logical-processor flag required by OVMF/OS).
                    entry.edx |= 1 << 28;
                }
            }
            0x0b | 0x1f => {
                // Extended Topology Enumeration: EDX = x2APIC ID of this vCPU.
                entry.edx = vcpu_id;
                let level_type = (entry.ecx >> 8) & 0xff;
                match level_type {
                    1 => entry.ebx = (entry.ebx & 0xffff_0000) | 1, // SMT: 1 thread/core
                    2 => entry.ebx = (entry.ebx & 0xffff_0000) | logical_cpus, // Core level
                    _ => {}
                }
            }
            0x8000_0008 => {
                // AMD extended APIC ID / core count: ECX[7:0] = NC (num_vcpus - 1).
                entry.ecx = (entry.ecx & !0xff) | (logical_cpus - 1);
            }
            _ => {}
        }
    }

    Ok(cpuid)
}

#[derive(Debug, Clone, Copy)]
struct MsiRoute {
    addr: u64,
    data: u32,
}

struct IrqRoutingState {
    next_msi_gsi: u32,
    free_msi_gsis: Vec<u32>,
    msi_routes: BTreeMap<u32, MsiRoute>,
}

/// Manages KVM interrupt routing (`KVM_SET_GSI_ROUTING`), `irqfd` MSI-X delivery,
/// and `ioeventfd` VirtIO notification fast paths.
pub struct IrqRouter {
    vm: Arc<VmFd>,
    state: Mutex<IrqRoutingState>,
}

impl IrqRouter {
    pub fn new(vm: Arc<VmFd>) -> Self {
        Self {
            vm,
            state: Mutex::new(IrqRoutingState {
                next_msi_gsi: FIRST_MSI_GSI,
                free_msi_gsis: Vec::new(),
                msi_routes: BTreeMap::new(),
            }),
        }
    }

    /// Pulses a legacy/IOAPIC GSI line (used for COM1 IRQ4 and non-MSI-X INTx fallback).
    pub fn pulse_irq(&self, gsi: u32) -> Result<()> {
        self.vm
            .set_irq_line(gsi, true)
            .map_err(|e| map_kvm_err("KVM_IRQ_LINE(high)", e))?;
        self.vm
            .set_irq_line(gsi, false)
            .map_err(|e| map_kvm_err("KVM_IRQ_LINE(low)", e))?;
        Ok(())
    }

    /// Injects a one-shot MSI/MSI-X message directly via `KVM_SIGNAL_MSI`.
    pub fn signal_msi(&self, addr: u64, data: u32) -> Result<()> {
        let msi = kvm_msi {
            address_lo: addr as u32,
            address_hi: (addr >> 32) as u32,
            data,
            flags: 0,
            devid: 0,
            pad: [0; 12],
        };
        self.vm
            .signal_msi(msi)
            .map_err(|e| map_kvm_err("KVM_SIGNAL_MSI", e))?;
        Ok(())
    }

    /// Allocates a dynamic MSI GSI, binds a new `EventFd` via `KVM_IRQFD`, and commits
    /// the updated routing table to KVM (rolling back on error).
    pub fn allocate_msi_irqfd(&self, addr: u64, data: u32) -> Result<(u32, EventFd)> {
        let evt = EventFd::new(libc::EFD_NONBLOCK)?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (gsi, from_freelist) = match state.free_msi_gsis.pop() {
            Some(reused) => (reused, true),
            None => {
                let g = state.next_msi_gsi;
                state.next_msi_gsi = g.saturating_add(1);
                (g, false)
            }
        };
        state.msi_routes.insert(gsi, MsiRoute { addr, data });
        if let Err(err) = Self::commit_routing(&self.vm, &state.msi_routes) {
            state.msi_routes.remove(&gsi);
            if from_freelist {
                state.free_msi_gsis.push(gsi);
            } else {
                state.next_msi_gsi = state.next_msi_gsi.saturating_sub(1);
            }
            return Err(err);
        }
        if let Err(err) = self.vm.register_irqfd(&evt, gsi) {
            state.msi_routes.remove(&gsi);
            let _ = Self::commit_routing(&self.vm, &state.msi_routes);
            if from_freelist {
                state.free_msi_gsis.push(gsi);
            } else {
                state.next_msi_gsi = state.next_msi_gsi.saturating_sub(1);
            }
            return Err(map_kvm_err("KVM_IRQFD", err));
        }
        Ok((gsi, evt))
    }

    /// Releases a previously allocated MSI GSI and removes its KVM routing entry.
    pub fn release_msi_gsi(&self, gsi: u32, irqfd: Option<&EventFd>) {
        if let Some(fd) = irqfd {
            let _ = self.vm.unregister_irqfd(fd, gsi);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.msi_routes.remove(&gsi).is_some() {
            let _ = Self::commit_routing(&self.vm, &state.msi_routes);
            state.free_msi_gsis.push(gsi);
        }
    }

    /// Updates the MSI `(addr, data)` target for an already-allocated MSI GSI.
    pub fn update_msi_route(&self, gsi: u32, addr: u64, data: u32) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let prev = state.msi_routes.insert(gsi, MsiRoute { addr, data });
        if let Err(err) = Self::commit_routing(&self.vm, &state.msi_routes) {
            if let Some(old) = prev {
                state.msi_routes.insert(gsi, old);
            } else {
                state.msi_routes.remove(&gsi);
            }
            return Err(err);
        }
        Ok(())
    }

    /// Registers a `KVM_IOEVENTFD` on an MMIO address so guest writes wake `evt` directly
    /// inside the kernel without a userspace vCPU MMIO exit.
    pub fn register_ioeventfd(&self, evt: &EventFd, mmio_addr: u64) -> Result<()> {
        self.vm
            .register_ioevent(evt, &IoEventAddress::Mmio(mmio_addr), NoDatamatch)
            .map_err(|e| map_kvm_err("KVM_IOEVENTFD(register)", e))
    }

    /// Unregisters a previously registered `KVM_IOEVENTFD`.
    pub fn unregister_ioeventfd(&self, evt: &EventFd, mmio_addr: u64) -> Result<()> {
        self.vm
            .unregister_ioevent(evt, &IoEventAddress::Mmio(mmio_addr), NoDatamatch)
            .map_err(|e| map_kvm_err("KVM_IOEVENTFD(unregister)", e))
    }

    /// Commits the full KVM GSI routing table: default PIC (0..15) + IOAPIC (0..23)
    /// plus all active dynamic MSI routes (`24..`).
    fn commit_routing(vm: &VmFd, msi_routes: &BTreeMap<u32, MsiRoute>) -> Result<()> {
        let mut entries: Vec<kvm_irq_routing_entry> = Vec::with_capacity(40 + msi_routes.len());

        // Preserve default x86 PIC + IOAPIC routes for GSIs 0..24.
        for gsi in 0u32..16 {
            let (chip, pin) = if gsi < 8 {
                (KVM_IRQCHIP_PIC_MASTER, gsi)
            } else {
                (KVM_IRQCHIP_PIC_SLAVE, gsi - 8)
            };
            let mut e = kvm_irq_routing_entry {
                gsi,
                type_: KVM_IRQ_ROUTING_IRQCHIP,
                ..Default::default()
            };
            e.u.irqchip.irqchip = chip;
            e.u.irqchip.pin = pin;
            entries.push(e);
        }
        for gsi in 0u32..24 {
            // Standard ACPI MADT override: IRQ0 (PIT) -> IOAPIC pin 2.
            let pin = match gsi {
                0 => 2,
                2 => 0,
                other => other,
            };
            let mut e = kvm_irq_routing_entry {
                gsi,
                type_: KVM_IRQ_ROUTING_IRQCHIP,
                ..Default::default()
            };
            e.u.irqchip.irqchip = KVM_IRQCHIP_IOAPIC;
            e.u.irqchip.pin = pin;
            entries.push(e);
        }

        for (&gsi, route) in msi_routes {
            if route.addr == 0 {
                continue;
            }
            let mut e = kvm_irq_routing_entry {
                gsi,
                type_: KVM_IRQ_ROUTING_MSI,
                ..Default::default()
            };
            e.u.msi.address_lo = route.addr as u32;
            e.u.msi.address_hi = (route.addr >> 32) as u32;
            e.u.msi.data = route.data;
            entries.push(e);
        }

        let mut routing = KvmIrqRouting::new(entries.len())
            .map_err(|_| VmmError::Config("failed to allocate KvmIrqRouting".into()))?;
        routing.as_mut_slice().copy_from_slice(&entries);
        vm.set_gsi_routing(&routing)
            .map_err(|e| map_kvm_err("KVM_SET_GSI_ROUTING", e))
    }
}
