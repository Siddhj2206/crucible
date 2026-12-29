//! Copy-on-Write (CoW) VM Checkpoint & Rewind engine for deterministic OS-dev profiles.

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
use crate::kvm::{KvmResultExt, SmmController};
use crate::memory::GuestMemory;
use crate::pci::PciDeviceSnapshot;
use crate::pflash::PflashSnapshot;
use crate::serial::SerialSnapshot;
use crate::virtio::blk::DiskCheckpointHandle;

const PAGE_SIZE: usize = 4096;

const SAVED_MSR_INDICES: &[u32] = &[
    0x0010,
    0x0174,
    0x0175,
    0x0176,
    0x01a0,
    0x0277,
    0xc000_0080,
    0xc000_0081,
    0xc000_0082,
    0xc000_0083,
    0xc000_0084,
    0xc000_0100,
    0xc000_0101,
    0xc000_0102,
    0xc000_0103,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSupport {
    Full,
    Reconstructible,
    ExternalState,
    Unsupported,
}

impl SnapshotSupport {
    pub fn is_rewindable(self) -> bool {
        matches!(self, Self::Full | Self::Reconstructible)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointInfo {
    pub name: String,
    pub created_epoch_ms: u64,
    pub saved_pages: usize,
    pub dirty_tracked: bool,
    pub disk_snapshots: usize,
    pub elapsed_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindReport {
    pub name: String,
    pub restored_pages: usize,
    pub restored_disks: usize,
    pub elapsed_us: u64,
}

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
        let entries: Vec<kvm_msr_entry> = SAVED_MSR_INDICES
            .iter()
            .map(|&index| kvm_msr_entry {
                index,
                ..Default::default()
            })
            .collect();
        let mut msrs_out = Vec::new();
        if let Ok(mut msrs) = Msrs::from_entries(&entries) {
            let n = vcpu.get_msrs(&mut msrs).kvm("KVM_GET_MSRS")?;
            let slice = msrs.as_slice();
            msrs_out.extend_from_slice(&slice[..n.min(slice.len())]);
        }
        Ok(Self {
            id,
            regs: vcpu.get_regs().kvm("KVM_GET_REGS")?,
            sregs: vcpu.get_sregs().kvm("KVM_GET_SREGS")?,
            fpu: vcpu.get_fpu().kvm("KVM_GET_FPU")?,
            xsave_region: vcpu.get_xsave().ok().map(|x| Box::new(x.region)),
            lapic: vcpu.get_lapic().kvm("KVM_GET_LAPIC")?,
            mp_state: vcpu.get_mp_state().kvm("KVM_GET_MP_STATE")?,
            vcpu_events: vcpu.get_vcpu_events().kvm("KVM_GET_VCPU_EVENTS")?,
            xcrs: vcpu.get_xcrs().ok(),
            msrs: msrs_out,
        })
    }

    pub fn restore(&self, vcpu: &VcpuFd) -> Result<()> {
        vcpu.set_sregs(&self.sregs).kvm("KVM_SET_SREGS")?;
        vcpu.set_regs(&self.regs).kvm("KVM_SET_REGS")?;
        vcpu.set_fpu(&self.fpu).kvm("KVM_SET_FPU")?;
        if let Some(region) = &self.xsave_region {
            let xsave = kvm_xsave {
                region: **region,
                ..Default::default()
            };
            // SAFETY: `xsave` was captured directly from `vcpu.get_xsave()`.
            unsafe { vcpu.set_xsave(&xsave).kvm("KVM_SET_XSAVE")? };
        }
        vcpu.set_lapic(&self.lapic).kvm("KVM_SET_LAPIC")?;
        vcpu.set_mp_state(self.mp_state).kvm("KVM_SET_MP_STATE")?;
        vcpu.set_vcpu_events(&self.vcpu_events)
            .kvm("KVM_SET_VCPU_EVENTS")?;
        if let Some(xcrs) = &self.xcrs {
            vcpu.set_xcrs(xcrs).kvm("KVM_SET_XCRS")?;
        }
        if !self.msrs.is_empty() {
            let msrs = Msrs::from_entries(&self.msrs)
                .map_err(|_| VmmError::Config("failed to allocate KVM MSRs buffer".into()))?;
            let written = vcpu.set_msrs(&msrs).kvm("KVM_SET_MSRS")?;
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

#[derive(Clone)]
pub struct VmDeviceSnapshot {
    irqchips: [Option<kvm_irqchip>; 3],
    pit2: Option<kvm_pit_state2>,
    clock: Option<kvm_clock_data>,
}

impl VmDeviceSnapshot {
    pub fn capture(vm: &VmFd) -> Self {
        let ids = [
            KVM_IRQCHIP_PIC_MASTER,
            KVM_IRQCHIP_PIC_SLAVE,
            KVM_IRQCHIP_IOAPIC,
        ];
        let irqchips = ids.map(|chip_id| {
            let mut chip = kvm_irqchip {
                chip_id,
                ..Default::default()
            };
            vm.get_irqchip(&mut chip).ok().map(|()| chip)
        });
        Self {
            irqchips,
            pit2: vm.get_pit2().ok(),
            clock: vm.get_clock().ok(),
        }
    }

    pub fn restore(&self, vm: &VmFd) -> Result<()> {
        for chip in self.irqchips.iter().flatten() {
            vm.set_irqchip(chip).kvm("KVM_SET_IRQCHIP")?;
        }
        if let Some(pit) = &self.pit2 {
            vm.set_pit2(pit).kvm("KVM_SET_PIT2")?;
        }
        if let Some(mut clk) = self.clock {
            clk.flags = 0;
            vm.set_clock(&clk).kvm("KVM_SET_CLOCK")?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct PlatformStateSnapshot {
    pub serial: SerialSnapshot,
    pub cmos: CmosSnapshot,
    pub acpi_pm: AcpiPmSnapshot,
    pub pflash: Option<PflashSnapshot>,
    pub pci_config_address: u32,
    pub pci_devices: Vec<PciDeviceSnapshot>,
}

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
                let overridden: HashSet<u64> = self.epochs[active_idx + 1..]
                    .iter()
                    .flat_map(|ep| ep.delta_pages.keys().copied())
                    .collect();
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
        for &(disk_idx, ref snap_path) in &self.epochs[target_idx].disk_snapshots {
            if ctx.disks.get(disk_idx).is_none() || !snap_path.is_file() {
                return Err(RewindError::PreMutation(VmmError::Config(format!(
                    "disk snapshot '{}' is missing for checkpoint '{name}'",
                    snap_path.display()
                ))));
            }
        }

        let start = Instant::now();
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
        let (lo, hi) = (target_idx.min(active_idx) + 1, target_idx.max(active_idx));
        if lo <= hi {
            for ep in &self.epochs[lo..=hi] {
                pages_to_restore.extend(ep.delta_pages.keys().copied());
            }
        }

        // Point of no return: mutations begin.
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
            let data = self
                .lookup_page_at_epoch(target_idx, gpa)
                .unwrap_or(&zero_page);
            ctx.mem
                .write_slice_untracked(gpa, data)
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
        let removed = self.epochs.remove(idx);
        cleanup_disk_snapshots(&removed.disk_snapshots);
        if self.epochs.is_empty() {
            self.base_pages.clear();
            self.pending_reconcile_pages.clear();
            self.active_epoch_idx = None;
            if self.dirty_logging_enabled {
                let _ = set_dirty_logging_flags(ctx.vm, ctx.mem, ctx.smm, false);
                ctx.mem.set_userspace_dirty_tracking(false);
                self.dirty_logging_enabled = false;
            }
            return Ok(true);
        }
        if self.active_epoch_idx == Some(idx) {
            self.pending_reconcile_pages
                .extend(removed.delta_pages.keys().copied());
        }
        if idx == 0 {
            self.base_pages.extend(self.epochs[0].delta_pages.drain());
        } else if idx < self.epochs.len() {
            for (gpa, page) in removed.delta_pages {
                self.epochs[idx].delta_pages.entry(gpa).or_insert(page);
            }
        }
        self.active_epoch_idx = self.active_epoch_idx.map(|a| {
            if a == idx {
                idx.saturating_sub(1).min(self.epochs.len() - 1)
            } else if a > idx {
                a - 1
            } else {
                a
            }
        });
        Ok(true)
    }

    fn lookup_page_at_epoch(&self, epoch_idx: usize, gpa: u64) -> Option<&[u8; PAGE_SIZE]> {
        (0..=epoch_idx)
            .rev()
            .find_map(|i| self.epochs[i].delta_pages.get(&gpa))
            .or_else(|| self.base_pages.get(&gpa))
            .map(AsRef::as_ref)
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
            let mut gpa = range_gpa & !(PAGE_SIZE as u64 - 1);
            let end_gpa = (range_gpa + range_len).div_ceil(PAGE_SIZE as u64) * (PAGE_SIZE as u64);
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
                .kvm("KVM_SET_USER_MEMORY_REGION(dirty_log)")?;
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
            .kvm("KVM_GET_DIRTY_LOG")?;
        for (word_idx, &word) in bitmap.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let gpa = region_gpa
                    + ((word_idx * 64 + bits.trailing_zeros() as usize) as u64)
                        * (PAGE_SIZE as u64);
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
