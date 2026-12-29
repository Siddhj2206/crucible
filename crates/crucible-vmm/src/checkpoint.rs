//! Copy-on-Write (CoW) VM Checkpoint & Rewind engine for deterministic OS-dev profiles.
//!
//! Uses KVM dirty-page tracking (`KVM_MEM_LOG_DIRTY_PAGES` + `KVM_GET_DIRTY_LOG`)
//! combined with `GuestMemory` userspace DMA dirty tracking to record sparse
//! memory epochs, paired with Linux `FICLONE` reflinks for O(1) disk snapshots
//! and full platform/PCI/virtqueue/interrupt state capture.

#![allow(
    unsafe_code,
    reason = "Audited KVM_SET_USER_MEMORY_REGION dirty-log toggle and VCPU XSAVE restore"
)]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kvm_bindings::{
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MEM_LOG_DIRTY_PAGES,
    Msrs, kvm_clock_data, kvm_fpu, kvm_irqchip, kvm_lapic_state, kvm_mp_state, kvm_msr_entry,
    kvm_pit_state2, kvm_regs, kvm_sregs, kvm_userspace_memory_region, kvm_vcpu_events, kvm_xcrs,
    kvm_xsave,
};
use kvm_ioctls::{VcpuFd, VmFd};
use serde::{Deserialize, Serialize};

use crate::error::{Result, VmmError};
use crate::firmware::{AcpiPmSnapshot, CmosSnapshot};
use crate::kvm::{SmmController, map_kvm_err};
use crate::memory::GuestMemory;
use crate::pci::PciDeviceSnapshot;
use crate::pflash::PflashSnapshot;
use crate::serial::SerialSnapshot;
use crate::virtio::blk::DiskCheckpointHandle;

const PAGE_SIZE: usize = 4096;

/// Architectural x86_64 MSRs preserved across checkpoint / rewind.
const SAVED_MSR_INDICES: &[u32] = &[
    0x0000_0010, // IA32_TSC
    0x0000_0174, // IA32_SYSENTER_CS
    0x0000_0175, // IA32_SYSENTER_ESP
    0x0000_0176, // IA32_SYSENTER_EIP
    0x0000_01a0, // IA32_MISC_ENABLE
    0x0000_0277, // IA32_PAT
    0xc000_0080, // IA32_EFER
    0xc000_0081, // IA32_STAR
    0xc000_0082, // IA32_LSTAR
    0xc000_0083, // IA32_CSTAR
    0xc000_0084, // IA32_FMASK
    0xc000_0100, // IA32_FS_BASE
    0xc000_0101, // IA32_GS_BASE
    0xc000_0102, // IA32_KERNEL_GS_BASE
    0xc000_0103, // IA32_TSC_AUX
];

/// First-class checkpoint/rewind capability classification for every device and subsystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSupport {
    /// Complete state is captured and restored deterministically.
    Full,
    /// Host state can be cleanly reconstructed/reconciled on rewind.
    Reconstructible,
    /// State lives in an external process (`passt`, `virtiofsd`, `swtpm`, kernel `vhost-vsock`).
    ExternalState,
    /// Cannot be deterministically reconstructed (e.g., live 3D Vulkan/Virgl GPU contexts).
    Unsupported,
}

impl SnapshotSupport {
    pub fn is_rewindable(self) -> bool {
        matches!(self, Self::Full | Self::Reconstructible)
    }
}

/// Public metadata for a stored VM checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointInfo {
    pub name: String,
    pub created_epoch_ms: u64,
    pub saved_pages: usize,
    pub dirty_tracked: bool,
    pub disk_snapshots: usize,
    pub elapsed_us: u64,
}

/// Result returned after rewinding a VM to a named checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindReport {
    pub name: String,
    pub restored_pages: usize,
    pub restored_disks: usize,
    pub elapsed_us: u64,
}

/// Distinguishes pre-mutation validation errors (safe to resume) from post-mutation
/// failures (VM must transition to `Failed` and never resume partially restored state).
pub enum RewindError {
    PreMutation(VmmError),
    FatalPartialRestore(VmmError),
}

impl RewindError {
    pub fn into_vmm_error(self) -> VmmError {
        match self {
            Self::PreMutation(e) | Self::FatalPartialRestore(e) => e,
        }
    }

    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::FatalPartialRestore(_))
    }
}

/// Complete architectural state of a single x86_64 KVM vCPU.
#[derive(Clone)]
pub struct VcpuSnapshot {
    pub id: u32,
    pub regs: kvm_regs,
    pub sregs: kvm_sregs,
    pub fpu: kvm_fpu,
    pub xsave_region: Option<Box<[u32; 1024]>>,
    pub lapic: kvm_lapic_state,
    pub mp_state: kvm_mp_state,
    pub vcpu_events: kvm_vcpu_events,
    pub xcrs: Option<kvm_xcrs>,
    pub msrs: Vec<kvm_msr_entry>,
}

impl VcpuSnapshot {
    pub fn capture(vcpu: &VcpuFd, id: u32) -> Result<Self> {
        let regs = vcpu
            .get_regs()
            .map_err(|e| map_kvm_err("KVM_GET_REGS", e))?;
        let sregs = vcpu
            .get_sregs()
            .map_err(|e| map_kvm_err("KVM_GET_SREGS", e))?;
        let fpu = vcpu.get_fpu().map_err(|e| map_kvm_err("KVM_GET_FPU", e))?;
        let xsave_region = vcpu.get_xsave().ok().map(|x| Box::new(x.region));
        let lapic = vcpu
            .get_lapic()
            .map_err(|e| map_kvm_err("KVM_GET_LAPIC", e))?;
        let mp_state = vcpu
            .get_mp_state()
            .map_err(|e| map_kvm_err("KVM_GET_MP_STATE", e))?;
        let vcpu_events = vcpu
            .get_vcpu_events()
            .map_err(|e| map_kvm_err("KVM_GET_VCPU_EVENTS", e))?;
        let xcrs = vcpu.get_xcrs().ok();

        let entries: Vec<kvm_msr_entry> = SAVED_MSR_INDICES
            .iter()
            .map(|&index| kvm_msr_entry {
                index,
                ..Default::default()
            })
            .collect();
        let mut msrs_out = Vec::new();
        if let Ok(mut msrs) = Msrs::from_entries(&entries) {
            let n = vcpu
                .get_msrs(&mut msrs)
                .map_err(|e| map_kvm_err("KVM_GET_MSRS", e))?;
            let slice = msrs.as_slice();
            msrs_out.extend_from_slice(&slice[..n.min(slice.len())]);
        }

        Ok(Self {
            id,
            regs,
            sregs,
            fpu,
            xsave_region,
            lapic,
            mp_state,
            vcpu_events,
            xcrs,
            msrs: msrs_out,
        })
    }

    pub fn restore(&self, vcpu: &VcpuFd) -> Result<()> {
        vcpu.set_sregs(&self.sregs)
            .map_err(|e| map_kvm_err("KVM_SET_SREGS", e))?;
        vcpu.set_regs(&self.regs)
            .map_err(|e| map_kvm_err("KVM_SET_REGS", e))?;
        vcpu.set_fpu(&self.fpu)
            .map_err(|e| map_kvm_err("KVM_SET_FPU", e))?;
        if let Some(region) = &self.xsave_region {
            let xsave = kvm_xsave {
                region: **region,
                ..Default::default()
            };
            // SAFETY: `xsave` was captured directly from `vcpu.get_xsave()`.
            unsafe {
                vcpu.set_xsave(&xsave)
                    .map_err(|e| map_kvm_err("KVM_SET_XSAVE", e))?;
            }
        }
        vcpu.set_lapic(&self.lapic)
            .map_err(|e| map_kvm_err("KVM_SET_LAPIC", e))?;
        vcpu.set_mp_state(self.mp_state)
            .map_err(|e| map_kvm_err("KVM_SET_MP_STATE", e))?;
        vcpu.set_vcpu_events(&self.vcpu_events)
            .map_err(|e| map_kvm_err("KVM_SET_VCPU_EVENTS", e))?;
        if let Some(xcrs) = &self.xcrs {
            vcpu.set_xcrs(xcrs)
                .map_err(|e| map_kvm_err("KVM_SET_XCRS", e))?;
        }
        if !self.msrs.is_empty() {
            let msrs = Msrs::from_entries(&self.msrs)
                .map_err(|_| VmmError::Config("failed to allocate KVM MSRs buffer".into()))?;
            let written = vcpu
                .set_msrs(&msrs)
                .map_err(|e| map_kvm_err("KVM_SET_MSRS", e))?;
            if written != self.msrs.len() {
                return Err(VmmError::Config(format!(
                    "KVM_SET_MSRS restored {written}/{} MSRs",
                    self.msrs.len()
                )));
            }
        }
        Ok(())
    }
}

/// Snapshot of KVM in-kernel platform devices (PIC, IOAPIC, PIT2, KVM clock).
#[derive(Clone)]
pub struct VmDeviceSnapshot {
    pic_master: Option<kvm_irqchip>,
    pic_slave: Option<kvm_irqchip>,
    ioapic: Option<kvm_irqchip>,
    pit2: Option<kvm_pit_state2>,
    clock: Option<kvm_clock_data>,
}

impl VmDeviceSnapshot {
    pub fn capture(vm: &VmFd) -> Self {
        let get_chip = |chip_id: u32| {
            let mut chip = kvm_irqchip {
                chip_id,
                ..Default::default()
            };
            vm.get_irqchip(&mut chip).ok().map(|()| chip)
        };
        Self {
            pic_master: get_chip(KVM_IRQCHIP_PIC_MASTER),
            pic_slave: get_chip(KVM_IRQCHIP_PIC_SLAVE),
            ioapic: get_chip(KVM_IRQCHIP_IOAPIC),
            pit2: vm.get_pit2().ok(),
            clock: vm.get_clock().ok(),
        }
    }

    pub fn restore(&self, vm: &VmFd) -> Result<()> {
        for (chip, name) in [
            (&self.pic_master, "KVM_SET_IRQCHIP(pic_master)"),
            (&self.pic_slave, "KVM_SET_IRQCHIP(pic_slave)"),
            (&self.ioapic, "KVM_SET_IRQCHIP(ioapic)"),
        ] {
            if let Some(c) = chip {
                vm.set_irqchip(c).map_err(|e| map_kvm_err(name, e))?;
            }
        }
        if let Some(pit) = &self.pit2 {
            vm.set_pit2(pit)
                .map_err(|e| map_kvm_err("KVM_SET_PIT2", e))?;
        }
        if let Some(clock) = &self.clock {
            let mut clk = *clock;
            clk.flags = 0;
            vm.set_clock(&clk)
                .map_err(|e| map_kvm_err("KVM_SET_CLOCK", e))?;
        }
        Ok(())
    }
}

/// Snapshot of all userspace platform, PCI, virtqueue, and interrupt state.
#[derive(Clone)]
pub struct PlatformStateSnapshot {
    pub serial: SerialSnapshot,
    pub cmos: CmosSnapshot,
    pub acpi_pm: AcpiPmSnapshot,
    pub pflash: Option<PflashSnapshot>,
    pub pci_config_address: u32,
    pub pci_devices: Vec<PciDeviceSnapshot>,
}

/// Quiesced platform references passed to [`CheckpointEngine`] while all vCPUs and local
/// device workers are parked.
pub struct QuiescedVm<'a> {
    pub vm: &'a VmFd,
    pub mem: &'a GuestMemory,
    pub smm: Option<&'a SmmController>,
    pub disks: &'a [DiskCheckpointHandle],
}

struct MemoryEpoch {
    name: String,
    created_epoch_ms: u64,
    elapsed_us: u64,
    vcpus: Vec<VcpuSnapshot>,
    kvm_devices: VmDeviceSnapshot,
    platform: PlatformStateSnapshot,
    delta_pages: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
    disk_snapshots: Vec<(usize, PathBuf)>,
}

/// Tracks KVM dirty-page epochs, userspace DMA dirty pages, and CoW `FICLONE` disk snapshots.
pub struct CheckpointEngine {
    snapshot_dir: PathBuf,
    dirty_logging_enabled: bool,
    base_pages: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
    epochs: Vec<MemoryEpoch>,
    active_epoch_idx: Option<usize>,
    pending_reconcile_pages: HashSet<u64>,
}

impl CheckpointEngine {
    pub fn new(snapshot_dir: PathBuf) -> Self {
        Self {
            snapshot_dir,
            dirty_logging_enabled: false,
            base_pages: HashMap::new(),
            epochs: Vec::new(),
            active_epoch_idx: None,
            pending_reconcile_pages: HashSet::new(),
        }
    }

    pub fn list(&self) -> Vec<CheckpointInfo> {
        self.epochs
            .iter()
            .enumerate()
            .map(|(idx, ep)| CheckpointInfo {
                name: ep.name.clone(),
                created_epoch_ms: ep.created_epoch_ms,
                saved_pages: if idx == 0 {
                    self.base_pages.len()
                } else {
                    ep.delta_pages.len()
                },
                dirty_tracked: self.dirty_logging_enabled,
                disk_snapshots: ep.disk_snapshots.len(),
                elapsed_us: ep.elapsed_us,
            })
            .collect()
    }

    /// Creates a named checkpoint while all vCPUs and local device workers are quiesced.
    pub fn create_checkpoint(
        &mut self,
        name: &str,
        vcpus: Vec<VcpuSnapshot>,
        platform: PlatformStateSnapshot,
        ctx: &QuiescedVm<'_>,
    ) -> Result<CheckpointInfo> {
        validate_checkpoint_name(name)?;
        if vcpus.is_empty() {
            return Err(VmmError::Config(
                "cannot create checkpoint with zero active vCPUs".into(),
            ));
        }
        if self.epochs.iter().any(|e| e.name == name) {
            return Err(VmmError::Config(format!(
                "checkpoint '{name}' already exists"
            )));
        }
        verify_disks_drained(ctx.disks)?;

        let start = Instant::now();

        // 1. Snapshot writable disks FIRST so any disk error leaves memory dirty tracking intact.
        let mut disk_snapshots = Vec::with_capacity(ctx.disks.len());
        if !ctx.disks.is_empty() {
            let cp_dir = self.snapshot_dir.join(name);
            std::fs::create_dir_all(&cp_dir)?;
            for (idx, disk) in ctx.disks.iter().enumerate() {
                let dst = cp_dir.join(format!("disk-{idx}.img"));
                if let Err(err) = disk.snapshot_to(&dst) {
                    cleanup_disk_snapshots(&disk_snapshots);
                    let _ = std::fs::remove_dir(&cp_dir);
                    return Err(err);
                }
                disk_snapshots.push((idx, dst));
            }
        }

        let kvm_devices = VmDeviceSnapshot::capture(ctx.vm);

        // 2. Snapshot memory using sparse base + KVM & userspace dirty-page incremental deltas.
        let mut delta_pages = HashMap::new();
        let saved_pages = if !self.dirty_logging_enabled {
            if let Err(err) = set_dirty_logging_flags(ctx.vm, ctx.mem, ctx.smm, true) {
                cleanup_disk_snapshots(&disk_snapshots);
                return Err(err);
            }
            ctx.mem.set_userspace_dirty_tracking(true);
            if let Err(err) = self.capture_sparse_base_ram(ctx.mem) {
                let _ = set_dirty_logging_flags(ctx.vm, ctx.mem, ctx.smm, false);
                ctx.mem.set_userspace_dirty_tracking(false);
                cleanup_disk_snapshots(&disk_snapshots);
                return Err(err);
            }
            let _ = collect_all_dirty_gpas(ctx.vm, ctx.mem, ctx.smm)?;
            self.dirty_logging_enabled = true;
            self.base_pages.len()
        } else {
            let mut dirty_gpas = collect_all_dirty_gpas(ctx.vm, ctx.mem, ctx.smm)?;
            dirty_gpas.extend(self.pending_reconcile_pages.drain());
            let mut page_buf = [0u8; PAGE_SIZE];
            for gpa in dirty_gpas {
                ctx.mem.read_slice(gpa, &mut page_buf)?;
                delta_pages.insert(gpa, Box::new(page_buf));
            }
            if let Some(active_idx) = self.active_epoch_idx
                && active_idx + 1 < self.epochs.len()
            {
                let mut overridden = HashSet::new();
                for ep in &self.epochs[active_idx + 1..] {
                    overridden.extend(ep.delta_pages.keys().copied());
                }
                for gpa in overridden {
                    if let std::collections::hash_map::Entry::Vacant(e) = delta_pages.entry(gpa) {
                        ctx.mem.read_slice(gpa, &mut page_buf)?;
                        e.insert(Box::new(page_buf));
                    }
                }
            }
            delta_pages.len()
        };

        let elapsed_us = start.elapsed().as_micros() as u64;
        let created_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        let info = CheckpointInfo {
            name: name.to_owned(),
            created_epoch_ms,
            saved_pages,
            dirty_tracked: self.dirty_logging_enabled,
            disk_snapshots: disk_snapshots.len(),
            elapsed_us,
        };

        self.epochs.push(MemoryEpoch {
            name: name.to_owned(),
            created_epoch_ms,
            elapsed_us,
            vcpus,
            kvm_devices,
            platform,
            delta_pages,
            disk_snapshots,
        });
        self.active_epoch_idx = Some(self.epochs.len() - 1);
        Ok(info)
    }

    /// Rewinds guest RAM, disks, platform/PCI devices, and KVM devices back to `name`.
    ///
    /// Validates all preconditions before mutating any state. Any failure after mutation
    /// begins returns [`RewindError::FatalPartialRestore`] so the caller halts the VM
    /// instead of resuming inconsistent state.
    pub fn rewind_to(
        &mut self,
        name: &str,
        ctx: &QuiescedVm<'_>,
        restore_platform: impl FnOnce(&PlatformStateSnapshot) -> Result<()>,
    ) -> std::result::Result<(RewindReport, Vec<VcpuSnapshot>), RewindError> {
        let target_idx = self
            .epochs
            .iter()
            .position(|e| e.name == name)
            .ok_or_else(|| {
                RewindError::PreMutation(VmmError::Config(format!("checkpoint '{name}' not found")))
            })?;

        verify_disks_drained(ctx.disks).map_err(RewindError::PreMutation)?;

        // Pre-validate every disk snapshot file exists before mutating anything.
        for &(disk_idx, ref snap_path) in &self.epochs[target_idx].disk_snapshots {
            if ctx.disks.get(disk_idx).is_none() || !snap_path.is_file() {
                return Err(RewindError::PreMutation(VmmError::Config(format!(
                    "disk snapshot '{}' is missing for checkpoint '{name}'",
                    snap_path.display()
                ))));
            }
        }

        let start = Instant::now();

        // Collect all pages needing restoration before mutating RAM or disks.
        let mut pages_to_restore: HashSet<u64> = if self.dirty_logging_enabled {
            collect_all_dirty_gpas(ctx.vm, ctx.mem, ctx.smm)
                .map_err(RewindError::PreMutation)?
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        pages_to_restore.extend(self.pending_reconcile_pages.iter().copied());

        let active_idx = self.active_epoch_idx.unwrap_or(self.epochs.len() - 1);
        let (lo, hi) = if target_idx < active_idx {
            (target_idx + 1, active_idx)
        } else if target_idx > active_idx {
            (active_idx + 1, target_idx)
        } else {
            (1, 0)
        };
        if lo <= hi {
            for ep in &self.epochs[lo..=hi] {
                pages_to_restore.extend(ep.delta_pages.keys().copied());
            }
        }

        // --- Point of no return: mutations begin ---
        let mut restored_disks = 0usize;
        for &(disk_idx, ref snap_path) in &self.epochs[target_idx].disk_snapshots {
            ctx.disks[disk_idx]
                .restore_from(snap_path)
                .map_err(RewindError::FatalPartialRestore)?;
            restored_disks += 1;
        }

        let zero_page = [0u8; PAGE_SIZE];
        let mut restored_pages = 0usize;
        for gpa in pages_to_restore {
            let page_data = self
                .lookup_page_at_epoch(target_idx, gpa)
                .unwrap_or(&zero_page);
            ctx.mem
                .write_slice_untracked(gpa, page_data)
                .map_err(RewindError::FatalPartialRestore)?;
            restored_pages += 1;
        }

        restore_platform(&self.epochs[target_idx].platform)
            .map_err(RewindError::FatalPartialRestore)?;
        self.epochs[target_idx]
            .kvm_devices
            .restore(ctx.vm)
            .map_err(RewindError::FatalPartialRestore)?;

        self.pending_reconcile_pages.clear();
        let vcpus = self.epochs[target_idx].vcpus.clone();
        self.active_epoch_idx = Some(target_idx);

        Ok((
            RewindReport {
                name: name.to_owned(),
                restored_pages,
                restored_disks,
                elapsed_us: start.elapsed().as_micros() as u64,
            },
            vcpus,
        ))
    }

    pub fn delete(&mut self, name: &str, ctx: &QuiescedVm<'_>) -> Result<bool> {
        let Some(idx) = self.epochs.iter().position(|e| e.name == name) else {
            return Ok(false);
        };
        if self.epochs.len() == 1 {
            let ep = self.epochs.remove(0);
            self.base_pages.clear();
            self.pending_reconcile_pages.clear();
            self.active_epoch_idx = None;
            if self.dirty_logging_enabled {
                let _ = set_dirty_logging_flags(ctx.vm, ctx.mem, ctx.smm, false);
                ctx.mem.set_userspace_dirty_tracking(false);
                self.dirty_logging_enabled = false;
            }
            cleanup_disk_snapshots(&ep.disk_snapshots);
            return Ok(true);
        }

        let removed = self.epochs.remove(idx);
        cleanup_disk_snapshots(&removed.disk_snapshots);
        if self.active_epoch_idx == Some(idx) {
            self.pending_reconcile_pages
                .extend(removed.delta_pages.keys().copied());
        }

        if idx == 0 {
            for (gpa, page) in self.epochs[0].delta_pages.drain() {
                self.base_pages.insert(gpa, page);
            }
        } else if idx < self.epochs.len() {
            let next = &mut self.epochs[idx];
            for (gpa, page) in removed.delta_pages {
                next.delta_pages.entry(gpa).or_insert(page);
            }
        }
        if let Some(active) = self.active_epoch_idx {
            self.active_epoch_idx = if active == idx {
                Some(idx.saturating_sub(1).min(self.epochs.len() - 1))
            } else if active > idx {
                Some(active - 1)
            } else {
                Some(active)
            };
        }
        Ok(true)
    }

    fn lookup_page_at_epoch(&self, epoch_idx: usize, gpa: u64) -> Option<&[u8; PAGE_SIZE]> {
        for idx in (0..=epoch_idx).rev() {
            if let Some(page) = self.epochs[idx].delta_pages.get(&gpa) {
                return Some(page);
            }
        }
        self.base_pages.get(&gpa).map(AsRef::as_ref)
    }

    fn capture_sparse_base_ram(&mut self, mem: &GuestMemory) -> Result<()> {
        self.base_pages.clear();
        let ranges = mem.allocated_data_ranges();
        self.base_pages.reserve(
            ranges
                .iter()
                .map(|(_, len)| (*len as usize).div_ceil(PAGE_SIZE))
                .sum(),
        );
        let mut page_buf = [0u8; PAGE_SIZE];
        for (range_gpa, range_len) in ranges {
            let start_gpa = range_gpa & !(PAGE_SIZE as u64 - 1);
            let end_gpa = (range_gpa + range_len).div_ceil(PAGE_SIZE as u64) * (PAGE_SIZE as u64);
            let mut gpa = start_gpa;
            while gpa < end_gpa {
                mem.read_slice(gpa, &mut page_buf)?;
                if !is_zero_page(&page_buf) {
                    self.base_pages.insert(gpa, Box::new(page_buf));
                }
                gpa += PAGE_SIZE as u64;
            }
        }
        Ok(())
    }
}

impl Drop for CheckpointEngine {
    fn drop(&mut self) {
        for ep in &self.epochs {
            cleanup_disk_snapshots(&ep.disk_snapshots);
        }
        let _ = std::fs::remove_dir(&self.snapshot_dir);
    }
}

fn verify_disks_drained(disks: &[DiskCheckpointHandle]) -> Result<()> {
    for (idx, disk) in disks.iter().enumerate() {
        let inflight = disk.in_flight();
        if inflight != 0 {
            return Err(VmmError::Config(format!(
                "cannot checkpoint/rewind while disk {idx} has {inflight} in-flight requests"
            )));
        }
    }
    Ok(())
}

fn cleanup_disk_snapshots(snaps: &[(usize, PathBuf)]) {
    for (_, path) in snaps {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn registered_ram_slots(
    mem: &GuestMemory,
    smm: Option<&SmmController>,
) -> Vec<(u32, u64, u64, u64)> {
    mem.kvm_regions()
        .into_iter()
        .enumerate()
        .map(|(idx, (gpa, raw_size, host_ptr))| {
            let slot = if idx == 0 { 0 } else { 3 };
            let size = if idx == 0 {
                smm.map_or(raw_size, SmmController::as0_slot0_size)
            } else {
                raw_size
            };
            (slot, gpa, size, host_ptr)
        })
        .collect()
}

fn set_dirty_logging_flags(
    vm: &VmFd,
    mem: &GuestMemory,
    smm: Option<&SmmController>,
    enabled: bool,
) -> Result<()> {
    let flags = if enabled { KVM_MEM_LOG_DIRTY_PAGES } else { 0 };
    for (slot, gpa, size, host_ptr) in registered_ram_slots(mem, smm) {
        let region = kvm_userspace_memory_region {
            slot,
            flags,
            guest_phys_addr: gpa,
            memory_size: size,
            userspace_addr: host_ptr,
        };
        // SAFETY: Updating flags on an existing guest RAM slot backed by `mem`.
        unsafe {
            vm.set_user_memory_region(region)
                .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION(dirty_log)", e))?;
        }
    }
    Ok(())
}

fn collect_all_dirty_gpas(
    vm: &VmFd,
    mem: &GuestMemory,
    smm: Option<&SmmController>,
) -> Result<Vec<u64>> {
    let mut dirty = mem.take_userspace_dirty_pages();
    for (slot, region_gpa, region_size, _) in registered_ram_slots(mem, smm) {
        let bitmap = vm
            .get_dirty_log(slot, region_size as usize)
            .map_err(|e| map_kvm_err("KVM_GET_DIRTY_LOG", e))?;
        for (word_idx, &word) in bitmap.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let page_idx = word_idx * 64 + bits.trailing_zeros() as usize;
                let gpa = region_gpa + (page_idx as u64) * (PAGE_SIZE as u64);
                if gpa < region_gpa + region_size {
                    dirty.push(gpa);
                }
                bits &= bits - 1;
            }
        }
    }
    Ok(dirty)
}

fn is_zero_page(page: &[u8; PAGE_SIZE]) -> bool {
    let (chunks, _) = page.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0)
}

fn validate_checkpoint_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(VmmError::Config(
            "checkpoint name must be 1..=64 characters".into(),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(VmmError::Config(
            "checkpoint name may contain only ASCII letters, digits, '-' and '_'".into(),
        ));
    }
    Ok(())
}
