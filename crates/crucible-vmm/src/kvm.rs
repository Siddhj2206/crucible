#![allow(
    unsafe_code,
    reason = "Audited KVM_SET_USER_MEMORY_REGION for dynamic host-visible GPU blob slots"
)]

//! Thin KVM helper layer built on `rust-vmm`'s `kvm-ioctls` and `kvm-bindings`.
//!
//! Provides:
//! - `IrqRouter`: manages `KVM_SET_GSI_ROUTING`, `KVM_IRQFD` (MSI-X fast path),
//!   `KVM_IOEVENTFD` (zero-exit VirtIO queue kicks), and INTx / direct MSI injection.
//! - `KvmSlotManager`: manages dynamic `KVM_SET_USER_MEMORY_REGION` slots for
//!   64-bit PCIe `RESOURCE_BLOB` host-visible GPU mappings (Venus / Virgl).
//! - `GuestOsFamily` + `configure_vcpu_cpuid`: per-vCPU SMP APIC topology (`0x01`, `0x0B`, `0x1F`)
//!   with reserved Hyper-V enlightenment namespace (`0x4000_0000+`) for future Windows 11 support.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kvm_bindings::{
    CpuId, KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_IRQCHIP_IOAPIC,
    KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MEM_READONLY, KvmIrqRouting,
    kvm_irq_routing_entry, kvm_msi, kvm_userspace_memory_region,
};
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VmFd};
use vmm_sys_util::eventfd::EventFd;

use crate::error::{Result, VmmError};
pub use crate::layout::KVM_SMM_ADDRESS_SPACE;
use crate::layout::{FIRST_MSI_GSI, MachineLayout};
use crate::memory::GuestMemory;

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
                // Extended Topology Enumeration: EDX = x2APIC ID, EAX[4:0] = bit shift for next level.
                let (smt_shift, core_shift) = MachineLayout::cpuid_topology_shifts(logical_cpus);
                entry.edx = vcpu_id;
                let level_type = (entry.ecx >> 8) & 0xff;
                match level_type {
                    1 => {
                        entry.eax = (entry.eax & !0x1f) | (smt_shift & 0x1f);
                        entry.ebx = (entry.ebx & 0xffff_0000) | 1; // SMT: 1 thread/core
                    }
                    2 => {
                        entry.eax = (entry.eax & !0x1f) | (core_shift & 0x1f);
                        entry.ebx = (entry.ebx & 0xffff_0000) | logical_cpus; // Core level
                    }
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
    intx_levels: [u32; 24],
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
                intx_levels: [0; 24],
            }),
        }
    }

    /// Pulses a legacy/IOAPIC GSI line (used for edge-triggered COM1 IRQ4).
    pub fn pulse_irq(&self, gsi: u32) -> Result<()> {
        self.vm
            .set_irq_line(gsi, true)
            .map_err(|e| map_kvm_err("KVM_IRQ_LINE(high)", e))?;
        self.vm
            .set_irq_line(gsi, false)
            .map_err(|e| map_kvm_err("KVM_IRQ_LINE(low)", e))?;
        Ok(())
    }

    /// Reference-counted level-triggered PCI INTx assertion/deassertion on GSI `0..24`.
    /// Multiple PCI endpoints may share an INTx line; the line stays high until all
    /// asserting endpoints have deasserted.
    pub fn set_irq_level(&self, gsi: u32, high: bool) -> Result<()> {
        let idx = usize::try_from(gsi).unwrap_or(usize::MAX);
        if idx >= 24 {
            return self
                .vm
                .set_irq_line(gsi, high)
                .map_err(|e| map_kvm_err("KVM_IRQ_LINE(level)", e));
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let count = &mut state.intx_levels[idx];
        if high {
            let prev = *count;
            *count = prev.saturating_add(1);
            if prev == 0
                && let Err(e) = self.vm.set_irq_line(gsi, true)
            {
                *count = prev;
                return Err(map_kvm_err("KVM_IRQ_LINE(assert)", e));
            }
        } else if *count > 0 {
            *count -= 1;
            if *count == 0 {
                self.vm
                    .set_irq_line(gsi, false)
                    .map_err(|e| map_kvm_err("KVM_IRQ_LINE(deassert)", e))?;
            }
        }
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

/// First dynamic KVM memory slot ID reserved for PCIe SHM / GPU `RESOURCE_BLOB` mappings
/// (slots `0..15` belong to Low RAM, OVMF code, High RAM, and platform ROMs).
const FIRST_DYNAMIC_KVM_SLOT: u32 = 16;

/// Default host KVM memslot ceiling if `KVM_CAP_NR_MEMSLOTS` is unavailable.
const DEFAULT_MAX_KVM_SLOTS: u32 = 509;

#[derive(Debug, Clone, Copy)]
struct ActiveSlot {
    gpa: u64,
    size: u64,
    generation: u64,
}

/// Owned lease for a dynamic KVM userspace memory slot.
///
/// Must be explicitly released via [`KvmSlotManager::unmap_lease`]. If unmapping fails,
/// the caller MUST retain the host backing memory until VM teardown and transition the VM
/// into a failed state so KVM never holds a dangling host pointer.
#[derive(Debug)]
pub struct KvmSlotLease {
    slot: u32,
    gpa: u64,
    size: u64,
    generation: u64,
}

impl KvmSlotLease {
    pub fn slot(&self) -> u32 {
        self.slot
    }

    pub fn gpa(&self) -> u64 {
        self.gpa
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

struct DynamicSlotState {
    next_slot: u32,
    max_slots: u32,
    next_generation: u64,
    free_slots: Vec<u32>,
    active: BTreeMap<u32, ActiveSlot>,
    leaked_slots: Vec<u32>,
}

/// Thread-safe manager for dynamic `KVM_SET_USER_MEMORY_REGION` slots (used by
/// `virtio-gpu` `CMD_RESOURCE_MAP_BLOB` / `CMD_RESOURCE_UNMAP_BLOB` to map
/// host-visible Vulkan Venus / Virgl blobs directly into the guest's 64-bit BAR2).
pub struct KvmSlotManager {
    vm: Arc<VmFd>,
    failed: AtomicBool,
    state: Mutex<DynamicSlotState>,
}

impl KvmSlotManager {
    pub fn new(vm: Arc<VmFd>) -> Self {
        Self::with_max_slots(vm, DEFAULT_MAX_KVM_SLOTS)
    }

    pub fn with_max_slots(vm: Arc<VmFd>, max_slots: u32) -> Self {
        Self {
            vm,
            failed: AtomicBool::new(false),
            state: Mutex::new(DynamicSlotState {
                next_slot: FIRST_DYNAMIC_KVM_SLOT,
                max_slots: max_slots.max(FIRST_DYNAMIC_KVM_SLOT + 1),
                next_generation: 1,
                free_slots: Vec::new(),
                active: BTreeMap::new(),
                leaked_slots: Vec::new(),
            }),
        }
    }

    /// Returns `true` if a previous KVM unmap failed and the slot manager is poisoned.
    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Maps a host virtual address range `[host_addr, host_addr + size)` into guest
    /// physical memory at `gpa`, returning an owned [`KvmSlotLease`].
    ///
    /// # Safety
    /// Caller must ensure `[host_addr, host_addr + size)` remains a valid, mapped
    /// host memory region until [`Self::unmap_lease`] succeeds for the returned lease.
    pub unsafe fn map_region(
        &self,
        gpa: u64,
        host_addr: u64,
        size: u64,
        readonly: bool,
    ) -> Result<KvmSlotLease> {
        if self.has_failed() {
            return Err(VmmError::Memory(
                "KvmSlotManager is poisoned after a previous unmap failure".into(),
            ));
        }
        if size == 0 || (gpa & 0xfff) != 0 || (host_addr & 0xfff) != 0 || (size & 0xfff) != 0 {
            return Err(VmmError::Memory(format!(
                "dynamic KVM slot requires non-zero page-aligned gpa={gpa:#x} host={host_addr:#x} size={size:#x}"
            )));
        }
        let end = gpa.checked_add(size).ok_or_else(|| {
            VmmError::Memory(format!(
                "dynamic KVM slot GPA overflow: gpa={gpa:#x} size={size:#x}"
            ))
        })?;
        let (slot, from_free, generation) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for active in st.active.values() {
                let a_end = active.gpa.saturating_add(active.size);
                if gpa < a_end && end > active.gpa {
                    return Err(VmmError::Memory(format!(
                        "dynamic KVM slot GPA [{gpa:#x}, {end:#x}) overlaps active slot [{:#x}, {a_end:#x})",
                        active.gpa
                    )));
                }
            }
            let (slot, from_free) = if let Some(reused) = st.free_slots.pop() {
                (reused, true)
            } else {
                if st.next_slot >= st.max_slots {
                    return Err(VmmError::Memory(format!(
                        "exhausted host KVM memory slots (max={})",
                        st.max_slots
                    )));
                }
                let s = st.next_slot;
                st.next_slot = s.saturating_add(1);
                (s, false)
            };
            let generation = st.next_generation;
            st.next_generation = generation.saturating_add(1);
            st.active.insert(
                slot,
                ActiveSlot {
                    gpa,
                    size,
                    generation,
                },
            );
            (slot, from_free, generation)
        };
        let region = kvm_userspace_memory_region {
            slot,
            flags: if readonly { KVM_MEM_READONLY } else { 0 },
            guest_phys_addr: gpa,
            memory_size: size,
            userspace_addr: host_addr,
        };
        // SAFETY: Caller guarantees `[host_addr, host_addr + size)` stays mapped until
        // `unmap_lease` succeeds.
        if let Err(err) = unsafe { self.vm.set_user_memory_region(region) } {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active.remove(&slot);
            if from_free {
                st.free_slots.push(slot);
            } else if st.next_slot == slot.saturating_add(1) {
                st.next_slot = slot;
            } else {
                st.free_slots.push(slot);
            }
            return Err(map_kvm_err("KVM_SET_USER_MEMORY_REGION(blob_map)", err));
        }
        Ok(KvmSlotLease {
            slot,
            gpa,
            size,
            generation,
        })
    }

    /// Unmaps a previously leased dynamic KVM slot and returns the slot ID to the freelist.
    ///
    /// On failure, marks the slot manager as failed and permanently leaks the slot ID
    /// (so it is never reused while KVM still references it). The caller MUST NOT release
    /// the backing host memory when this returns `Err`.
    pub fn unmap_lease(&self, lease: KvmSlotLease) -> Result<()> {
        let region = kvm_userspace_memory_region {
            slot: lease.slot,
            flags: 0,
            guest_phys_addr: lease.gpa,
            memory_size: 0,
            userspace_addr: 0,
        };
        // SAFETY: Setting `memory_size = 0` removes an existing KVM user memory slot.
        if let Err(err) = unsafe { self.vm.set_user_memory_region(region) } {
            self.failed.store(true, Ordering::Release);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.leaked_slots.push(lease.slot);
            return Err(map_kvm_err("KVM_SET_USER_MEMORY_REGION(blob_unmap)", err));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = st.active.get(&lease.slot)
            && active.generation == lease.generation
        {
            st.active.remove(&lease.slot);
        }
        st.free_slots.push(lease.slot);
        Ok(())
    }
}

/// Encodes a KVM `(slot, address_space_id)` pair for `kvm_userspace_memory_region.slot`.
pub const fn kvm_slot_with_as(slot: u32, as_id: u32) -> u32 {
    (slot & 0xffff) | (as_id << 16)
}

struct SmmMemState {
    /// TSEG size currently split off from Low RAM Slot 0 in Address Space 0 (if any).
    split_tseg_size: Option<u64>,
    /// Whether Slot 2 (TSEG in Address Space 0) is currently mapped for non-SMM access.
    tseg_mapped_in_as0: bool,
    /// Whether `GEN_PMCON_1.SMI_LOCK` has been latched by firmware.
    smi_locked: bool,
}

/// Coordinates x86 SMM / TSEG memory visibility between KVM Address Space 0 (non-SMM),
/// KVM Address Space 1 (SMM), and [`GuestMemory`]'s device-DMA protection view, driven by
/// Q35 MCH `SMRAMC`/`ESMRAMC` writes.
pub struct SmmController {
    vm: Arc<VmFd>,
    memory: Arc<GuestMemory>,
    low_ram_host_ptr: u64,
    low_ram_size: u64,
    failed: AtomicBool,
    state: Mutex<SmmMemState>,
}

impl SmmController {
    pub fn new(vm: Arc<VmFd>, memory: Arc<GuestMemory>) -> Self {
        let low_ram_host_ptr = memory.host_addr();
        let low_ram_size = memory.low_ram_size() as u64;
        Self {
            vm,
            memory,
            low_ram_host_ptr,
            low_ram_size,
            failed: AtomicBool::new(false),
            state: Mutex::new(SmmMemState {
                split_tseg_size: None,
                tseg_mapped_in_as0: false,
                smi_locked: false,
            }),
        }
    }

    /// Returns `true` if a TSEG memory-protection transition failed.
    ///
    /// Callers must halt VM execution rather than continuing with broken SMM isolation.
    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub fn set_smi_locked(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .smi_locked = true;
    }

    pub fn is_smi_locked(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .smi_locked
    }

    /// Returns the current AS0 Slot 0 byte length (reduced when TSEG is split off).
    pub fn as0_slot0_size(&self) -> u64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.split_tseg_size {
            Some(tseg) => self.low_ram_size.saturating_sub(tseg),
            None => self.low_ram_size,
        }
    }

    /// Updates KVM Address Space 0 (non-SMM) and device-DMA TSEG visibility when Q35 MCH
    /// `SMRAMC` / `ESMRAMC` changes. Address Space 1 (SMM) always maps the full Low RAM
    /// including TSEG.
    ///
    /// Any KVM memory-region failure latches [`Self::has_failed`] and keeps TSEG blocked
    /// from device DMA (fail-closed).
    pub fn update_tseg(&self, tseg_size: u64, tseg_open_in_as0: bool) -> Result<()> {
        if tseg_size == 0 || tseg_size >= self.low_ram_size {
            return Ok(());
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let want_open_in_as0 = tseg_open_in_as0;

        // If TSEG has never been closed yet and caller wants it open, Slot 0 already maps all Low RAM.
        if st.split_tseg_size.is_none() && want_open_in_as0 {
            self.memory.set_protected_tseg_size(0);
            return Ok(());
        }

        // Fail-closed for device DMA before modifying KVM slots when closing TSEG.
        if !want_open_in_as0 {
            self.memory.set_protected_tseg_size(tseg_size);
        }

        // First time TSEG is enabled (during single-threaded OVMF PEI), split Low RAM Slot 0
        // into Slot 0 (`0 .. low_ram_size - tseg_size`) and Slot 2 (`tseg_base .. low_ram_size`).
        // Subsequent Open/Close transitions only toggle Slot 2 without touching Slot 0.
        if st.split_tseg_size != Some(tseg_size) {
            let main_size = self.low_ram_size - tseg_size;
            if st.tseg_mapped_in_as0 {
                if let Err(err) = self.set_as0_region(2, 0, 0, 0) {
                    self.failed.store(true, Ordering::Release);
                    self.memory.set_protected_tseg_size(tseg_size);
                    return Err(err);
                }
                st.tseg_mapped_in_as0 = false;
            }
            // Delete and re-create Slot 0 with reduced size.
            if let Err(err) = self.set_as0_region(0, 0, 0, 0) {
                self.failed.store(true, Ordering::Release);
                self.memory.set_protected_tseg_size(tseg_size);
                return Err(err);
            }
            if let Err(err) = self.set_as0_region(0, 0, main_size, self.low_ram_host_ptr) {
                self.failed.store(true, Ordering::Release);
                self.memory.set_protected_tseg_size(tseg_size);
                let _ = self.set_as0_region(0, 0, self.low_ram_size, self.low_ram_host_ptr);
                return Err(err);
            }
            st.split_tseg_size = Some(tseg_size);
        }

        let split_sz = st.split_tseg_size.unwrap_or(tseg_size);
        let tseg_base = self.low_ram_size - split_sz;
        if want_open_in_as0 && !st.tseg_mapped_in_as0 {
            if let Err(err) =
                self.set_as0_region(2, tseg_base, split_sz, self.low_ram_host_ptr + tseg_base)
            {
                self.failed.store(true, Ordering::Release);
                return Err(err);
            }
            st.tseg_mapped_in_as0 = true;
            self.memory.set_protected_tseg_size(0);
        } else if !want_open_in_as0 && st.tseg_mapped_in_as0 {
            if let Err(err) = self.set_as0_region(2, tseg_base, 0, 0) {
                self.failed.store(true, Ordering::Release);
                self.memory.set_protected_tseg_size(split_sz);
                return Err(err);
            }
            st.tseg_mapped_in_as0 = false;
            self.memory.set_protected_tseg_size(split_sz);
        } else if !want_open_in_as0 {
            self.memory.set_protected_tseg_size(split_sz);
        }
        Ok(())
    }

    fn set_as0_region(&self, slot: u32, gpa: u64, size: u64, host_addr: u64) -> Result<()> {
        let region = kvm_userspace_memory_region {
            slot: kvm_slot_with_as(slot, 0),
            flags: 0,
            guest_phys_addr: gpa,
            memory_size: size,
            userspace_addr: host_addr,
        };
        // SAFETY: `low_ram_host_ptr` is backed by `SharedPlatform::memory` for the VM's lifetime.
        unsafe {
            self.vm
                .set_user_memory_region(region)
                .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION(tseg)", e))
        }
    }
}
