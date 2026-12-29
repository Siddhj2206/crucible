//! Sub-50ms Copy-on-Write (CoW) VM Checkpoint & Rewind engine.
//!
//! Uses KVM dirty-page tracking (`KVM_MEM_LOG_DIRTY_PAGES` + `KVM_GET_DIRTY_LOG`)
//! combined with `GuestMemory` userspace DMA dirty tracking to record sparse
//! memory epochs, paired with Linux `FICLONE` reflinks for instant O(1) disk
//! snapshots. Rewinding restores only the 4 KiB pages dirtied since the target
//! checkpoint, achieving sub-5ms interactive rollbacks.

#![allow(
    unsafe_code,
    reason = "Audited KVM_SET_USER_MEMORY_REGION dirty-log toggle and VCPU register/MSR capture"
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
use crate::kvm::{SmmController, map_kvm_err};
use crate::memory::GuestMemory;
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
    /// Captures all registers, FPU/XSAVE, LAPIC, MP state, events, XCRs, and key MSRs from `vcpu`.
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

    /// Restores this snapshot back into `vcpu`, propagating any KVM error.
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
        if let Some(chip) = &self.pic_master {
            vm.set_irqchip(chip)
                .map_err(|e| map_kvm_err("KVM_SET_IRQCHIP(pic_master)", e))?;
        }
        if let Some(chip) = &self.pic_slave {
            vm.set_irqchip(chip)
                .map_err(|e| map_kvm_err("KVM_SET_IRQCHIP(pic_slave)", e))?;
        }
        if let Some(chip) = &self.ioapic {
            vm.set_irqchip(chip)
                .map_err(|e| map_kvm_err("KVM_SET_IRQCHIP(ioapic)", e))?;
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

/// Quiesced platform references passed to [`CheckpointEngine`] while all vCPUs are parked.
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
    devices: VmDeviceSnapshot,
    /// Sparse 4 KiB pages that differed from the previous epoch when this checkpoint was taken.
    delta_pages: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
    /// `(disk_index, snapshot_file_path)` for each writable disk snapshotted via `FICLONE`.
    disk_snapshots: Vec<(usize, PathBuf)>,
}

/// Tracks KVM dirty-page epochs, userspace DMA dirty pages, and CoW `FICLONE` disk snapshots.
pub struct CheckpointEngine {
    snapshot_dir: PathBuf,
    dirty_logging_enabled: bool,
    /// Sparse non-zero 4 KiB pages captured at the first checkpoint (epoch 0).
    base_pages: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
    epochs: Vec<MemoryEpoch>,
    /// Index of the epoch currently active in guest RAM.
    active_epoch_idx: Option<usize>,
    /// Extra page GPAs that must be reconciled on the next rewind (e.g. after deleting
    /// the active epoch).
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

    /// Lists all stored checkpoints in creation order.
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

    /// Creates a named checkpoint while all vCPUs are quiesced.
    pub fn create_checkpoint(
        &mut self,
        name: &str,
        vcpus: Vec<VcpuSnapshot>,
        ctx: &QuiescedVm<'_>,
    ) -> Result<CheckpointInfo> {
        validate_checkpoint_name(name)?;
        if self.epochs.iter().any(|e| e.name == name) {
            return Err(VmmError::Config(format!(
                "checkpoint '{name}' already exists"
            )));
        }

        let start = Instant::now();

        // 1. Snapshot writable disks FIRST (before draining KVM dirty logs) so any
        //    disk error leaves memory dirty tracking completely intact.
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

        let devices = VmDeviceSnapshot::capture(ctx.vm);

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
            // Drain initial dirty logs so subsequent checkpoints see only new writes.
            let _ = collect_all_dirty_gpas(ctx.vm, ctx.mem, ctx.smm)?;
            self.dirty_logging_enabled = true;
            self.base_pages.len()
        } else {
            let mut dirty_gpas = collect_all_dirty_gpas(ctx.vm, ctx.mem, ctx.smm)?;
            dirty_gpas.extend(self.pending_reconcile_pages.drain());
            let mut page_buf = [0u8; PAGE_SIZE];
            for gpa in dirty_gpas {
                if ctx.mem.read_slice(gpa, &mut page_buf).is_ok() {
                    delta_pages.insert(gpa, Box::new(page_buf));
                }
            }
            // If we previously rewound to an earlier epoch `active_idx`, any pages that
            // differ between `epochs.last()` and `active_idx` must also be recorded so
            // walking backwards from this new epoch yields the exact state at `active_idx`.
            if let Some(active_idx) = self.active_epoch_idx
                && active_idx + 1 < self.epochs.len()
            {
                let mut overridden: HashSet<u64> = HashSet::new();
                for ep in &self.epochs[active_idx + 1..] {
                    overridden.extend(ep.delta_pages.keys().copied());
                }
                for gpa in overridden {
                    if !delta_pages.contains_key(&gpa)
                        && ctx.mem.read_slice(gpa, &mut page_buf).is_ok()
                    {
                        delta_pages.insert(gpa, Box::new(page_buf));
                    }
                }
            }
            delta_pages.len()
        };

        let elapsed_us = start.elapsed().as_micros() as u64;
        let created_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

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
            devices,
            delta_pages,
            disk_snapshots,
        });
        self.active_epoch_idx = Some(self.epochs.len() - 1);

        Ok(info)
    }

    /// Rewinds guest RAM, disks, and KVM in-kernel devices back to `name`, returning
    /// the saved vCPU snapshots for each vCPU thread to restore before resuming.
    pub fn rewind_to(
        &mut self,
        name: &str,
        ctx: &QuiescedVm<'_>,
    ) -> Result<(RewindReport, Vec<VcpuSnapshot>)> {
        let target_idx = self
            .epochs
            .iter()
            .position(|e| e.name == name)
            .ok_or_else(|| VmmError::Config(format!("checkpoint '{name}' not found")))?;

        let start = Instant::now();

        // 1. Restore writable disks FIRST before mutating guest RAM or device state so
        //    a disk failure never leaves RAM/CPU inconsistent.
        let mut restored_disks = 0usize;
        for &(disk_idx, ref snap_path) in &self.epochs[target_idx].disk_snapshots {
            if let Some(disk) = ctx.disks.get(disk_idx) {
                disk.restore_from(snap_path)?;
                restored_disks += 1;
            }
        }

        // 2. Collect all pages dirtied since the last checkpoint or rewind (both KVM EPT
        //    writes and host userspace DMA writes).
        let mut pages_to_restore: HashSet<u64> = if self.dirty_logging_enabled {
            collect_all_dirty_gpas(ctx.vm, ctx.mem, ctx.smm)?
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        pages_to_restore.extend(self.pending_reconcile_pages.drain());

        // 3. Also include any pages modified in epochs between `target_idx` and `active_epoch_idx`.
        let active_idx = self.active_epoch_idx.unwrap_or(self.epochs.len() - 1);
        let (lo, hi) = if target_idx < active_idx {
            (target_idx + 1, active_idx)
        } else if target_idx > active_idx {
            (active_idx + 1, target_idx)
        } else {
            (1, 0) // empty range
        };
        if lo <= hi {
            for ep in &self.epochs[lo..=hi] {
                pages_to_restore.extend(ep.delta_pages.keys().copied());
            }
        }

        // 4. Restore ONLY the affected 4 KiB pages into GuestMemory (untracked).
        let zero_page = [0u8; PAGE_SIZE];
        let mut restored_pages = 0usize;
        for gpa in pages_to_restore {
            let page_data: &[u8; PAGE_SIZE] = self
                .lookup_page_at_epoch(target_idx, gpa)
                .unwrap_or(&zero_page);
            if ctx.mem.write_slice_untracked(gpa, page_data).is_ok() {
                restored_pages += 1;
            }
        }

        // 5. Restore KVM in-kernel IRQ chip, PIT2, and clock.
        self.epochs[target_idx].devices.restore(ctx.vm)?;
        let vcpus = self.epochs[target_idx].vcpus.clone();

        self.active_epoch_idx = Some(target_idx);
        let elapsed_us = start.elapsed().as_micros() as u64;

        Ok((
            RewindReport {
                name: name.to_owned(),
                restored_pages,
                restored_disks,
                elapsed_us,
            },
            vcpus,
        ))
    }

    /// Deletes a named checkpoint while preserving epoch consistency for remaining checkpoints.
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

        // If we removed the active epoch, mark its delta keys as needing reconciliation
        // against the replacement active epoch on the next checkpoint or rewind.
        if self.active_epoch_idx == Some(idx) {
            self.pending_reconcile_pages
                .extend(removed.delta_pages.keys().copied());
        }

        if idx == 0 {
            // Epoch 1 becomes the new base: fold its delta into `base_pages`.
            let next = &mut self.epochs[0];
            for (gpa, page) in next.delta_pages.drain() {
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
        let total_pages: usize = ranges
            .iter()
            .map(|(_, len)| (*len as usize).div_ceil(PAGE_SIZE))
            .sum();
        self.base_pages.reserve(total_pages);

        let mut page_buf = [0u8; PAGE_SIZE];
        for (range_gpa, range_len) in ranges {
            // Align to page boundaries so every page overlapping the extent is captured.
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
        // Only remove snapshot files and per-checkpoint directories we created;
        // never recursively delete an arbitrary caller-supplied `snapshot_dir`.
        for ep in &self.epochs {
            cleanup_disk_snapshots(&ep.disk_snapshots);
        }
        let _ = std::fs::remove_dir(&self.snapshot_dir);
    }
}

fn cleanup_disk_snapshots(snaps: &[(usize, PathBuf)]) {
    for (_, path) in snaps {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Authoritative iterator over registered KVM AS0 RAM slots `(slot, gpa, size, host_ptr)`.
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
            if word == 0 {
                continue;
            }
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let page_idx = word_idx * 64 + bit;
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
