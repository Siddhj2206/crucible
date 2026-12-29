#![allow(
    unsafe_code,
    reason = "Audited KVM memory region registration and KVM_SET_SIGNAL_MASK vCPU kick"
)]

use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_MEM_READONLY, KVM_MP_STATE_UNINITIALIZED, kvm_mp_state, kvm_pit_config, kvm_regs,
    kvm_userspace_memory_region,
};
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};
use vmm_sys_util::eventfd::EventFd;

use crate::acpi::PCI_RESET_PORT;
use crate::boot::{
    KVM_IDENTITY_MAP_ADDR, KVM_TSS_ADDR, configure_vcpu_for_linux_64bit, load_linux_bzimage,
};
use crate::checkpoint::{
    CheckpointEngine, CheckpointInfo, PlatformStateSnapshot, QuiescedVm, RewindError, RewindReport,
    SnapshotSupport, VcpuSnapshot,
};
use crate::cua::FrameSurface;
use crate::cua_server::CuaServer;
use crate::display_proto::DisplayServer;
use crate::error::{Result, VmmError};
use crate::firmware::{AcpiPm, CMOS_DATA_PORT, CMOS_INDEX_PORT, CmosRtc, FwCfg, OVMF_DEBUG_PORT};
use crate::kvm::{
    GuestOsFamily, IrqRouter, KVM_SMM_ADDRESS_SPACE, KvmSlotManager, SmmController,
    build_vcpu_cpuid, kvm_slot_with_as, map_kvm_err,
};
use crate::layout::{FIRMWARE_TOP_GPA, MachineLayout};
use crate::memory::{DmaMemory, GuestMemory};
use crate::pci::PciBus;
use crate::pflash::CfiPflash01;
use crate::serial::{COM1_IRQ, COM1_PORT_BASE, COM1_PORT_END, Serial16550};
use crate::tpm::TpmCrb;
use crate::virtio::VirtioRng;
use crate::virtio::blk::{DiskCheckpointHandle, VirtioBlk};
use crate::virtio::gpu::{GPU_SHM_BAR_SIZE, Gpu3dConfig, VirtioGpu};
use crate::virtio::input::{VirtioInput, VirtioInputKind, VirtioInputMux};
use crate::virtio::scsi::VirtioScsiCdrom;
use crate::virtio::snd::VirtioSnd;
use crate::virtio::vhost::{VhostBackend, derive_vm_mac};

const VCPU_KICK_SIGNAL: libc::c_int = libc::SIGUSR1;
/// `_IOW(0xAE, 0x8b, struct kvm_signal_mask)` on Linux x86_64.
const KVM_SET_SIGNAL_MASK: libc::Ioctl = 0x4004_ae8b as libc::Ioctl;
const MAX_FIRMWARE_LOG_BYTES: usize = 256 * 1024;
const QUIESCE_TIMEOUT: Duration = Duration::from_secs(5);

static INSTALL_KICK_HANDLER: Once = Once::new();

#[repr(C)]
struct KvmSignalMask {
    len: u32,
    sigset: [u8; 8],
}

/// Async-signal-safe empty handler: `KVM_SET_SIGNAL_MASK` unblocks `SIGUSR1` atomically
/// only while inside `ioctl(KVM_RUN)`, so kicks interrupt `KVM_RUN` with `EINTR` with
/// zero raw pointers and zero Rust aliasing UB.
extern "C" fn vcpu_kick_noop(_sig: libc::c_int) {}

fn ensure_vcpu_kick_handler() {
    INSTALL_KICK_HANDLER.call_once(|| {
        // SAFETY: Installs an empty handler without `SA_RESTART` so `SIGUSR1` interrupts `KVM_RUN`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = vcpu_kick_noop as *const () as libc::sighandler_t;
            sa.sa_flags = 0;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(VCPU_KICK_SIGNAL, &sa, std::ptr::null_mut());
        }
    });
}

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
    LinuxDirect {
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        cmdline: String,
    },
    RealModePayload {
        load_addr: u64,
        code: Vec<u8>,
    },
    UefiFirmware {
        code: PathBuf,
        vars: PathBuf,
        vars_writable: bool,
    },
}

/// A `vhost-user` shared folder (`virtiofsd`) endpoint.
#[derive(Debug, Clone)]
pub struct SharedFsSpec {
    pub tag: String,
    pub socket_path: PathBuf,
}

/// Configuration for a Crucible native VMM instance.
#[derive(Debug, Clone)]
pub struct VmSpec {
    pub vcpus: u32,
    pub memory_mib: u32,
    pub os_family: GuestOsFamily,
    pub boot: BootSource,
    pub enable_rng: bool,
    pub enable_gpu: bool,
    pub enable_3d: bool,
    pub allow_venus: bool,
    pub enable_audio: bool,
    pub display_size: (u32, u32),
    pub disks: Vec<DiskSpec>,
    pub cdrom_iso: Option<PathBuf>,
    pub display_socket: Option<PathBuf>,
    pub cua_socket: Option<PathBuf>,
    pub checkpoint_dir: Option<PathBuf>,
    pub serial_log: Option<PathBuf>,
    pub vhost_net_socket: Option<PathBuf>,
    pub vm_name: Option<String>,
    pub shared_fs: Vec<SharedFsSpec>,
    pub vsock_cid: Option<u64>,
    pub enable_smm: bool,
    pub tpm_socket: Option<PathBuf>,
}

impl VmSpec {
    /// Minimal 1-vCPU, 16 MiB headless spec with all optional devices disabled.
    pub fn minimal(boot: BootSource) -> Self {
        Self {
            vcpus: 1,
            memory_mib: 16,
            os_family: GuestOsFamily::LinuxKvm,
            boot,
            enable_rng: false,
            enable_gpu: false,
            enable_3d: false,
            allow_venus: false,
            enable_audio: false,
            display_size: (1280, 720),
            disks: Vec::new(),
            cdrom_iso: None,
            display_socket: None,
            cua_socket: None,
            checkpoint_dir: None,
            serial_log: None,
            vhost_net_socket: None,
            vm_name: None,
            shared_fs: Vec::new(),
            vsock_cid: None,
            enable_smm: false,
            tpm_socket: None,
        }
    }
}

/// Stop condition for deterministic runs and automated tests.
#[derive(Debug, Clone)]
pub struct RunBudget {
    pub max_exits: u64,
    pub timeout: Option<Duration>,
    pub stop_on_serial_contains: Option<String>,
    pub stop_on_firmware_log_contains: Option<String>,
    pub stop_on_first_frame: bool,
    pub trace_firmware_log: bool,
}

impl Default for RunBudget {
    fn default() -> Self {
        Self {
            max_exits: 2_000_000,
            timeout: Some(Duration::from_secs(10)),
            stop_on_serial_contains: None,
            stop_on_firmware_log_contains: None,
            stop_on_first_frame: false,
            trace_firmware_log: false,
        }
    }
}

impl RunBudget {
    /// Unbounded production run budget (runs until guest shutdown, reset, or host signal).
    pub fn unlimited() -> Self {
        Self {
            max_exits: u64::MAX,
            timeout: None,
            stop_on_serial_contains: None,
            stop_on_firmware_log_contains: None,
            stop_on_first_frame: false,
            trace_firmware_log: false,
        }
    }
}

/// Explicit VM lifecycle state tracked by [`LifecycleCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmLifecycleState {
    Created,
    Starting,
    Running,
    Pausing,
    Paused,
    Resuming,
    Quiescing,
    Restoring,
    Resetting,
    Stopping,
    Stopped,
    Failed,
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
    Reset,
    Failed,
    SerialMatched,
    FirmwareLogMatched,
    FirstFrameRendered,
    MaxExitsReached,
    TimedOut,
}

#[derive(Default)]
enum PauseCommand {
    #[default]
    None,
    Capture {
        op_gen: u64,
    },
    Restore {
        op_gen: u64,
        snaps: Vec<VcpuSnapshot>,
    },
}

struct LifecycleInner {
    lifecycle: VmLifecycleState,
    stop_reason: Option<StopReason>,
    active_vcpus: u32,
    paused_vcpus: u32,
    next_op_gen: u64,
    command: PauseCommand,
    acked_count: u32,
    captured: Vec<VcpuSnapshot>,
    op_error: Option<String>,
}

impl Default for LifecycleInner {
    fn default() -> Self {
        Self {
            lifecycle: VmLifecycleState::Created,
            stop_reason: None,
            active_vcpus: 0,
            paused_vcpus: 0,
            next_op_gen: 0,
            command: PauseCommand::None,
            acked_count: 0,
            captured: Vec::new(),
            op_error: None,
        }
    }
}

/// Serializes global VM lifecycle transitions (`Created -> Running -> Paused/Quiescing -> Stopped/Failed`)
/// and provides synchronous, observable vCPU pause/quiesce/restore coordination.
struct LifecycleCoordinator {
    pause_requested: AtomicBool,
    stop_requested: AtomicBool,
    op_lock: Mutex<()>,
    inner: Mutex<LifecycleInner>,
    all_paused_cv: Condvar,
    resume_cv: Condvar,
}

impl LifecycleCoordinator {
    fn new() -> Self {
        Self {
            pause_requested: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            op_lock: Mutex::new(()),
            inner: Mutex::new(LifecycleInner::default()),
            all_paused_cv: Condvar::new(),
            resume_cv: Condvar::new(),
        }
    }

    fn state(&self) -> VmLifecycleState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lifecycle
    }

    fn set_state(&self, next: VmLifecycleState) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lifecycle = next;
    }

    fn is_pause_requested(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }

    fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    fn register_vcpu(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.active_vcpus = st.active_vcpus.saturating_add(1);
    }

    fn unregister_vcpu(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.active_vcpus = st.active_vcpus.saturating_sub(1);
        self.all_paused_cv.notify_all();
    }

    fn begin_stop(&self, reason: StopReason) {
        {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop_reason.is_none() {
                st.stop_reason = Some(reason.clone());
            }
            st.lifecycle = match reason {
                StopReason::Reset => VmLifecycleState::Resetting,
                StopReason::Failed => VmLifecycleState::Failed,
                _ => VmLifecycleState::Stopping,
            };
        }
        self.stop_requested.store(true, Ordering::Release);
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cv.notify_all();
        self.all_paused_cv.notify_all();
    }

    fn wait_until_quiesced<'a>(
        &self,
        mut st: std::sync::MutexGuard<'a, LifecycleInner>,
        require_acks: bool,
    ) -> std::sync::MutexGuard<'a, LifecycleInner> {
        let deadline = Instant::now() + QUIESCE_TIMEOUT;
        while (st.active_vcpus == 0
            || st.paused_vcpus < st.active_vcpus
            || (require_acks && st.acked_count < st.active_vcpus))
            && !self.is_stop_requested()
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (next, _) = self
                .all_paused_cv
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = next;
        }
        st
    }

    fn pause_sync(&self, kick: impl Fn()) -> Result<()> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.lifecycle == VmLifecycleState::Paused {
                return Ok(());
            }
            if self.is_stop_requested()
                || matches!(
                    st.lifecycle,
                    VmLifecycleState::Stopping
                        | VmLifecycleState::Stopped
                        | VmLifecycleState::Failed
                )
            {
                return Err(VmmError::Config("VM is stopping or stopped".into()));
            }
            st.lifecycle = VmLifecycleState::Pausing;
            self.pause_requested.store(true, Ordering::Release);
        }
        kick();
        let mut st =
            self.wait_until_quiesced(self.inner.lock().unwrap_or_else(|e| e.into_inner()), false);
        if st.active_vcpus > 0 && st.paused_vcpus >= st.active_vcpus && !self.is_stop_requested() {
            st.lifecycle = VmLifecycleState::Paused;
            Ok(())
        } else {
            if !self.is_stop_requested() {
                self.pause_requested.store(false, Ordering::Release);
                st.lifecycle = VmLifecycleState::Running;
                self.resume_cv.notify_all();
            }
            Err(VmmError::Config(
                "timed out waiting for all vCPUs to pause".into(),
            ))
        }
    }

    fn resume_sync(&self) {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            st.lifecycle,
            VmLifecycleState::Paused | VmLifecycleState::Pausing
        ) {
            st.lifecycle = VmLifecycleState::Resuming;
            self.pause_requested.store(false, Ordering::Release);
            self.resume_cv.notify_all();
            st.lifecycle = VmLifecycleState::Running;
        }
    }

    fn park_vcpu(&self, vcpu_id: u32, vcpu: &VcpuFd) {
        let mut handled_gen = 0u64;
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.paused_vcpus = st.paused_vcpus.saturating_add(1);
        if st.paused_vcpus >= st.active_vcpus {
            self.all_paused_cv.notify_all();
        }

        while self.is_pause_requested() && !self.is_stop_requested() {
            match &st.command {
                PauseCommand::Capture { op_gen } if *op_gen != handled_gen => {
                    let g = *op_gen;
                    drop(st);
                    let res = VcpuSnapshot::capture(vcpu, vcpu_id);
                    st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    match res {
                        Ok(snap) => st.captured.push(snap),
                        Err(err) if st.op_error.is_none() => st.op_error = Some(err.to_string()),
                        Err(_) => {}
                    }
                    handled_gen = g;
                    st.acked_count = st.acked_count.saturating_add(1);
                    if st.acked_count >= st.active_vcpus {
                        self.all_paused_cv.notify_all();
                    }
                    continue;
                }
                PauseCommand::Restore { op_gen, snaps } if *op_gen != handled_gen => {
                    let g = *op_gen;
                    let my_snap = snaps.iter().find(|s| s.id == vcpu_id).cloned();
                    drop(st);
                    let res = match my_snap {
                        Some(snap) => snap.restore(vcpu),
                        None => Err(VmmError::Config(format!(
                            "missing vCPU {vcpu_id} snapshot during rewind"
                        ))),
                    };
                    st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Err(err) = res
                        && st.op_error.is_none()
                    {
                        st.op_error = Some(err.to_string());
                    }
                    handled_gen = g;
                    st.acked_count = st.acked_count.saturating_add(1);
                    if st.acked_count >= st.active_vcpus {
                        self.all_paused_cv.notify_all();
                    }
                    continue;
                }
                _ => {}
            }
            st = self.resume_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.paused_vcpus = st.paused_vcpus.saturating_sub(1);
    }
}

/// Shared platform state accessed by all vCPU threads via fine-grained per-device locks
/// (zero global BQL and zero global PCI bus lock).
struct SharedPlatform {
    generation: u64,
    vm: Arc<VmFd>,
    memory: Arc<GuestMemory>,
    dma_memory: DmaMemory,
    irqs: Arc<IrqRouter>,
    serial: Mutex<Serial16550>,
    pci_bus: PciBus,
    pflash: Mutex<Option<CfiPflash01>>,
    tpm: Mutex<Option<TpmCrb>>,
    smm: Option<Arc<SmmController>>,
    kvm_slots: Option<Arc<KvmSlotManager>>,
    cmos: Mutex<CmosRtc>,
    acpi_pm: Mutex<AcpiPm>,
    fw_cfg: Mutex<FwCfg>,
    firmware_log: Mutex<Vec<u8>>,
    surface: Arc<FrameSurface>,
    disks: Vec<DiskCheckpointHandle>,
    checkpoints: Mutex<CheckpointEngine>,
    lifecycle: LifecycleCoordinator,
    total_exits: AtomicU64,
    vcpu_smi_pending: Vec<AtomicBool>,
    vcpu_tids: Mutex<Vec<(u32, libc::pthread_t)>>,
    stop_evt: EventFd,
}

impl SharedPlatform {
    fn kick_all_vcpus(&self) {
        let tids = self.vcpu_tids.lock().unwrap_or_else(|e| e.into_inner());
        for &(_, tid) in tids.iter() {
            // SAFETY: `tid` is an active vCPU thread registered by `VcpuThreadGuard`.
            unsafe {
                let _ = libc::pthread_kill(tid, VCPU_KICK_SIGNAL);
            }
        }
    }

    fn request_stop(&self, reason: StopReason) {
        self.lifecycle.begin_stop(reason);
        let _ = self.stop_evt.write(1);
        self.surface.wake_waiters();
        self.kick_all_vcpus();
    }

    fn validate_snapshot_profile(&self) -> Result<()> {
        let mut blockers = self.pci_bus.snapshot_blockers();
        if self.tpm.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            blockers.push(("swtpm".into(), SnapshotSupport::ExternalState));
        }
        if self.smm.is_some() {
            blockers.push(("smm-tseg".into(), SnapshotSupport::Unsupported));
        }
        if !blockers.is_empty() {
            let desc = blockers
                .into_iter()
                .map(|(name, sup)| format!("{name} ({sup:?})"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(VmmError::Config(format!(
                "live checkpoint/rewind unavailable for this VM profile: {desc}"
            )));
        }
        Ok(())
    }

    fn capture_platform_state(&self) -> PlatformStateSnapshot {
        let (pci_config_address, pci_devices) = self.pci_bus.capture_state();
        PlatformStateSnapshot {
            serial: self
                .serial
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot(),
            cmos: self
                .cmos
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot(),
            acpi_pm: self
                .acpi_pm
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot(),
            pflash: self
                .pflash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(CfiPflash01::snapshot),
            pci_config_address,
            pci_devices,
        }
    }

    fn restore_platform_state(&self, snap: &PlatformStateSnapshot) -> Result<()> {
        self.serial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore(&snap.serial);
        self.cmos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore(&snap.cmos);
        self.acpi_pm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore(&snap.acpi_pm);
        if let Some(pf_snap) = &snap.pflash
            && let Some(pf) = self
                .pflash
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
        {
            pf.restore(pf_snap)?;
        }
        self.pci_bus
            .restore_state(snap.pci_config_address, &snap.pci_devices)?;
        Ok(())
    }

    fn with_vcpus_paused<R>(
        &self,
        capture_vcpus: bool,
        f: impl FnOnce(
            Vec<VcpuSnapshot>,
        ) -> std::result::Result<(R, Option<Vec<VcpuSnapshot>>), RewindError>,
    ) -> Result<R> {
        let _op = self
            .lifecycle
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.lifecycle.is_stop_requested() {
            return Err(VmmError::Config("VM is stopping".into()));
        }

        let prev_state = {
            let mut st = self
                .lifecycle
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = st.lifecycle;
            st.lifecycle = VmLifecycleState::Quiescing;
            st.command = PauseCommand::None;
            st.acked_count = 0;
            st.captured.clear();
            st.op_error = None;
            if capture_vcpus {
                st.next_op_gen = st.next_op_gen.wrapping_add(1).max(1);
                st.command = PauseCommand::Capture {
                    op_gen: st.next_op_gen,
                };
            }
            self.lifecycle
                .pause_requested
                .store(true, Ordering::Release);
            self.lifecycle.resume_cv.notify_all();
            prev
        };
        let was_paused = prev_state == VmLifecycleState::Paused;
        self.kick_all_vcpus();

        let captured = {
            let mut st = self.lifecycle.wait_until_quiesced(
                self.lifecycle
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                capture_vcpus,
            );
            let ok = st.active_vcpus > 0
                && st.paused_vcpus >= st.active_vcpus
                && (!capture_vcpus || st.acked_count >= st.active_vcpus)
                && !self.lifecycle.is_stop_requested();
            let err = st.op_error.take();
            let snaps = std::mem::take(&mut st.captured);
            st.command = PauseCommand::None;
            if !ok || err.is_some() {
                if !was_paused && !self.lifecycle.is_stop_requested() {
                    self.lifecycle
                        .pause_requested
                        .store(false, Ordering::Release);
                    st.lifecycle = VmLifecycleState::Running;
                    self.lifecycle.resume_cv.notify_all();
                } else if was_paused {
                    st.lifecycle = VmLifecycleState::Paused;
                }
                return Err(VmmError::Config(err.unwrap_or_else(|| {
                    "timed out waiting for all vCPUs to quiesce".into()
                })));
            }
            snaps
        };

        // Quiesce all local PCI/VirtIO device workers while vCPUs are parked.
        self.pci_bus.quiesce_all();

        let (ret, restore_vcpus, fatal) = match f(captured) {
            Ok((r, restore)) => (Ok(r), restore, false),
            Err(e) => {
                let is_fatal = e.is_fatal();
                (Err(e.into_vmm_error()), None, is_fatal)
            }
        };

        if fatal {
            // Never resume a VM after a partial post-mutation restore failure.
            self.request_stop(StopReason::Failed);
            return ret;
        }

        if let Some(snaps) = restore_vcpus {
            let mut st = self
                .lifecycle
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.lifecycle = VmLifecycleState::Restoring;
            st.acked_count = 0;
            st.op_error = None;
            st.next_op_gen = st.next_op_gen.wrapping_add(1).max(1);
            st.command = PauseCommand::Restore {
                op_gen: st.next_op_gen,
                snaps,
            };
            self.lifecycle.resume_cv.notify_all();

            let mut st = self.lifecycle.wait_until_quiesced(st, true);
            let err = st.op_error.take();
            let all_acked = st.acked_count >= st.active_vcpus;
            st.command = PauseCommand::None;
            if !all_acked || err.is_some() {
                drop(st);
                self.request_stop(StopReason::Failed);
                return Err(VmmError::Config(err.unwrap_or_else(|| {
                    "timed out waiting for vCPUs to restore checkpoint state".into()
                })));
            }
        }

        self.pci_bus.resume_all();

        let mut st = self
            .lifecycle
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.lifecycle.is_stop_requested() {
            if was_paused {
                st.lifecycle = VmLifecycleState::Paused;
            } else {
                self.lifecycle
                    .pause_requested
                    .store(false, Ordering::Release);
                st.lifecycle = VmLifecycleState::Running;
                self.lifecycle.resume_cv.notify_all();
            }
        }
        ret
    }

    fn broadcast_smi_to_others(&self, sender_vcpu_id: u32) {
        for (idx, flag) in self.vcpu_smi_pending.iter().enumerate() {
            if idx as u32 != sender_vcpu_id {
                flag.store(true, Ordering::Release);
            }
        }
        let tids = self.vcpu_tids.lock().unwrap_or_else(|e| e.into_inner());
        for &(id, tid) in tids.iter() {
            if id != sender_vcpu_id {
                // SAFETY: `tid` is an active vCPU thread registered by `VcpuThreadGuard`.
                unsafe {
                    let _ = libc::pthread_kill(tid, VCPU_KICK_SIGNAL);
                }
            }
        }
    }
}

/// Thread-safe handle to control a single [`VmmMachine`] instance.
#[derive(Clone)]
pub struct VmmControlHandle {
    platform: Arc<SharedPlatform>,
}

impl VmmControlHandle {
    pub fn generation(&self) -> u64 {
        self.platform.generation
    }

    pub fn state(&self) -> VmLifecycleState {
        self.platform.lifecycle.state()
    }

    pub fn request_shutdown(&self) {
        self.platform.request_stop(StopReason::Shutdown);
    }

    pub fn request_reset(&self) {
        self.platform.request_stop(StopReason::Reset);
    }

    pub fn send_serial_input(&self, bytes: &[u8]) {
        let raise = self
            .platform
            .serial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enqueue_input(bytes);
        if raise {
            let _ = self.platform.irqs.pulse_irq(COM1_IRQ);
        }
    }

    pub fn request_power_button(&self) {
        let _ = self
            .platform
            .acpi_pm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trigger_power_button();
        let _ = self.platform.irqs.pulse_irq(9);
    }

    pub fn snapshot_rgba(&self) -> (u32, u32, u64, Vec<u8>) {
        self.platform.surface.snapshot_rgba()
    }

    /// Synchronously pauses all active vCPU threads and waits until `Paused` is observed.
    pub fn pause(&self) -> Result<()> {
        self.platform
            .lifecycle
            .pause_sync(|| self.platform.kick_all_vcpus())
    }

    /// Resumes all paused vCPU threads.
    pub fn resume(&self) {
        self.platform.lifecycle.resume_sync();
    }

    /// Returns `true` only when all vCPUs are actually observed in [`VmLifecycleState::Paused`].
    pub fn is_paused(&self) -> bool {
        self.state() == VmLifecycleState::Paused
    }

    fn quiesced_ctx(&self) -> QuiescedVm<'_> {
        QuiescedVm {
            vm: &self.platform.vm,
            mem: &self.platform.memory,
            smm: self.platform.smm.as_deref(),
            disks: &self.platform.disks,
        }
    }

    pub fn checkpoint(&self, name: &str) -> Result<CheckpointInfo> {
        self.platform.validate_snapshot_profile()?;
        let ctx = self.quiesced_ctx();
        self.platform.with_vcpus_paused(true, |vcpus| {
            let platform_snap = self.platform.capture_platform_state();
            let mut engine = self
                .platform
                .checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let info = engine
                .create_checkpoint(name, vcpus, platform_snap, &ctx)
                .map_err(RewindError::PreMutation)?;
            Ok((info, None))
        })
    }

    pub fn rewind(&self, name: &str) -> Result<RewindReport> {
        self.platform.validate_snapshot_profile()?;
        let ctx = self.quiesced_ctx();
        self.platform.with_vcpus_paused(false, |_| {
            let mut engine = self
                .platform
                .checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (report, vcpus) =
                engine.rewind_to(name, &ctx, |ps| self.platform.restore_platform_state(ps))?;
            Ok((report, Some(vcpus)))
        })
    }

    pub fn list_checkpoints(&self) -> Vec<CheckpointInfo> {
        self.platform
            .checkpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list()
    }

    pub fn delete_checkpoint(&self, name: &str) -> Result<bool> {
        let ctx = self.quiesced_ctx();
        self.platform
            .checkpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .delete(name, &ctx)
    }
}

#[derive(Default)]
struct RuntimeShared {
    active: Option<VmmControlHandle>,
    generation: u64,
    shutdown_requested: bool,
}

/// Stable cross-reset control handle owned by [`VmmRuntime`] (used by `vmm.sock` and signal handlers).
#[derive(Clone, Default)]
pub struct VmmRuntimeHandle {
    shared: Arc<Mutex<RuntimeShared>>,
}

impl VmmRuntimeHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self) -> u64 {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    pub fn state(&self) -> VmLifecycleState {
        self.active()
            .map_or(VmLifecycleState::Stopped, |c| c.state())
    }

    pub fn request_shutdown(&self) {
        let ctl = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown_requested = true;
            st.active.clone()
        };
        if let Some(ctl) = ctl {
            ctl.request_shutdown();
        }
    }

    pub fn request_reset(&self) {
        if let Some(ctl) = self.active() {
            ctl.request_reset();
        }
    }

    pub fn request_power_button(&self) {
        if let Some(ctl) = self.active() {
            ctl.request_power_button();
        }
    }

    pub fn pause(&self) -> Result<()> {
        match self.active() {
            Some(ctl) => ctl.pause(),
            None => Err(VmmError::Config("no active VM instance".into())),
        }
    }

    pub fn resume(&self) {
        if let Some(ctl) = self.active() {
            ctl.resume();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.active().is_some_and(|c| c.is_paused())
    }

    pub fn send_serial_input(&self, bytes: &[u8]) {
        if let Some(ctl) = self.active() {
            ctl.send_serial_input(bytes);
        }
    }

    fn active(&self) -> Option<VmmControlHandle> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .clone()
    }
}

/// Owns VM instance generations, startup, guest-initiated resets (`StopReason::Reset`),
/// and TPM preservation across reboots so callers never implement reset loops.
pub struct VmmRuntime;

impl VmmRuntime {
    /// Runs `spec` across guest resets until shutdown, halt, failure, or budget exhaustion.
    pub fn run(
        spec: &VmSpec,
        budget: &RunBudget,
        handle: &VmmRuntimeHandle,
        mut on_instance_ready: impl FnMut(&VmmMachine, u64),
    ) -> Result<VmRunSummary> {
        loop {
            let generation = {
                let mut st = handle.shared.lock().unwrap_or_else(|e| e.into_inner());
                if st.shutdown_requested {
                    return Ok(VmRunSummary {
                        exits: 0,
                        elapsed: Duration::ZERO,
                        stop_reason: StopReason::Shutdown,
                        serial_output: String::new(),
                        firmware_log: String::new(),
                        frame_generation: 0,
                    });
                }
                st.generation = st.generation.saturating_add(1);
                st.generation
            };

            let mut machine = VmmMachine::create_with_generation(spec, generation)?;
            let ctl = machine.control_handle();
            let already_stopping = {
                let mut st = handle.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.active = Some(ctl.clone());
                st.shutdown_requested
            };
            if already_stopping {
                ctl.request_shutdown();
            }
            on_instance_ready(&machine, generation);

            let run_res = machine.run(budget);
            {
                let mut st = handle.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.active = None;
            }
            let summary = run_res?;
            if summary.stop_reason == StopReason::Reset {
                // Keep `swtpm` running across guest reboots so the next generation reconnects.
                machine.preserve_tpm_on_drop();
                continue;
            }
            return Ok(summary);
        }
    }
}

fn register_mem_region(
    vm: &VmFd,
    slot: u32,
    flags: u32,
    gpa: u64,
    size: u64,
    host_ptr: u64,
    enable_smm: bool,
) -> Result<()> {
    let region = kvm_userspace_memory_region {
        slot,
        flags,
        guest_phys_addr: gpa,
        memory_size: size,
        userspace_addr: host_ptr,
    };
    // SAFETY: Caller keeps backing `GuestMemory` alive for the lifetime of `vm`.
    unsafe {
        vm.set_user_memory_region(region)
            .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION", e))?;
    }
    if enable_smm {
        let smm_region = kvm_userspace_memory_region {
            slot: kvm_slot_with_as(slot, KVM_SMM_ADDRESS_SPACE),
            ..region
        };
        // SAFETY: Same backing memory mirrored into KVM Address Space 1 (SMM).
        unsafe {
            vm.set_user_memory_region(smm_region)
                .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION(smm)", e))?;
        }
    }
    Ok(())
}

/// Crucible's multi-vCPU native Rust KVM Virtual Machine Monitor runtime.
pub struct VmmMachine {
    _kvm: Kvm,
    _vm: Arc<VmFd>,
    _pflash_code: Option<GuestMemory>,
    _display_server: Option<DisplayServer>,
    _cua_server: Option<CuaServer>,
    input_mux: Option<VirtioInputMux>,
    gpu_3d_active: bool,
    gpu_venus_active: bool,
    vcpus: Vec<VcpuFd>,
    platform: Arc<SharedPlatform>,
}

impl VmmMachine {
    pub fn create(spec: &VmSpec) -> Result<Self> {
        Self::create_with_generation(spec, 1)
    }

    pub fn create_with_generation(spec: &VmSpec, generation: u64) -> Result<Self> {
        if spec.memory_mib == 0 {
            return Err(VmmError::Config("memory_mib must be > 0".into()));
        }
        let num_vcpus = spec.vcpus.clamp(1, 64);

        let kvm = Kvm::new()
            .map_err(|e| VmmError::KvmOpen(std::io::Error::from_raw_os_error(e.errno())))?;
        let api_ver = kvm.get_api_version();
        if api_ver != 12 {
            return Err(VmmError::UnsupportedKvmApi(api_ver));
        }

        let vm = Arc::new(
            kvm.create_vm()
                .map_err(|e| map_kvm_err("KVM_CREATE_VM", e))?,
        );
        vm.set_tss_address(KVM_TSS_ADDR as usize)
            .map_err(|e| map_kvm_err("KVM_SET_TSS_ADDR", e))?;
        vm.set_identity_map_address(KVM_IDENTITY_MAP_ADDR)
            .map_err(|e| map_kvm_err("KVM_SET_IDENTITY_MAP_ADDR", e))?;
        vm.create_irq_chip()
            .map_err(|e| map_kvm_err("KVM_CREATE_IRQCHIP", e))?;
        vm.create_pit2(kvm_pit_config {
            flags: 0,
            pad: [0; 15],
        })
        .map_err(|e| map_kvm_err("KVM_CREATE_PIT2", e))?;

        if spec.enable_smm && !kvm.check_extension(Cap::X86Smm) {
            return Err(VmmError::Config(
                "host KVM does not support KVM_CAP_X86_SMM (required for UEFI Secure Boot)".into(),
            ));
        }

        let mem_size = (spec.memory_mib as usize) * 1024 * 1024;
        let memory = Arc::new(GuestMemory::new(mem_size)?);
        for (idx, (gpa, size, host_ptr)) in memory.kvm_regions().into_iter().enumerate() {
            let slot = if idx == 0 { 0 } else { 3 };
            register_mem_region(&vm, slot, 0, gpa, size, host_ptr, spec.enable_smm)?;
        }

        let smm_ctrl = spec
            .enable_smm
            .then(|| Arc::new(SmmController::new(Arc::clone(&vm), Arc::clone(&memory))));
        let irqs = Arc::new(IrqRouter::new(Arc::clone(&vm)));
        let (disp_w, disp_h) = (spec.display_size.0.max(64), spec.display_size.1.max(64));
        let surface = Arc::new(FrameSurface::new(disp_w, disp_h));

        let mut pci_bus = PciBus::new_q35_modern_with_smm(smm_ctrl.clone());
        let mut boot_paths = Vec::new();
        let mut disk_checkpoint_handles = Vec::new();

        for disk in &spec.disks {
            let blk = VirtioBlk::open(&disk.path, disk.read_only, &disk.serial)?;
            if let Some(h) = blk.checkpoint_handle() {
                disk_checkpoint_handles.push(h);
            }
            let (slot, _) = pci_bus.add_virtio_device(0x01, 0x00, Box::new(blk));
            boot_paths.push(format!("/pci@i0cf8/scsi@{slot:x}/disk@0,0"));
        }
        if let Some(iso_path) = &spec.cdrom_iso {
            let cdrom = VirtioScsiCdrom::open(iso_path, "crucible-cdrom")?;
            let (slot, _) = pci_bus.add_virtio_device(0x01, 0x00, Box::new(cdrom));
            boot_paths.push(format!("/pci@i0cf8/scsi@{slot:x}/channel@0/disk@0,0"));
        }

        let mut display_server = None;
        let mut input_mux = None;
        let mut gpu_3d_active = false;
        let mut gpu_venus_active = false;
        let mut kvm_slots_mgr: Option<Arc<KvmSlotManager>> = None;

        if spec.enable_gpu {
            let (kbd, kbd_h) = VirtioInput::new(VirtioInputKind::Keyboard)?;
            let (tab, tab_h) = VirtioInput::new(VirtioInputKind::Tablet)?;
            let (ms, ms_h) = VirtioInput::new(VirtioInputKind::Mouse)?;
            let mux = VirtioInputMux::new(kbd_h, tab_h, ms_h);

            let layout = MachineLayout::new(num_vcpus, mem_size as u64);
            let shm_base = layout.high_pci_mmio_start;
            let shm_gpa_tracker = Arc::new(AtomicU64::new(shm_base));
            let nr_memslots = u32::try_from(kvm.check_extension_int(Cap::NrMemslots))
                .ok()
                .filter(|&n| n > 32)
                .unwrap_or(509);
            let gpu_3d_cfg = spec.enable_3d.then(|| {
                let mgr = Arc::new(KvmSlotManager::with_max_slots(Arc::clone(&vm), nr_memslots));
                kvm_slots_mgr = Some(Arc::clone(&mgr));
                Gpu3dConfig {
                    kvm_slots: mgr,
                    shm_base_gpa: Arc::clone(&shm_gpa_tracker),
                    shm_size: GPU_SHM_BAR_SIZE,
                    allow_venus: spec.allow_venus,
                }
            });

            let (mut gpu, gpu_handle) =
                VirtioGpu::new_with_options(disp_w, disp_h, Arc::clone(&surface), None, gpu_3d_cfg);
            gpu_3d_active = gpu.has_3d();
            gpu_venus_active = gpu.has_venus();
            if let Some(sock_path) = &spec.display_socket {
                let (srv, sink) = DisplayServer::start(
                    sock_path.clone(),
                    (disp_w, disp_h),
                    mux.clone(),
                    gpu_handle,
                )?;
                gpu.set_event_sink(sink);
                display_server = Some(srv);
            }

            if gpu_3d_active {
                pci_bus.add_virtio_device_with_shm(
                    0x03,
                    0x80,
                    Box::new(gpu),
                    shm_base,
                    GPU_SHM_BAR_SIZE,
                    shm_gpa_tracker,
                );
            } else {
                pci_bus.add_virtio_device(0x03, 0x80, Box::new(gpu));
            }
            pci_bus.add_virtio_device(0x09, 0x80, Box::new(kbd));
            pci_bus.add_virtio_device(0x09, 0x80, Box::new(tab));
            pci_bus.add_virtio_device(0x09, 0x80, Box::new(ms));
            input_mux = Some(mux);
        }

        if spec.enable_audio {
            pci_bus.add_virtio_device(
                0x04,
                0x01,
                Box::new(VirtioSnd::new(spec.vm_name.as_deref())),
            );
        }
        if let Some(net_sock) = &spec.vhost_net_socket {
            let mac = derive_vm_mac(spec.vm_name.as_deref().unwrap_or("crucible"));
            pci_bus.add_vhost_device(VhostBackend::connect_user_net(net_sock, mac)?);
        }
        for fs_spec in &spec.shared_fs {
            pci_bus.add_vhost_device(VhostBackend::connect_user_fs(
                &fs_spec.socket_path,
                &fs_spec.tag,
            )?);
        }
        if let Some(cid) = spec.vsock_cid {
            pci_bus.add_vhost_device(VhostBackend::open_kern_vsock(memory.mmap_arc(), cid)?);
        }
        if spec.enable_rng {
            pci_bus.add_virtio_device(0x00, 0xff, Box::new(VirtioRng::new()?));
        }

        let tpm = match &spec.tpm_socket {
            Some(sock) => Some(TpmCrb::connect_swtpm(sock)?),
            None => None,
        };

        let cmos = CmosRtc::new(num_vcpus as u16, mem_size as u64);
        let acpi_pm = AcpiPm::new();
        let mut fw_cfg = FwCfg::new_with_options(
            num_vcpus as u16,
            mem_size as u64,
            tpm.is_some(),
            spec.enable_smm,
        );
        fw_cfg.set_bootorder(&boot_paths);

        let mut vcpus = Vec::with_capacity(num_vcpus as usize);
        for id in 0..num_vcpus {
            vcpus.push(
                vm.create_vcpu(u64::from(id))
                    .map_err(|e| map_kvm_err("KVM_CREATE_VCPU", e))?,
            );
        }

        let (pflash_code, pflash_vars) =
            setup_boot_vcpus(&kvm, &vm, &memory, &vcpus, spec, num_vcpus)?;

        let serial = build_serial(spec.serial_log.as_ref());
        let checkpoint_dir = spec.checkpoint_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "crucible-checkpoints-{}-{}",
                spec.vm_name.as_deref().unwrap_or("vm"),
                std::process::id()
            ))
        });
        let stop_evt = EventFd::new(libc::EFD_NONBLOCK)?;
        let dma_memory = memory.dma_view();
        let platform = Arc::new(SharedPlatform {
            generation,
            vm: Arc::clone(&vm),
            memory,
            dma_memory,
            irqs,
            serial: Mutex::new(serial),
            pci_bus,
            pflash: Mutex::new(pflash_vars),
            tpm: Mutex::new(tpm),
            smm: smm_ctrl,
            kvm_slots: kvm_slots_mgr,
            cmos: Mutex::new(cmos),
            acpi_pm: Mutex::new(acpi_pm),
            fw_cfg: Mutex::new(fw_cfg),
            firmware_log: Mutex::new(Vec::new()),
            surface: Arc::clone(&surface),
            disks: disk_checkpoint_handles,
            checkpoints: Mutex::new(CheckpointEngine::new(checkpoint_dir)),
            lifecycle: LifecycleCoordinator::new(),
            total_exits: AtomicU64::new(0),
            vcpu_smi_pending: (0..num_vcpus).map(|_| AtomicBool::new(false)).collect(),
            vcpu_tids: Mutex::new(Vec::with_capacity(num_vcpus as usize)),
            stop_evt,
        });

        let cua_server = if let Some(cua_path) = &spec.cua_socket {
            Some(CuaServer::start(
                cua_path.clone(),
                VmmControlHandle {
                    platform: Arc::clone(&platform),
                },
                surface,
                input_mux.clone(),
            )?)
        } else {
            None
        };

        Ok(Self {
            _kvm: kvm,
            _vm: vm,
            _pflash_code: pflash_code,
            _display_server: display_server,
            _cua_server: cua_server,
            input_mux,
            gpu_3d_active,
            gpu_venus_active,
            vcpus,
            platform,
        })
    }

    pub fn generation(&self) -> u64 {
        self.platform.generation
    }

    pub fn has_3d(&self) -> bool {
        self.gpu_3d_active
    }

    pub fn has_venus(&self) -> bool {
        self.gpu_venus_active
    }

    pub fn preserve_tpm_on_drop(&self) {
        if let Some(tpm) = self
            .platform
            .tpm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            tpm.set_shutdown_on_drop(false);
        }
    }

    pub fn control_handle(&self) -> VmmControlHandle {
        VmmControlHandle {
            platform: Arc::clone(&self.platform),
        }
    }

    pub fn input_mux(&self) -> Option<&VirtioInputMux> {
        self.input_mux.as_ref()
    }

    pub fn surface(&self) -> Arc<FrameSurface> {
        Arc::clone(&self.platform.surface)
    }

    pub fn serial_output(&self) -> String {
        self.platform
            .serial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .output_string()
    }

    pub fn firmware_log(&self) -> String {
        String::from_utf8_lossy(
            &self
                .platform
                .firmware_log
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
        .into_owned()
    }

    /// Runs all vCPU threads concurrently until halt, shutdown, reset, error, or budget exhaustion.
    pub fn run(&mut self, budget: &RunBudget) -> Result<VmRunSummary> {
        ensure_vcpu_kick_handler();

        let start = Instant::now();
        self.platform
            .lifecycle
            .stop_requested
            .store(false, Ordering::Release);
        {
            let mut st = self
                .platform
                .lifecycle
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.stop_reason = None;
            st.lifecycle = VmLifecycleState::Running;
        }
        self.platform.total_exits.store(0, Ordering::Relaxed);
        self.platform
            .vcpu_tids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let _ = self.platform.stop_evt.read();

        let budget_arc = Arc::new(budget.clone());
        let mut first_err: Option<VmmError> = None;

        thread::scope(|scope| {
            if let Some(timeout) = budget.timeout {
                let plat = Arc::clone(&self.platform);
                scope.spawn(move || run_timeout_watchdog(&plat, timeout));
            }
            if budget.stop_on_first_frame {
                let plat = Arc::clone(&self.platform);
                let frame_timeout = budget.timeout;
                scope.spawn(move || {
                    if plat
                        .surface
                        .wait_for_change_or_cancel(0, frame_timeout, &plat.lifecycle.stop_requested)
                        .is_some()
                        && !plat.lifecycle.is_stop_requested()
                    {
                        plat.request_stop(StopReason::FirstFrameRendered);
                    }
                });
            }

            let mut handles = Vec::with_capacity(self.vcpus.len());
            for (vcpu_id, vcpu) in self.vcpus.iter_mut().enumerate() {
                let plat = Arc::clone(&self.platform);
                let b = Arc::clone(&budget_arc);
                handles.push(scope.spawn(move || run_vcpu_thread(vcpu_id as u32, vcpu, &plat, &b)));
            }

            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        self.platform.request_stop(StopReason::Failed);
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    Err(_) => {
                        self.platform.request_stop(StopReason::Failed);
                        if first_err.is_none() {
                            first_err = Some(VmmError::Config("vCPU thread panicked".into()));
                        }
                    }
                }
            }

            let _ = self.platform.stop_evt.write(1);
            self.platform.surface.wake_waiters();
        });

        if let Some(err) = first_err {
            self.platform.lifecycle.set_state(VmLifecycleState::Failed);
            return Err(err);
        }

        let stop_reason = self
            .platform
            .lifecycle
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_reason
            .clone()
            .unwrap_or(StopReason::Shutdown);
        self.platform.lifecycle.set_state(VmLifecycleState::Stopped);

        Ok(VmRunSummary {
            exits: self.platform.total_exits.load(Ordering::Relaxed),
            elapsed: start.elapsed(),
            stop_reason,
            serial_output: self.serial_output(),
            firmware_log: self.firmware_log(),
            frame_generation: self.platform.surface.snapshot_meta().generation,
        })
    }
}

fn setup_boot_vcpus(
    kvm: &Kvm,
    vm: &VmFd,
    memory: &GuestMemory,
    vcpus: &[VcpuFd],
    spec: &VmSpec,
    num_vcpus: u32,
) -> Result<(Option<GuestMemory>, Option<CfiPflash01>)> {
    match &spec.boot {
        BootSource::LinuxDirect {
            kernel,
            initrd,
            cmdline,
        } => {
            let loaded = load_linux_bzimage(memory, kernel, initrd.as_deref(), cmdline)?;
            configure_vcpu_for_linux_64bit(
                kvm,
                &vcpus[0],
                0,
                num_vcpus,
                loaded.entry_rip,
                loaded.boot_params_gpa,
            )?;
            for (idx, vcpu) in vcpus.iter().enumerate().skip(1) {
                let cpuid = build_vcpu_cpuid(kvm, idx as u32, num_vcpus, spec.os_family)?;
                vcpu.set_cpuid2(&cpuid)
                    .map_err(|e| map_kvm_err("KVM_SET_CPUID2", e))?;
                vcpu.set_mp_state(kvm_mp_state {
                    mp_state: KVM_MP_STATE_UNINITIALIZED,
                })
                .map_err(|e| map_kvm_err("KVM_SET_MP_STATE", e))?;
            }
            Ok((None, None))
        }
        BootSource::RealModePayload { load_addr, code } => {
            memory.write_slice(*load_addr, code)?;
            let mut sregs = vcpus[0]
                .get_sregs()
                .map_err(|e| map_kvm_err("KVM_GET_SREGS", e))?;
            sregs.cs.base = 0;
            sregs.cs.selector = 0;
            vcpus[0]
                .set_sregs(&sregs)
                .map_err(|e| map_kvm_err("KVM_SET_SREGS", e))?;
            vcpus[0]
                .set_regs(&kvm_regs {
                    rip: *load_addr,
                    rflags: 0x2,
                    ..Default::default()
                })
                .map_err(|e| map_kvm_err("KVM_SET_REGS", e))?;
            Ok((None, None))
        }
        BootSource::UefiFirmware {
            code,
            vars,
            vars_writable,
        } => {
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

            let code_gpa = FIRMWARE_TOP_GPA - (code_bytes.len() as u64);
            let vars_gpa = code_gpa - (vars_bytes.len() as u64);
            let code_mem = GuestMemory::new(code_bytes.len())?;
            code_mem.write_slice(0, &code_bytes)?;
            register_mem_region(
                vm,
                1,
                KVM_MEM_READONLY,
                code_gpa,
                code_bytes.len() as u64,
                code_mem.host_addr(),
                spec.enable_smm,
            )?;

            let pflash = CfiPflash01::new(
                vars_gpa,
                vars_bytes,
                vars_writable.then_some(vars.as_path()),
            )?
            .with_smm_only_writes(spec.enable_smm);

            for (idx, vcpu) in vcpus.iter().enumerate() {
                let cpuid = build_vcpu_cpuid(kvm, idx as u32, num_vcpus, spec.os_family)?;
                vcpu.set_cpuid2(&cpuid)
                    .map_err(|e| map_kvm_err("KVM_SET_CPUID2", e))?;
                let mut sregs = vcpu
                    .get_sregs()
                    .map_err(|e| map_kvm_err("KVM_GET_SREGS", e))?;
                sregs.cs.selector = 0xf000;
                sregs.cs.base = 0xffff_0000;
                vcpu.set_sregs(&sregs)
                    .map_err(|e| map_kvm_err("KVM_SET_SREGS", e))?;
                vcpu.set_regs(&kvm_regs {
                    rip: 0xfff0,
                    rflags: 0x2,
                    ..Default::default()
                })
                .map_err(|e| map_kvm_err("KVM_SET_REGS", e))?;
                if idx > 0 {
                    vcpu.set_mp_state(kvm_mp_state {
                        mp_state: KVM_MP_STATE_UNINITIALIZED,
                    })
                    .map_err(|e| map_kvm_err("KVM_SET_MP_STATE", e))?;
                }
            }
            Ok((Some(code_mem), Some(pflash)))
        }
    }
}

fn build_serial(serial_log: Option<&PathBuf>) -> Serial16550 {
    let serial_stderr = std::env::var_os("CRUCIBLE_SERIAL_STDERR").is_some();
    let log_file = serial_log.and_then(|p| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
            .map(Mutex::new)
    });
    if serial_stderr || log_file.is_some() {
        Serial16550::new().with_tx_callback(move |b| {
            use std::io::Write as _;
            if serial_stderr {
                let _ = std::io::stderr().write_all(&[b]);
            }
            if let Some(f) = &log_file
                && let Ok(mut file) = f.lock()
            {
                let _ = file.write_all(&[b]);
            }
        })
    } else {
        Serial16550::new()
    }
}

fn run_timeout_watchdog(plat: &SharedPlatform, timeout: Duration) {
    use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
    let Ok(ep) = Epoll::new() else {
        return;
    };
    if ep
        .ctl(
            ControlOperation::Add,
            plat.stop_evt.as_raw_fd(),
            EpollEvent::new(EventSet::IN, 1),
        )
        .is_err()
    {
        return;
    }
    let deadline = Instant::now() + timeout;
    let mut events = [EpollEvent::default(); 1];
    loop {
        if plat.lifecycle.is_stop_requested() {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            plat.request_stop(StopReason::TimedOut);
            return;
        }
        let ms = rem.as_millis().min(i32::MAX as u128).max(1) as i32;
        match ep.wait(ms, &mut events) {
            Ok(0) => {}
            Ok(_) => return,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

struct VcpuThreadGuard<'a> {
    platform: &'a SharedPlatform,
    tid: libc::pthread_t,
    saved_sigmask: libc::sigset_t,
}

impl<'a> VcpuThreadGuard<'a> {
    fn register(platform: &'a SharedPlatform, vcpu_id: u32, vcpu: &VcpuFd) -> Self {
        // SAFETY: Block `SIGUSR1` in userspace and unblock it atomically inside `KVM_RUN`
        // via `KVM_SET_SIGNAL_MASK` so kicks never race with `KVM_RUN` entry.
        let (tid, saved_sigmask) = unsafe {
            let tid = libc::pthread_self();
            let mut kick_set: libc::sigset_t = std::mem::zeroed();
            let mut saved: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut kick_set);
            libc::sigaddset(&mut kick_set, VCPU_KICK_SIGNAL);
            libc::pthread_sigmask(libc::SIG_BLOCK, &kick_set, &mut saved);

            let mut kvm_set = saved;
            libc::sigdelset(&mut kvm_set, VCPU_KICK_SIGNAL);
            let mut mask = KvmSignalMask {
                len: 8,
                sigset: [0; 8],
            };
            std::ptr::copy_nonoverlapping(
                (&raw const kvm_set).cast::<u8>(),
                mask.sigset.as_mut_ptr(),
                8,
            );
            let _ = libc::ioctl(vcpu.as_raw_fd(), KVM_SET_SIGNAL_MASK, &mask);
            (tid, saved)
        };
        platform
            .vcpu_tids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((vcpu_id, tid));
        platform.lifecycle.register_vcpu();
        Self {
            platform,
            tid,
            saved_sigmask,
        }
    }
}

fn drain_pending_kick_signal() {
    // SAFETY: Non-blocking `sigtimedwait` with zero timeout dequeues any pending blocked `SIGUSR1`
    // so the next `KVM_RUN` does not immediately return `EINTR` again.
    unsafe {
        let mut kick_set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut kick_set);
        libc::sigaddset(&mut kick_set, VCPU_KICK_SIGNAL);
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        while libc::sigtimedwait(&kick_set, std::ptr::null_mut(), &zero) > 0 {}
    }
}

impl Drop for VcpuThreadGuard<'_> {
    fn drop(&mut self) {
        self.platform.lifecycle.unregister_vcpu();
        self.platform
            .vcpu_tids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&(_, t)| t != self.tid);
        drain_pending_kick_signal();
        // SAFETY: Restore the thread's original signal mask.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.saved_sigmask, std::ptr::null_mut());
        }
    }
}

fn run_vcpu_thread(
    vcpu_id: u32,
    vcpu: &mut VcpuFd,
    platform: &SharedPlatform,
    budget: &RunBudget,
) -> Result<()> {
    let mut local_exits = 0u64;
    let res = run_vcpu_loop(vcpu_id, vcpu, platform, budget, &mut local_exits);
    platform
        .total_exits
        .fetch_add(local_exits, Ordering::Relaxed);
    if res.is_err() {
        platform.request_stop(StopReason::Failed);
    }
    res
}

fn run_vcpu_loop(
    vcpu_id: u32,
    vcpu: &mut VcpuFd,
    platform: &SharedPlatform,
    budget: &RunBudget,
    local_exits: &mut u64,
) -> Result<()> {
    let _guard = VcpuThreadGuard::register(platform, vcpu_id, vcpu);
    let bounded_exits = budget.max_exits < u64::MAX;
    let mut pending_kvm_completion = false;

    while !platform.lifecycle.is_stop_requested() {
        if platform.lifecycle.is_pause_requested() {
            if pending_kvm_completion {
                // Linux KVM API requirement: complete any pending userspace IoIn/MmioRead
                // exit in-kernel before capturing vCPU architectural registers.
                vcpu.set_kvm_immediate_exit(1);
                let _ = vcpu.run();
                vcpu.set_kvm_immediate_exit(0);
                drain_pending_kick_signal();
                pending_kvm_completion = false;
            }
            platform.lifecycle.park_vcpu(vcpu_id, vcpu);
            continue;
        }
        if platform.smm.as_ref().is_some_and(|s| s.has_failed()) {
            return Err(VmmError::Memory(
                "VM halted: SMM TSEG memory-protection transition failed".into(),
            ));
        }
        if platform.kvm_slots.as_ref().is_some_and(|s| s.has_failed()) {
            return Err(VmmError::Memory(
                "VM halted: dynamic KVM memory slot unmap failed".into(),
            ));
        }
        if platform
            .vcpu_smi_pending
            .get(vcpu_id as usize)
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel))
        {
            let _ = vcpu.smi();
        }

        *local_exits += 1;
        if bounded_exits && (*local_exits & 0x3ff) == 0 {
            let total = platform
                .total_exits
                .fetch_add(*local_exits, Ordering::Relaxed)
                + *local_exits;
            *local_exits = 0;
            if total >= budget.max_exits {
                platform.request_stop(StopReason::MaxExitsReached);
                break;
            }
        } else if bounded_exits && *local_exits > budget.max_exits {
            platform.request_stop(StopReason::MaxExitsReached);
            break;
        }

        let exit = match vcpu.run() {
            Ok(exit) => exit,
            Err(err) if err.errno() == libc::EINTR => {
                drain_pending_kick_signal();
                continue;
            }
            Err(err) if err.errno() == libc::EAGAIN => continue,
            Err(err) => return Err(map_kvm_err("KVM_RUN", err)),
        };

        let mut inject_self_smi = false;
        pending_kvm_completion = false;
        match exit {
            VcpuExit::IoOut(port, data) => {
                if handle_io_out(vcpu_id, port, data, platform, budget, &mut inject_self_smi)? {
                    break;
                }
            }
            VcpuExit::IoIn(port, data) => {
                handle_io_in(port, data, platform);
                pending_kvm_completion = true;
            }
            VcpuExit::MmioRead(addr, data) => {
                handle_mmio_read(addr, data, platform);
                pending_kvm_completion = true;
            }
            VcpuExit::MmioWrite(addr, data) => {
                let mut buf = [0u8; 8];
                let len = data.len().min(buf.len());
                buf[..len].copy_from_slice(&data[..len]);
                handle_mmio_write(addr, &buf[..len], vcpu, platform)?;
            }
            VcpuExit::Hlt => {
                if vcpu_id == 0 {
                    platform.request_stop(StopReason::Halted);
                }
                break;
            }
            VcpuExit::Shutdown | VcpuExit::SystemEvent(_, _) => {
                platform.request_stop(StopReason::Shutdown);
                break;
            }
            VcpuExit::FailEntry(reason, cpu) => {
                return Err(VmmError::VcpuFailEntry { reason, cpu });
            }
            VcpuExit::InternalError => return Err(VmmError::VcpuInternalError { suberror: 0 }),
            _ => continue,
        }
        if inject_self_smi {
            let _ = vcpu.smi();
        }
    }
    Ok(())
}

fn handle_io_out(
    vcpu_id: u32,
    port: u16,
    data: &[u8],
    platform: &SharedPlatform,
    budget: &RunBudget,
    inject_self_smi: &mut bool,
) -> Result<bool> {
    if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
        let mut raise_irq = false;
        let matched = {
            let mut serial = platform.serial.lock().unwrap_or_else(|e| e.into_inner());
            for &byte in data {
                if serial.write(port - COM1_PORT_BASE, byte) {
                    raise_irq = true;
                }
            }
            budget
                .stop_on_serial_contains
                .as_ref()
                .is_some_and(|n| serial.output_string().contains(n))
        };
        if raise_irq {
            let _ = platform.irqs.pulse_irq(COM1_IRQ);
        }
        if matched {
            platform.request_stop(StopReason::SerialMatched);
            return Ok(true);
        }
    } else if port == OVMF_DEBUG_PORT {
        if budget.trace_firmware_log {
            eprint!("{}", String::from_utf8_lossy(data));
        }
        let matched = {
            let mut log = platform
                .firmware_log
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if log.len().saturating_add(data.len()) > MAX_FIRMWARE_LOG_BYTES {
                let drop_n = (log.len() / 4).max(data.len()).min(log.len());
                log.drain(..drop_n);
            }
            log.extend_from_slice(data);
            budget
                .stop_on_firmware_log_contains
                .as_ref()
                .is_some_and(|n| String::from_utf8_lossy(&log).contains(n.as_str()))
        };
        if matched {
            platform.request_stop(StopReason::FirmwareLogMatched);
            return Ok(true);
        }
    } else if port == CMOS_INDEX_PORT || port == CMOS_DATA_PORT {
        let mut cmos = platform.cmos.lock().unwrap_or_else(|e| e.into_inner());
        for &byte in data {
            cmos.write(port, byte);
        }
    } else if port == PCI_RESET_PORT && (data.first().copied().unwrap_or(0) & 0x06) != 0 {
        platform.request_stop(StopReason::Reset);
        return Ok(true);
    } else if !platform.pci_bus.io_write(port, data)
        && !platform
            .fw_cfg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .io_write(port, data, &platform.dma_memory)?
    {
        let smi_locked = platform.smm.as_ref().is_some_and(|s| s.is_smi_locked());
        let outcome = platform
            .acpi_pm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write(port, data, smi_locked);
        if outcome.trigger_smi && platform.smm.is_some() {
            if platform
                .fw_cfg
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .broadcast_smi_enabled()
            {
                platform.broadcast_smi_to_others(vcpu_id);
            }
            *inject_self_smi = true;
        }
        if (outcome.handled && outcome.shutdown) || (port == 0x64 && data.first() == Some(&0xfe)) {
            platform.request_stop(StopReason::Shutdown);
            return Ok(true);
        }
    }
    Ok(false)
}

fn handle_io_in(port: u16, data: &mut [u8], platform: &SharedPlatform) {
    if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
        let mut serial = platform.serial.lock().unwrap_or_else(|e| e.into_inner());
        for b in data.iter_mut() {
            *b = serial.read(port - COM1_PORT_BASE);
        }
    } else if port == OVMF_DEBUG_PORT {
        data.fill(0xe9);
    } else if port == CMOS_INDEX_PORT || port == CMOS_DATA_PORT {
        let cmos = platform.cmos.lock().unwrap_or_else(|e| e.into_inner());
        for b in data.iter_mut() {
            *b = cmos.read(port);
        }
    } else if !platform.pci_bus.io_read(port, data)
        && !platform
            .acpi_pm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read(port, data)
        && !platform
            .fw_cfg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .io_read(port, data)
    {
        data.fill(0xff);
    }
}

fn handle_mmio_read(addr: u64, data: &mut [u8], platform: &SharedPlatform) {
    if platform
        .tpm
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|t| t.mmio_read(addr, data))
        || platform
            .pflash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|pf| pf.mmio_read(addr, data))
        || platform.pci_bus.ecam_read(addr, data)
        || platform.pci_bus.mmio_read(addr, data)
    {
        return;
    }
    data.fill(0xff);
}

fn handle_mmio_write(
    addr: u64,
    data: &[u8],
    vcpu: &VcpuFd,
    platform: &SharedPlatform,
) -> Result<()> {
    let mut buf = [0u8; 8];
    let len = data.len().min(buf.len());
    buf[..len].copy_from_slice(&data[..len]);
    let mmio_data = &buf[..len];

    if platform
        .tpm
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .is_some_and(|t| t.mmio_write(addr, mmio_data))
    {
        return Ok(());
    }
    {
        let mut pf_guard = platform.pflash.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pf) = pf_guard.as_mut()
            && pf.contains(addr)
        {
            let in_smm =
                !pf.smm_only_writes() || vcpu.get_vcpu_events().is_ok_and(|ev| ev.smi.smm != 0);
            pf.mmio_write_with_smm(addr, mmio_data, in_smm);
            return Ok(());
        }
    }
    if !platform.pci_bus.ecam_write(addr, mmio_data) {
        platform
            .pci_bus
            .mmio_write(addr, mmio_data, &platform.memory, Some(&platform.irqs))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn require_kvm(test_name: &str) -> bool {
        if Path::new("/dev/kvm").exists() {
            true
        } else {
            eprintln!("SKIPPED {test_name}: /dev/kvm unavailable");
            false
        }
    }

    #[test]
    fn kvm_runs_real_x86_payload_and_streams_serial() {
        if !require_kvm("kvm_runs_real_x86_payload_and_streams_serial") {
            return;
        }
        let code: Vec<u8> = vec![
            0xba, 0xf8, 0x03, 0xb0, b'O', 0xee, 0xb0, b'K', 0xee, 0xb0, b'\n', 0xee, 0xb0, 0xfe,
            0xe6, 0x64,
        ];
        let mut vm = VmmMachine::create(&VmSpec::minimal(BootSource::RealModePayload {
            load_addr: 0x1000,
            code,
        }))
        .expect("create KVM VM");

        let summary = vm.run(&RunBudget::default()).expect("run VM");
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
        assert_eq!(summary.serial_output, "OK\n");
    }

    #[test]
    fn kvm_runtime_handles_guest_reset_and_increments_generation() {
        if !require_kvm("kvm_runtime_handles_guest_reset_and_increments_generation") {
            return;
        }
        // Real-mode payload that writes 0x06 to PCI_RESET_PORT (0x0CF9).
        let code: Vec<u8> = vec![
            0xba, 0xf9, 0x0c, // mov dx, 0x0cf9
            0xb0, 0x06, // mov al, 0x06
            0xee, // out dx, al
        ];
        let spec = VmSpec::minimal(BootSource::RealModePayload {
            load_addr: 0x1000,
            code,
        });
        let handle = VmmRuntimeHandle::new();
        let mut seen_gens = Vec::new();
        let summary = VmmRuntime::run(&spec, &RunBudget::default(), &handle, |_m, gen_id| {
            seen_gens.push(gen_id);
            if gen_id == 2 {
                handle.request_shutdown();
            }
        })
        .expect("run VmmRuntime");
        assert_eq!(seen_gens, vec![1, 2]);
        assert_eq!(handle.generation(), 2);
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
    }

    #[test]
    fn kvm_cow_checkpoint_and_rewind_over_cua_sock_is_sub_50ms() {
        if !require_kvm("kvm_cow_checkpoint_and_rewind_over_cua_sock_is_sub_50ms") {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let cua_sock = dir.path().join("cua.sock");
        let code: Vec<u8> = vec![
            0xba, 0xf8, 0x03, 0xb0, b'R', 0xee, 0x66, 0xff, 0x06, 0x00, 0x20, 0xeb, 0xf9,
        ];
        let mut spec = VmSpec::minimal(BootSource::RealModePayload {
            load_addr: 0x1000,
            code,
        });
        spec.display_size = (640, 480);
        spec.cua_socket = Some(cua_sock.clone());
        spec.checkpoint_dir = Some(dir.path().join("checkpoints"));
        spec.vm_name = Some("cp-test".into());

        let mut vm = VmmMachine::create(&spec).expect("create KVM VM");
        let ctl = vm.control_handle();
        let mem = Arc::clone(&vm.platform.memory);
        let cua_sock_bg = cua_sock.clone();

        let client = thread::spawn(move || {
            use crate::cua_server::{CuaRequest, send_cua_request};

            let resp = send_cua_request(&cua_sock_bg, &CuaRequest::Pause).expect("pause");
            assert!(resp.ok, "pause error: {:?}", resp.error);
            assert_eq!(resp.paused, Some(true));
            assert_eq!(ctl.state(), VmLifecycleState::Paused);

            mem.write_u32(0x3000, 0x1122_3344).expect("write sentinel");
            let cp = send_cua_request(&cua_sock_bg, &CuaRequest::Checkpoint { name: "cp1".into() })
                .expect("checkpoint cp1");
            assert!(cp.ok, "cp1 error: {:?}", cp.error);
            let cp_info = cp.checkpoint.expect("checkpoint info");
            assert!(cp_info.dirty_tracked && cp_info.saved_pages >= 1);

            let res = send_cua_request(&cua_sock_bg, &CuaRequest::Resume).expect("resume");
            assert!(res.ok && res.paused == Some(false));

            let cp2 =
                send_cua_request(&cua_sock_bg, &CuaRequest::Checkpoint { name: "cp2".into() })
                    .expect("checkpoint cp2");
            assert!(cp2.ok, "cp2 error: {:?}", cp2.error);

            let _ = send_cua_request(&cua_sock_bg, &CuaRequest::Pause).expect("pause2");
            mem.write_u32(0x3000, 0xdead_beef).expect("mutate sentinel");
            let rewind_start = Instant::now();
            let rw = send_cua_request(&cua_sock_bg, &CuaRequest::Rewind { name: "cp1".into() })
                .expect("rewind cp1");
            let wall_ms = rewind_start.elapsed().as_millis();
            assert!(rw.ok, "rewind error: {:?}", rw.error);
            let report = rw.rewind.expect("rewind report");
            assert!(
                report.elapsed_us < 50_000 && wall_ms < 50,
                "expected sub-50ms rewind, engine={} us, wall={} ms",
                report.elapsed_us,
                wall_ms
            );
            assert_eq!(mem.read_u32(0x3000).unwrap(), 0x1122_3344);
            let _ = send_cua_request(&cua_sock_bg, &CuaRequest::Resume).expect("resume2");

            let list = send_cua_request(&cua_sock_bg, &CuaRequest::ListCheckpoints).expect("list");
            assert_eq!(list.checkpoints.as_ref().map(Vec::len), Some(2));
            let del = send_cua_request(
                &cua_sock_bg,
                &CuaRequest::DeleteCheckpoint { name: "cp2".into() },
            )
            .expect("delete");
            assert!(del.ok && del.checkpoints.as_ref().map(Vec::len) == Some(1));
            ctl.request_shutdown();
        });

        let summary = vm
            .run(&RunBudget {
                max_exits: 5_000_000,
                ..RunBudget::default()
            })
            .expect("run VM");
        client.join().expect("client thread joins");
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
    }

    #[test]
    fn kvm_checkpoint_rejects_unsupported_profile_and_restores_platform_state() {
        if !require_kvm("kvm_checkpoint_rejects_unsupported_profile_and_restores_platform_state") {
            return;
        }
        assert!(SnapshotSupport::Full.is_rewindable());
        assert!(SnapshotSupport::Reconstructible.is_rewindable());
        assert!(!SnapshotSupport::ExternalState.is_rewindable());
        assert!(!SnapshotSupport::Unsupported.is_rewindable());

        let dir = tempfile::tempdir().expect("tempdir");
        // 1. A VM with SMM enabled must be rejected before pausing/mutating.
        let mut smm_spec = VmSpec::minimal(BootSource::RealModePayload {
            load_addr: 0x1000,
            code: vec![0xf4],
        });
        smm_spec.enable_smm = true;
        smm_spec.checkpoint_dir = Some(dir.path().join("cp-smm"));
        let smm_vm = VmmMachine::create(&smm_spec).expect("create SMM VM");
        let err = smm_vm
            .control_handle()
            .checkpoint("blocked")
            .expect_err("SMM profile must reject live checkpoint");
        assert!(
            err.to_string().contains("smm-tseg"),
            "unexpected error: {err}"
        );

        // 2. An OS-dev profile with VirtIO RNG + Serial + CMOS restores PCI/VirtIO/platform state.
        let code: Vec<u8> = vec![0xeb, 0xfe]; // jmp $ (tight loop while paused/rewound)
        let mut spec = VmSpec::minimal(BootSource::RealModePayload {
            load_addr: 0x1000,
            code,
        });
        spec.enable_rng = true;
        spec.checkpoint_dir = Some(dir.path().join("cp-osdev"));
        let mut vm = VmmMachine::create(&spec).expect("create OS-dev VM");
        let ctl = vm.control_handle();
        let plat = Arc::clone(&vm.platform);

        let worker = thread::spawn(move || {
            ctl.pause().expect("pause");
            // Mutate Serial scratch register & PCI config address before checkpoint.
            plat.serial.lock().unwrap().write(7, 0x42);
            plat.pci_bus.io_write(0xcf8, &0x8000_0800u32.to_le_bytes());

            ctl.checkpoint("baseline").expect("checkpoint baseline");

            // Mutate both after checkpoint, then rewind and verify exact restoration.
            plat.serial.lock().unwrap().write(7, 0x99);
            plat.pci_bus.io_write(0xcf8, &0x8000_1000u32.to_le_bytes());
            assert_eq!(plat.serial.lock().unwrap().read(7), 0x99);

            ctl.rewind("baseline").expect("rewind baseline");
            assert_eq!(plat.serial.lock().unwrap().read(7), 0x42);
            let mut cfg = [0u8; 4];
            plat.pci_bus.io_read(0xcf8, &mut cfg);
            assert_eq!(u32::from_le_bytes(cfg), 0x8000_0800);

            ctl.request_shutdown();
        });

        let summary = vm
            .run(&RunBudget {
                max_exits: 1_000_000,
                timeout: Some(Duration::from_secs(5)),
                ..RunBudget::default()
            })
            .expect("run OS-dev VM");
        worker.join().expect("worker joins");
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
    }

    #[test]
    fn kvm_boots_real_host_linux_kernel_to_serial_console() {
        if !require_kvm("kvm_boots_real_host_linux_kernel_to_serial_console") {
            return;
        }
        let Some(kernel) = find_host_vmlinuz() else {
            eprintln!(
                "SKIPPED kvm_boots_real_host_linux_kernel_to_serial_console: no host vmlinuz"
            );
            return;
        };
        let mut spec = VmSpec::minimal(BootSource::LinuxDirect {
            kernel,
            initrd: None,
            cmdline: "console=ttyS0 earlyprintk=ttyS0,keep nokaslr noapic reboot=k panic=1".into(),
        });
        spec.vcpus = 2;
        spec.memory_mib = 512;
        spec.enable_rng = true;

        let mut vm = VmmMachine::create(&spec).expect("create Linux KVM VM");
        let summary = vm
            .run(&RunBudget {
                max_exits: 500_000,
                timeout: Some(Duration::from_secs(5)),
                stop_on_serial_contains: Some("Linux version".into()),
                ..RunBudget::default()
            })
            .expect("boot Linux kernel");
        assert_eq!(summary.stop_reason, StopReason::SerialMatched);
        assert!(summary.serial_output.contains("Linux version"));
    }

    #[test]
    fn kvm_boots_real_ovmf_uefi_smp_with_pflash_virtio_scsi_cdrom_and_gpu() {
        if !require_kvm("kvm_boots_real_ovmf_uefi_smp_with_pflash_virtio_scsi_cdrom_and_gpu") {
            return;
        }
        let Some((code, vars_tpl)) = find_host_ovmf(false) else {
            eprintln!("SKIPPED kvm_boots_real_ovmf_uefi: OVMF firmware not found");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let vars = copy_writable_vars(&vars_tpl, dir.path(), "OVMF_VARS.fd");

        let mut spec = VmSpec::minimal(BootSource::UefiFirmware {
            code,
            vars,
            vars_writable: true,
        });
        spec.vcpus = 4;
        spec.memory_mib = 1024;
        spec.enable_rng = true;
        spec.enable_gpu = true;
        spec.enable_3d = true;
        spec.allow_venus = true;
        spec.enable_audio = true;
        spec.cdrom_iso = find_host_iso();
        spec.display_socket = Some(dir.path().join("display.sock"));
        spec.cua_socket = Some(dir.path().join("cua.sock"));
        spec.checkpoint_dir = Some(dir.path().join("checkpoints"));
        spec.vm_name = Some("ovmf-test".into());

        let mut vm = VmmMachine::create(&spec).expect("create UEFI KVM VM");
        let summary = vm
            .run(&RunBudget {
                max_exits: 5_000_000,
                timeout: Some(Duration::from_secs(15)),
                stop_on_first_frame: true,
                ..RunBudget::default()
            })
            .expect("boot OVMF UEFI");

        assert_eq!(summary.stop_reason, StopReason::FirstFrameRendered);
        assert!(summary.frame_generation >= 1);
        assert!(
            summary
                .firmware_log
                .contains("QemuFlashDetected => FD behaves as FLASH, writable")
        );
        assert!(
            summary
                .firmware_log
                .contains("DetectSmbiosVersion: SMBIOS version from QEMU: 0x0300")
        );
        assert!(
            summary
                .firmware_log
                .contains("InstallQemuFwCfgTables: installed 5 tables")
        );
        assert!(
            summary
                .firmware_log
                .contains("VirtioGpuDriverBindingStart: produced GOP")
        );
    }

    #[test]
    fn kvm_boots_ovmf_secure_boot_with_smm_and_tseg() {
        if !require_kvm("kvm_boots_ovmf_secure_boot_with_smm_and_tseg") {
            return;
        }
        let Some((code, vars_tpl)) = find_host_ovmf(true) else {
            eprintln!("SKIPPED kvm_boots_ovmf_secure_boot: OVMF secboot firmware not found");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let vars = copy_writable_vars(&vars_tpl, dir.path(), "OVMF_VARS.secboot.fd");

        let mut spec = VmSpec::minimal(BootSource::UefiFirmware {
            code,
            vars,
            vars_writable: true,
        });
        spec.vcpus = 4;
        spec.memory_mib = 1024;
        spec.enable_rng = true;
        spec.enable_gpu = true;
        spec.enable_smm = true;
        spec.vm_name = Some("ovmf-secboot-test".into());

        let mut vm = VmmMachine::create(&spec).expect("create Secure Boot UEFI VM");
        let summary = vm
            .run(&RunBudget {
                max_exits: 8_000_000,
                timeout: Some(Duration::from_secs(20)),
                stop_on_firmware_log_contains: Some("ASSERT".into()),
                stop_on_first_frame: true,
                ..RunBudget::default()
            })
            .expect("boot OVMF Secure Boot");

        assert_eq!(summary.stop_reason, StopReason::FirstFrameRendered);
        assert!(
            summary
                .firmware_log
                .contains("QemuFlashDetected => FD behaves as FLASH, writable")
        );
        assert!(
            summary.firmware_log.contains("SmmControl2Dxe")
                || summary.firmware_log.contains("SmmAccess")
                || summary.firmware_log.contains("SMM")
        );
    }

    fn copy_writable_vars(src: &Path, dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dst = dir.join(name);
        fs::copy(src, &dst).expect("copy OVMF_VARS");
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o644)).expect("chmod OVMF_VARS");
        dst
    }

    fn find_host_ovmf(secboot: bool) -> Option<(PathBuf, PathBuf)> {
        let mut candidates = if secboot {
            vec![
                (
                    PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd"),
                    PathBuf::from("/usr/share/edk2/ovmf/OVMF_VARS.secboot.fd"),
                ),
                (
                    PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.secboot.fd"),
                    PathBuf::from("/usr/share/OVMF/OVMF_VARS_4M.ms.fd"),
                ),
                (
                    PathBuf::from("/app/share/qemu/edk2-x86_64-secure-code.fd"),
                    PathBuf::from("/app/share/qemu/edk2-i386-vars.fd"),
                ),
            ]
        } else {
            vec![
                (
                    PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.fd"),
                    PathBuf::from("/usr/share/edk2/ovmf/OVMF_VARS.fd"),
                ),
                (
                    PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"),
                    PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd"),
                ),
            ]
        };
        if let Ok(h) = std::env::var("HOME") {
            let nix = PathBuf::from(h).join(".nix-profile/share/qemu");
            let code = if secboot {
                "edk2-x86_64-secure-code.fd"
            } else {
                "edk2-x86_64-code.fd"
            };
            candidates.insert(0, (nix.join(code), nix.join("edk2-i386-vars.fd")));
        }
        candidates
            .into_iter()
            .find(|(code, vars)| code.is_file() && vars.is_file())
    }

    fn find_host_vmlinuz() -> Option<PathBuf> {
        for entry in fs::read_dir("/usr/lib/modules").ok()?.flatten() {
            let p = entry.path().join("vmlinuz");
            if p.is_file() && fs::File::open(&p).is_ok() {
                return Some(p);
            }
        }
        None
    }

    fn find_host_iso() -> Option<PathBuf> {
        let p =
            PathBuf::from(std::env::var("HOME").ok()?).join("Downloads/mercury-live-x86_64.iso");
        p.is_file().then_some(p)
    }
}
