#![allow(
    unsafe_code,
    reason = "Audited KVM memory region registration and SIGUSR1 vCPU kick for clean shutdown"
)]

use std::cell::Cell;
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

use crate::acpi::{PCI_RESET_PORT, high_pci_mmio_base};
use crate::boot::{
    KVM_IDENTITY_MAP_ADDR, KVM_TSS_ADDR, configure_vcpu_for_linux_64bit, load_linux_bzimage,
};
use crate::checkpoint::{CheckpointEngine, CheckpointInfo, QuiescedVm, RewindReport, VcpuSnapshot};
use crate::cua::FrameSurface;
use crate::cua_server::CuaServer;
use crate::display_proto::DisplayServer;
use crate::error::{Result, VmmError};
use crate::firmware::{AcpiPm, CMOS_DATA_PORT, CMOS_INDEX_PORT, CmosRtc, FwCfg, OVMF_DEBUG_PORT};
use crate::kvm::{
    GuestOsFamily, IrqRouter, KVM_SMM_ADDRESS_SPACE, KvmSlotManager, SmmController,
    build_vcpu_cpuid, kvm_slot_with_as, map_kvm_err,
};
use crate::memory::{DmaMemory, GuestMemory};
use crate::pci::PciBus;
use crate::pflash::CfiPflash01;
use crate::serial::{COM1_IRQ, COM1_PORT_BASE, COM1_PORT_END, Serial16550};
use crate::tpm::TpmCrb;
use crate::virtio::blk::{DiskCheckpointHandle, VirtioBlk};
use crate::virtio::gpu::{GPU_SHM_BAR_SIZE, Gpu3dConfig, VirtioGpu};
use crate::virtio::input::{VirtioInput, VirtioInputKind, VirtioInputMux};
use crate::virtio::scsi::VirtioScsiCdrom;
use crate::virtio::snd::VirtioSnd;
use crate::virtio::vhost_pci::{VhostPciDevice, derive_vm_mac};
use crate::virtio::{VirtioMmioBus, VirtioRng};

const FOUR_GIB: u64 = 0x1_0000_0000;
const VCPU_KICK_SIGNAL: libc::c_int = libc::SIGUSR1;
const MAX_FIRMWARE_LOG_BYTES: usize = 256 * 1024;

static INSTALL_KICK_HANDLER: Once = Once::new();

thread_local! {
    static ACTIVE_VCPU_PTR: Cell<*mut VcpuFd> = const { Cell::new(std::ptr::null_mut()) };
}

extern "C" fn vcpu_kick_signal_handler(_sig: libc::c_int) {
    // Setting `kvm_run->immediate_exit = 1` guarantees that even if this signal lands
    // between `stop_requested.load()` and `ioctl(KVM_RUN)`, KVM returns immediately
    // with `EINTR` instead of blocking indefinitely in `HLT`.
    ACTIVE_VCPU_PTR.with(|cell| {
        let ptr = cell.get();
        if !ptr.is_null() {
            // SAFETY: `ptr` points to the live `VcpuFd` on this thread's stack for the
            // lifetime of `VcpuThreadGuard`; `set_kvm_immediate_exit` writes a single byte.
            unsafe {
                (*ptr).set_kvm_immediate_exit(1);
            }
        }
    });
}

fn ensure_vcpu_kick_handler() {
    INSTALL_KICK_HANDLER.call_once(|| {
        // SAFETY: Installing a no-op signal handler without `SA_RESTART` ensures
        // `pthread_kill(tid, SIGUSR1)` interrupts `ioctl(KVM_RUN)` with `EINTR`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = vcpu_kick_signal_handler as *const () as libc::sighandler_t;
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
    /// Direct 64-bit Linux `bzImage` boot (instant startup for agent sandboxes & tests).
    LinuxDirect {
        kernel: PathBuf,
        initrd: Option<PathBuf>,
        cmdline: String,
    },
    /// Raw 16-bit real-mode code loaded at `load_addr` (for unit/self-tests).
    RealModePayload { load_addr: u64, code: Vec<u8> },
    /// UEFI firmware (`OVMF_CODE.fd` + `OVMF_VARS.fd`) mapped right below 4 GiB.
    /// When `vars_writable` is true, CFI `pflash01` writes persist directly to `vars`.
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
    /// Enable 3D acceleration (Virgl2 OpenGL + Vulkan Venus + DMA-BUF) when `enable_gpu` is true.
    pub enable_3d: bool,
    /// Allow Vulkan Venus tiers when `enable_3d` is true (`false` forces Virgl2/OpenGL-only).
    pub allow_venus: bool,
    /// Enable `virtio-snd` audio output wired to host PipeWire.
    pub enable_audio: bool,
    pub display_size: (u32, u32),
    pub disks: Vec<DiskSpec>,
    pub cdrom_iso: Option<PathBuf>,
    /// Optional `display.sock` path (`AF_UNIX` `SOCK_SEQPACKET`) for Triton GUI.
    pub display_socket: Option<PathBuf>,
    /// Optional `cua.sock` path (`AF_UNIX` `SOCK_STREAM` JSON-lines) for Skydive CUA & checkpoints.
    pub cua_socket: Option<PathBuf>,
    /// Optional directory for CoW disk checkpoint snapshots (defaults to a temp dir).
    pub checkpoint_dir: Option<PathBuf>,
    /// Optional `serial.log` path to tee COM1 guest console output to disk.
    pub serial_log: Option<PathBuf>,
    /// Optional `passt --vhost-user` socket path (`virtio-net`).
    pub vhost_net_socket: Option<PathBuf>,
    /// Optional VM name used to derive a stable guest MAC address.
    pub vm_name: Option<String>,
    /// Optional `virtiofsd` vhost-user shared folders (`virtio-fs`).
    pub shared_fs: Vec<SharedFsSpec>,
    /// Optional guest CID (>= 3) for kernel `/dev/vhost-vsock`.
    pub vsock_cid: Option<u64>,
    /// Enable x86 SMM + Q35 TSEG + SMM-gated `pflash01` for UEFI Secure Boot (`OVMF_CODE.secboot.fd`).
    pub enable_smm: bool,
    /// Optional `swtpm` Unix control socket path for TPM 2.0 CRB (`0xFED4_0000`) + ACPI `TPM2`.
    pub tpm_socket: Option<PathBuf>,
}

/// Stop condition for deterministic runs and automated tests.
#[derive(Debug, Clone)]
pub struct RunBudget {
    pub max_exits: u64,
    /// Optional wall-clock timeout (`None` = run indefinitely until guest shutdown/signal).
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

#[derive(Default)]
struct PauseState {
    active_vcpus: u32,
    paused_vcpus: u32,
    next_op_gen: u64,
    command: PauseCommand,
    acked_count: u32,
    captured: Vec<VcpuSnapshot>,
    op_error: Option<String>,
}

/// Microsecond generation-acked vCPU pause/quiesce barrier for CoW checkpoints,
/// rewinds, and GUI pause/resume.
struct PauseBarrier {
    pause_requested: AtomicBool,
    user_paused: AtomicBool,
    op_lock: Mutex<()>,
    state: Mutex<PauseState>,
    all_paused_cv: Condvar,
    resume_cv: Condvar,
}

impl PauseBarrier {
    fn new() -> Self {
        Self {
            pause_requested: AtomicBool::new(false),
            user_paused: AtomicBool::new(false),
            op_lock: Mutex::new(()),
            state: Mutex::new(PauseState::default()),
            all_paused_cv: Condvar::new(),
            resume_cv: Condvar::new(),
        }
    }

    fn is_paused(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }

    fn is_user_paused(&self) -> bool {
        self.user_paused.load(Ordering::Acquire)
    }

    fn register_vcpu(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_vcpus = st.active_vcpus.saturating_add(1);
    }

    fn unregister_vcpu(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_vcpus = st.active_vcpus.saturating_sub(1);
        self.all_paused_cv.notify_all();
    }

    fn wake_on_stop(&self) {
        let _st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cv.notify_all();
        self.all_paused_cv.notify_all();
    }

    fn park_vcpu(&self, vcpu_id: u32, vcpu: &VcpuFd, stop_requested: &AtomicBool) {
        let mut handled_gen = 0u64;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.paused_vcpus = st.paused_vcpus.saturating_add(1);
        if st.paused_vcpus >= st.active_vcpus {
            self.all_paused_cv.notify_all();
        }

        while self.pause_requested.load(Ordering::Acquire)
            && !stop_requested.load(Ordering::Acquire)
        {
            match &st.command {
                PauseCommand::Capture { op_gen } if *op_gen != handled_gen => {
                    let g = *op_gen;
                    drop(st);
                    let cap_res = VcpuSnapshot::capture(vcpu, vcpu_id);
                    st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    match cap_res {
                        Ok(snap) => st.captured.push(snap),
                        Err(err) => {
                            if st.op_error.is_none() {
                                st.op_error = Some(err.to_string());
                            }
                        }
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
                    st = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
/// (zero global BQL; hot VirtIO data path bypasses vCPU exits via `ioeventfd`/`irqfd`).
struct SharedPlatform {
    vm: Arc<VmFd>,
    memory: Arc<GuestMemory>,
    dma_memory: DmaMemory,
    irqs: Arc<IrqRouter>,
    serial: Mutex<Serial16550>,
    pci_bus: Mutex<PciBus>,
    pflash: Mutex<Option<CfiPflash01>>,
    tpm: Mutex<Option<TpmCrb>>,
    smm: Option<Arc<SmmController>>,
    kvm_slots: Option<Arc<KvmSlotManager>>,
    cmos: Mutex<CmosRtc>,
    acpi_pm: Mutex<AcpiPm>,
    fw_cfg: Mutex<FwCfg>,
    virtio_bus: Mutex<VirtioMmioBus>,
    firmware_log: Mutex<Vec<u8>>,
    surface: Arc<FrameSurface>,
    disks: Vec<DiskCheckpointHandle>,
    checkpoints: Mutex<CheckpointEngine>,
    pause: PauseBarrier,
    stop_requested: AtomicBool,
    stop_reason: Mutex<Option<StopReason>>,
    total_exits: AtomicU64,
    vcpu_smi_pending: Vec<AtomicBool>,
    vcpu_tids: Mutex<Vec<(u32, libc::pthread_t)>>,
    stop_evt: EventFd,
}

impl SharedPlatform {
    fn kick_all_vcpus(&self) {
        let tids = self.vcpu_tids.lock().unwrap_or_else(|e| e.into_inner());
        for &(_, tid) in tids.iter() {
            // SAFETY: `tid` is an active vCPU thread registered by `VcpuThreadGuard`
            // under `vcpu_tids`; `VCPU_KICK_SIGNAL` sets `immediate_exit = 1` without `SA_RESTART`.
            unsafe {
                let _ = libc::pthread_kill(tid, VCPU_KICK_SIGNAL);
            }
        }
    }

    fn request_stop(&self, reason: StopReason) {
        {
            let mut slot = self.stop_reason.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        self.stop_requested.store(true, Ordering::Release);
        self.pause.wake_on_stop();
        let _ = self.stop_evt.write(1);
        self.surface.wake_waiters();
        self.kick_all_vcpus();
    }

    /// Quiesces all active vCPU threads, runs `f` with captured vCPU states (if requested),
    /// waits for synchronous vCPU acknowledgment of any restored state, and resumes execution.
    fn with_vcpus_paused<R>(
        &self,
        capture_vcpus: bool,
        f: impl FnOnce(Vec<VcpuSnapshot>) -> Result<(R, Option<Vec<VcpuSnapshot>>)>,
    ) -> Result<R> {
        let _op_guard = self.pause.op_lock.lock().unwrap_or_else(|e| e.into_inner());

        if self.stop_requested.load(Ordering::Acquire) {
            return Err(VmmError::Config("VM is stopping".into()));
        }

        let was_user_paused = self.pause.is_user_paused();
        {
            let mut st = self.pause.state.lock().unwrap_or_else(|e| e.into_inner());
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
            self.pause.pause_requested.store(true, Ordering::Release);
            self.pause.resume_cv.notify_all();
        }
        self.kick_all_vcpus();

        let captured = {
            let mut st = self.pause.state.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while (st.paused_vcpus < st.active_vcpus
                || (capture_vcpus && st.acked_count < st.active_vcpus))
                && !self.stop_requested.load(Ordering::Acquire)
            {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next, _) = self
                    .pause
                    .all_paused_cv
                    .wait_timeout(st, rem)
                    .unwrap_or_else(|e| e.into_inner());
                st = next;
            }
            let quiesced = st.paused_vcpus >= st.active_vcpus
                && (!capture_vcpus || st.acked_count >= st.active_vcpus)
                && !self.stop_requested.load(Ordering::Acquire);
            let cap_err = st.op_error.take();
            let snaps = std::mem::take(&mut st.captured);
            st.command = PauseCommand::None;
            if !quiesced || cap_err.is_some() {
                if !was_user_paused {
                    self.pause.pause_requested.store(false, Ordering::Release);
                    self.pause.resume_cv.notify_all();
                }
                return Err(VmmError::Config(cap_err.unwrap_or_else(|| {
                    "timed out waiting for all vCPUs to quiesce".into()
                })));
            }
            snaps
        };

        let result = f(captured);

        let (ret, restore_vcpus) = match result {
            Ok((r, restore)) => (Ok(r), restore),
            Err(e) => (Err(e), None),
        };

        if let Some(snaps) = restore_vcpus {
            let mut st = self.pause.state.lock().unwrap_or_else(|e| e.into_inner());
            st.acked_count = 0;
            st.op_error = None;
            st.next_op_gen = st.next_op_gen.wrapping_add(1).max(1);
            st.command = PauseCommand::Restore {
                op_gen: st.next_op_gen,
                snaps,
            };
            self.pause.resume_cv.notify_all();

            let deadline = Instant::now() + Duration::from_secs(5);
            while st.acked_count < st.active_vcpus && !self.stop_requested.load(Ordering::Acquire) {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next, _) = self
                    .pause
                    .all_paused_cv
                    .wait_timeout(st, rem)
                    .unwrap_or_else(|e| e.into_inner());
                st = next;
            }
            let restore_err = st.op_error.take();
            let all_acked = st.acked_count >= st.active_vcpus;
            st.command = PauseCommand::None;
            if !all_acked || restore_err.is_some() {
                self.pause.user_paused.store(true, Ordering::Release);
                return Err(VmmError::Config(restore_err.unwrap_or_else(|| {
                    "timed out waiting for vCPUs to restore checkpoint state".into()
                })));
            }
        }

        if !was_user_paused {
            let _st = self.pause.state.lock().unwrap_or_else(|e| e.into_inner());
            self.pause.pause_requested.store(false, Ordering::Release);
            self.pause.resume_cv.notify_all();
        }
        ret
    }

    /// Marks all other vCPUs for SMI injection and kicks them out of `KVM_RUN` immediately.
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

/// Thread-safe handle to request clean VM shutdown/reset from signal handlers or `vmm.sock`.
#[derive(Clone)]
pub struct VmmControlHandle {
    platform: Arc<SharedPlatform>,
}

impl VmmControlHandle {
    pub fn request_shutdown(&self) {
        self.platform.request_stop(StopReason::Shutdown);
    }

    pub fn request_reset(&self) {
        self.platform.request_stop(StopReason::Reset);
    }

    /// Injects host-to-guest bytes into COM1's RX FIFO and asserts COM1 IRQ if enabled.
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

    /// Triggers a graceful guest ACPI power-button press (`PM1_STS.PWRBTN_STS` + SCI GSI 9).
    pub fn request_power_button(&self) {
        let _enabled = self
            .platform
            .acpi_pm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trigger_power_button();
        // Always pulse SCI (GSI 9) so ACPI guests that poll/handle PWRBTN_STS receive it.
        let _ = self.platform.irqs.pulse_irq(9);
    }

    /// Returns a snapshot of the current 2D RGBA8888 framebuffer `(w, h, generation, pixels)`.
    pub fn snapshot_rgba(&self) -> (u32, u32, u64, Vec<u8>) {
        self.platform.surface.snapshot_rgba()
    }

    /// Pauses all vCPU threads immediately via `SIGUSR1` + `PauseBarrier`.
    pub fn pause(&self) {
        let _op = self
            .platform
            .pause
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.platform
            .pause
            .user_paused
            .store(true, Ordering::Release);
        self.platform
            .pause
            .pause_requested
            .store(true, Ordering::Release);
        self.platform.kick_all_vcpus();
    }

    /// Resumes all paused vCPU threads.
    pub fn resume(&self) {
        let _op = self
            .platform
            .pause
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.platform
            .pause
            .user_paused
            .store(false, Ordering::Release);
        let _st = self
            .platform
            .pause
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.platform
            .pause
            .pause_requested
            .store(false, Ordering::Release);
        self.platform.pause.resume_cv.notify_all();
    }

    /// Returns `true` if the VM is currently paused by the user.
    pub fn is_paused(&self) -> bool {
        self.platform.pause.is_user_paused()
    }

    fn quiesced_ctx(&self) -> QuiescedVm<'_> {
        QuiescedVm {
            vm: &self.platform.vm,
            mem: &self.platform.memory,
            smm: self.platform.smm.as_deref(),
            disks: &self.platform.disks,
        }
    }

    /// Creates a named CoW memory + disk checkpoint (<50 ms after base epoch).
    pub fn checkpoint(&self, name: &str) -> Result<CheckpointInfo> {
        let ctx = self.quiesced_ctx();
        self.platform.with_vcpus_paused(true, |vcpus| {
            let mut engine = self
                .platform
                .checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let info = engine.create_checkpoint(name, vcpus, &ctx)?;
            Ok((info, None))
        })
    }

    /// Rewinds guest RAM, disks, and vCPU/device state back to a named checkpoint (<50 ms).
    pub fn rewind(&self, name: &str) -> Result<RewindReport> {
        let ctx = self.quiesced_ctx();
        self.platform.with_vcpus_paused(false, |_| {
            let mut engine = self
                .platform
                .checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (report, vcpus) = engine.rewind_to(name, &ctx)?;
            Ok((report, Some(vcpus)))
        })
    }

    /// Lists all active CoW checkpoints.
    pub fn list_checkpoints(&self) -> Vec<CheckpointInfo> {
        self.platform
            .checkpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .list()
    }

    /// Deletes a named checkpoint and releases its disk snapshots.
    pub fn delete_checkpoint(&self, name: &str) -> Result<bool> {
        let ctx = self.quiesced_ctx();
        self.platform
            .checkpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .delete(name, &ctx)
    }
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
    /// Creates and initializes a KVM virtual machine from `spec`.
    pub fn create(spec: &VmSpec) -> Result<Self> {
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

        // Standard x86_64 KVM setup: TSS + identity map + in-kernel LAPIC/IOAPIC + PIT2.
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

        // Register Low RAM (slot 0) and optional High RAM (slot 3, above 4 GiB) in Address Space 0,
        // and mirror them into Address Space 1 (`KVM_SMM_ADDRESS_SPACE`) when SMM is enabled so
        // vCPUs executing in SMM always have full access to TSEG + guest RAM.
        for (idx, (gpa, size, host_ptr)) in memory.kvm_regions().into_iter().enumerate() {
            let slot = if idx == 0 { 0 } else { 3 };
            let region = kvm_userspace_memory_region {
                slot,
                flags: 0,
                guest_phys_addr: gpa,
                memory_size: size,
                userspace_addr: host_ptr,
            };
            // SAFETY: `memory` is owned by `SharedPlatform` for the lifetime of `vm`.
            unsafe {
                vm.set_user_memory_region(region)
                    .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION", e))?;
            }
            if spec.enable_smm {
                let smm_region = kvm_userspace_memory_region {
                    slot: kvm_slot_with_as(slot, KVM_SMM_ADDRESS_SPACE),
                    flags: 0,
                    guest_phys_addr: gpa,
                    memory_size: size,
                    userspace_addr: host_ptr,
                };
                // SAFETY: Same backing memory; Address Space 1 is KVM's SMM memory view.
                unsafe {
                    vm.set_user_memory_region(smm_region)
                        .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION(smm)", e))?;
                }
            }
        }

        let smm_ctrl = spec
            .enable_smm
            .then(|| Arc::new(SmmController::new(Arc::clone(&vm), Arc::clone(&memory))));

        let irqs = Arc::new(IrqRouter::new(Arc::clone(&vm)));
        let (disp_w, disp_h) = spec.display_size;
        let surface = Arc::new(FrameSurface::new(disp_w.max(64), disp_h.max(64)));

        let mut virtio_bus = VirtioMmioBus::new();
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

            let shm_base = high_pci_mmio_base(mem_size as u64);
            let shm_gpa_tracker = Arc::new(AtomicU64::new(shm_base));
            let nr_memslots = u32::try_from(kvm.check_extension_int(kvm_ioctls::Cap::NrMemslots))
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

            let (mut gpu, gpu_handle) = VirtioGpu::new_with_options(
                disp_w.max(64),
                disp_h.max(64),
                Arc::clone(&surface),
                None,
                gpu_3d_cfg,
            );
            gpu_3d_active = gpu.has_3d();
            gpu_venus_active = gpu.has_venus();
            if let Some(sock_path) = &spec.display_socket {
                let (srv, sink) = DisplayServer::start(
                    sock_path.clone(),
                    (disp_w.max(64), disp_h.max(64)),
                    mux.clone(),
                    gpu_handle,
                )?;
                gpu.set_event_sink(sink);
                display_server = Some(srv);
            }

            // Class 0x03 / Subclass 0x80 = non-VGA Display Controller (`virtio-gpu-pci`),
            // so OVMF binds `VirtioGpuDxe` directly instead of legacy `QemuVideoDxe`.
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
            // Class 0x09 / Subclass 0x80 = Input Device Controller (`virtio-input-pci`)
            pci_bus.add_virtio_device(0x09, 0x80, Box::new(kbd));
            pci_bus.add_virtio_device(0x09, 0x80, Box::new(tab));
            pci_bus.add_virtio_device(0x09, 0x80, Box::new(ms));
            input_mux = Some(mux);
        }

        if spec.enable_audio {
            // Class 0x04 / Subclass 0x01 = Multimedia Audio Device (`virtio-snd-pci`)
            pci_bus.add_virtio_device(
                0x04,
                0x01,
                Box::new(VirtioSnd::new(spec.vm_name.as_deref())),
            );
        }

        if let Some(net_sock) = &spec.vhost_net_socket {
            let (slot, bar, irq) = pci_bus.alloc_slot_bar_irq();
            let mac = derive_vm_mac(spec.vm_name.as_deref().unwrap_or("crucible"));
            let net = VhostPciDevice::new_vhost_user_net(slot, bar, irq, net_sock, mac)?;
            pci_bus.add_endpoint(Box::new(net));
        }

        for fs_spec in &spec.shared_fs {
            let (slot, bar, irq) = pci_bus.alloc_slot_bar_irq();
            let fs_dev = VhostPciDevice::new_vhost_user_fs(
                slot,
                bar,
                irq,
                &fs_spec.socket_path,
                &fs_spec.tag,
            )?;
            pci_bus.add_endpoint(Box::new(fs_dev));
        }

        if let Some(cid) = spec.vsock_cid {
            let (slot, bar, irq) = pci_bus.alloc_slot_bar_irq();
            let vsock = VhostPciDevice::new_vhost_vsock(slot, bar, irq, memory.mmap_arc(), cid)?;
            pci_bus.add_endpoint(Box::new(vsock));
        }
        if spec.enable_rng {
            if matches!(spec.boot, BootSource::LinuxDirect { .. }) {
                virtio_bus.add_device(Box::new(VirtioRng::new()?));
            } else {
                pci_bus.add_virtio_device(0x00, 0xff, Box::new(VirtioRng::new()?));
            }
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
        let mut pflash_code = None;
        let mut pflash_vars: Option<CfiPflash01> = None;

        let mut vcpus = Vec::with_capacity(num_vcpus as usize);
        for id in 0..num_vcpus {
            let vcpu = vm
                .create_vcpu(u64::from(id))
                .map_err(|e| map_kvm_err("KVM_CREATE_VCPU", e))?;
            vcpus.push(vcpu);
        }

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
                    &vcpus[0],
                    0,
                    num_vcpus,
                    loaded.entry_rip,
                    loaded.boot_params_gpa,
                )?;
                for (idx, vcpu) in vcpus.iter().enumerate().skip(1) {
                    let cpuid = build_vcpu_cpuid(&kvm, idx as u32, num_vcpus, spec.os_family)?;
                    vcpu.set_cpuid2(&cpuid)
                        .map_err(|e| map_kvm_err("KVM_SET_CPUID2", e))?;
                    vcpu.set_mp_state(kvm_mp_state {
                        mp_state: KVM_MP_STATE_UNINITIALIZED,
                    })
                    .map_err(|e| map_kvm_err("KVM_SET_MP_STATE", e))?;
                }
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
                let regs = kvm_regs {
                    rip: *load_addr,
                    rflags: 0x2,
                    ..Default::default()
                };
                vcpus[0]
                    .set_regs(&regs)
                    .map_err(|e| map_kvm_err("KVM_SET_REGS", e))?;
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

                let code_gpa = FOUR_GIB - (code_bytes.len() as u64);
                let vars_gpa = code_gpa - (vars_bytes.len() as u64);

                let code_mem = GuestMemory::new(code_bytes.len())?;
                code_mem.write_slice(0, &code_bytes)?;
                let code_region = kvm_userspace_memory_region {
                    slot: 1,
                    flags: KVM_MEM_READONLY,
                    guest_phys_addr: code_gpa,
                    memory_size: code_bytes.len() as u64,
                    userspace_addr: code_mem.host_addr(),
                };
                // SAFETY: `code_mem` is stored in `VmmMachine` for the lifetime of `vm`.
                unsafe {
                    vm.set_user_memory_region(code_region)
                        .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION(code)", e))?;
                }
                if spec.enable_smm {
                    let smm_code_region = kvm_userspace_memory_region {
                        slot: kvm_slot_with_as(1, KVM_SMM_ADDRESS_SPACE),
                        flags: KVM_MEM_READONLY,
                        guest_phys_addr: code_gpa,
                        memory_size: code_bytes.len() as u64,
                        userspace_addr: code_mem.host_addr(),
                    };
                    // SAFETY: `code_mem` lives for the lifetime of `vm`.
                    unsafe {
                        vm.set_user_memory_region(smm_code_region)
                            .map_err(|e| map_kvm_err("KVM_SET_USER_MEMORY_REGION(code_smm)", e))?;
                    }
                }

                // Expose `OVMF_VARS.fd` via CFI `pflash01` MMIO so OVMF detects real flash
                // (`FD behaves as FLASH`) and persists UEFI NVRAM (`BootOrder`, Secure Boot).
                // When SMM is enabled, gate flash writes so only SMM code can modify NVRAM.
                let backing = vars_writable.then_some(vars.as_path());
                pflash_code = Some(code_mem);
                pflash_vars = Some(
                    CfiPflash01::new(vars_gpa, vars_bytes, backing)?
                        .with_smm_only_writes(spec.enable_smm),
                );

                for (idx, vcpu) in vcpus.iter().enumerate() {
                    let cpuid = build_vcpu_cpuid(&kvm, idx as u32, num_vcpus, spec.os_family)?;
                    vcpu.set_cpuid2(&cpuid)
                        .map_err(|e| map_kvm_err("KVM_SET_CPUID2", e))?;

                    let mut sregs = vcpu
                        .get_sregs()
                        .map_err(|e| map_kvm_err("KVM_GET_SREGS", e))?;
                    sregs.cs.selector = 0xf000;
                    sregs.cs.base = 0xffff_0000;
                    vcpu.set_sregs(&sregs)
                        .map_err(|e| map_kvm_err("KVM_SET_SREGS", e))?;

                    let regs = kvm_regs {
                        rip: 0xfff0,
                        rflags: 0x2,
                        ..Default::default()
                    };
                    vcpu.set_regs(&regs)
                        .map_err(|e| map_kvm_err("KVM_SET_REGS", e))?;

                    if idx > 0 {
                        // APs wait in UNINITIALIZED until OVMF MpInitLib / OS sends INIT-SIPI-SIPI.
                        vcpu.set_mp_state(kvm_mp_state {
                            mp_state: KVM_MP_STATE_UNINITIALIZED,
                        })
                        .map_err(|e| map_kvm_err("KVM_SET_MP_STATE", e))?;
                    }
                }
            }
        }

        let serial_stderr = std::env::var_os("CRUCIBLE_SERIAL_STDERR").is_some();
        let serial_log_file = spec.serial_log.as_ref().and_then(|p| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
                .map(Mutex::new)
        });
        let serial = if serial_stderr || serial_log_file.is_some() {
            Serial16550::new().with_tx_callback(move |b| {
                use std::io::Write as _;
                if serial_stderr {
                    let _ = std::io::stderr().write_all(&[b]);
                }
                if let Some(f) = &serial_log_file
                    && let Ok(mut file) = f.lock()
                {
                    let _ = file.write_all(&[b]);
                }
            })
        } else {
            Serial16550::new()
        };
        let checkpoint_dir = spec.checkpoint_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "crucible-checkpoints-{}-{}",
                spec.vm_name.as_deref().unwrap_or("vm"),
                std::process::id()
            ))
        });
        let stop_evt = EventFd::new(libc::EFD_NONBLOCK)?;
        let vcpu_smi_pending = (0..num_vcpus).map(|_| AtomicBool::new(false)).collect();
        let dma_memory = memory.dma_view();
        let platform = Arc::new(SharedPlatform {
            vm: Arc::clone(&vm),
            memory,
            dma_memory,
            irqs,
            serial: Mutex::new(serial),
            pci_bus: Mutex::new(pci_bus),
            pflash: Mutex::new(pflash_vars),
            tpm: Mutex::new(tpm),
            smm: smm_ctrl,
            kvm_slots: kvm_slots_mgr,
            cmos: Mutex::new(cmos),
            acpi_pm: Mutex::new(acpi_pm),
            fw_cfg: Mutex::new(fw_cfg),
            virtio_bus: Mutex::new(virtio_bus),
            firmware_log: Mutex::new(Vec::new()),
            surface: Arc::clone(&surface),
            disks: disk_checkpoint_handles,
            checkpoints: Mutex::new(CheckpointEngine::new(checkpoint_dir)),
            pause: PauseBarrier::new(),
            stop_requested: AtomicBool::new(false),
            stop_reason: Mutex::new(None),
            total_exits: AtomicU64::new(0),
            vcpu_smi_pending,
            vcpu_tids: Mutex::new(Vec::with_capacity(num_vcpus as usize)),
            stop_evt,
        });

        let cua_server = if let Some(cua_path) = &spec.cua_socket {
            let ctl = VmmControlHandle {
                platform: Arc::clone(&platform),
            };
            Some(CuaServer::start(
                cua_path.clone(),
                ctl,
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

    pub fn has_3d(&self) -> bool {
        self.gpu_3d_active
    }

    pub fn has_venus(&self) -> bool {
        self.gpu_venus_active
    }

    /// Prevents `Drop` from sending `PTM_SHUTDOWN` to `swtpm` (used before guest reboot
    /// so the supervisor's `swtpm` daemon stays alive for the next boot iteration).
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
        let log = self
            .platform
            .firmware_log
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&log).into_owned()
    }

    /// Runs all vCPU threads concurrently until halt, shutdown, serial/firmware match,
    /// first rendered frame, or budget exhaustion.
    pub fn run(&mut self, budget: &RunBudget) -> Result<VmRunSummary> {
        ensure_vcpu_kick_handler();

        let start = Instant::now();
        self.platform.stop_requested.store(false, Ordering::Release);
        *self
            .platform
            .stop_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.platform.total_exits.store(0, Ordering::Relaxed);
        self.platform
            .vcpu_tids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        // Drain any stale stop_evt signal from a prior `run()` call.
        let _ = self.platform.stop_evt.read();

        let budget_arc = Arc::new(budget.clone());
        let mut first_err: Option<VmmError> = None;

        thread::scope(|scope| {
            // 1. Spawn zero-CPU-idle timeout watchdog when a wall-clock timeout is set.
            if let Some(timeout) = budget.timeout {
                let watchdog_plat = Arc::clone(&self.platform);
                scope.spawn(move || {
                    let deadline = Instant::now() + timeout;
                    let mut pfd = libc::pollfd {
                        fd: watchdog_plat.stop_evt.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    loop {
                        if watchdog_plat.stop_requested.load(Ordering::Acquire) {
                            return;
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            watchdog_plat.request_stop(StopReason::TimedOut);
                            return;
                        }
                        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
                        pfd.revents = 0;
                        // SAFETY: `pfd` points to a single valid `pollfd` struct.
                        let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                        if ret < 0 {
                            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            return;
                        }
                        if ret > 0 {
                            return;
                        }
                    }
                });
            }

            // 2. If `stop_on_first_frame` is enabled, wait event-driven on `FrameSurface`
            //    so `ioeventfd` VirtIO-GPU flushes wake and stop the VM immediately.
            if budget.stop_on_first_frame {
                let frame_plat = Arc::clone(&self.platform);
                let frame_timeout = budget.timeout;
                scope.spawn(move || {
                    if frame_plat
                        .surface
                        .wait_for_change_or_cancel(0, frame_timeout, &frame_plat.stop_requested)
                        .is_some()
                        && !frame_plat.stop_requested.load(Ordering::Acquire)
                    {
                        frame_plat.request_stop(StopReason::FirstFrameRendered);
                    }
                });
            }

            // 3. Spawn one OS thread per vCPU (zero BQL).
            let mut handles = Vec::with_capacity(self.vcpus.len());
            for (vcpu_id, vcpu) in self.vcpus.iter_mut().enumerate() {
                let plat = Arc::clone(&self.platform);
                let b = Arc::clone(&budget_arc);
                let handle = scope.spawn(move || run_vcpu_loop(vcpu_id as u32, vcpu, &plat, &b));
                handles.push(handle);
            }

            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    Err(_) => {
                        self.platform.request_stop(StopReason::Shutdown);
                        if first_err.is_none() {
                            first_err = Some(VmmError::Config("vCPU thread panicked".into()));
                        }
                    }
                }
            }

            // Wake watchdog & frame watcher if they haven't exited yet.
            let _ = self.platform.stop_evt.write(1);
            self.platform.surface.wake_waiters();
        });

        if let Some(err) = first_err {
            return Err(err);
        }

        let stop_reason = self
            .platform
            .stop_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or(StopReason::Shutdown);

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

struct VcpuThreadGuard<'a> {
    platform: &'a SharedPlatform,
    tid: libc::pthread_t,
}

impl<'a> VcpuThreadGuard<'a> {
    fn register(platform: &'a SharedPlatform, vcpu_id: u32, vcpu: &mut VcpuFd) -> Self {
        // SAFETY: `pthread_self` returns the calling thread's pthread_t.
        let tid = unsafe { libc::pthread_self() };
        ACTIVE_VCPU_PTR.with(|cell| cell.set(vcpu as *mut VcpuFd));
        platform
            .vcpu_tids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((vcpu_id, tid));
        platform.pause.register_vcpu();
        Self { platform, tid }
    }
}

impl Drop for VcpuThreadGuard<'_> {
    fn drop(&mut self) {
        self.platform.pause.unregister_vcpu();
        let mut tids = self
            .platform
            .vcpu_tids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        tids.retain(|&(_, t)| t != self.tid);
        ACTIVE_VCPU_PTR.with(|cell| cell.set(std::ptr::null_mut()));
    }
}

fn run_vcpu_loop(
    vcpu_id: u32,
    vcpu: &mut VcpuFd,
    platform: &SharedPlatform,
    budget: &RunBudget,
) -> Result<()> {
    let _guard = VcpuThreadGuard::register(platform, vcpu_id, vcpu);

    while !platform.stop_requested.load(Ordering::Acquire) {
        if platform.pause.is_paused() {
            vcpu.set_kvm_immediate_exit(0);
            platform
                .pause
                .park_vcpu(vcpu_id, vcpu, &platform.stop_requested);
            continue;
        }
        if platform.smm.as_ref().is_some_and(|s| s.has_failed()) {
            platform.request_stop(StopReason::Shutdown);
            return Err(VmmError::Memory(
                "VM halted: SMM TSEG memory-protection transition failed".into(),
            ));
        }
        if platform.kvm_slots.as_ref().is_some_and(|s| s.has_failed()) {
            platform.request_stop(StopReason::Shutdown);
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
        let exits = platform.total_exits.fetch_add(1, Ordering::Relaxed) + 1;
        if exits > budget.max_exits {
            platform.request_stop(StopReason::MaxExitsReached);
            break;
        }

        let exit = match vcpu.run() {
            Ok(exit) => exit,
            Err(err) if err.errno() == libc::EINTR || err.errno() == libc::EAGAIN => {
                vcpu.set_kvm_immediate_exit(0);
                continue;
            }
            Err(err) => {
                vcpu.set_kvm_immediate_exit(0);
                platform.request_stop(StopReason::Shutdown);
                return Err(map_kvm_err("KVM_RUN", err));
            }
        };

        let mut inject_self_smi = false;
        match exit {
            VcpuExit::IoOut(port, data) => {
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
                            .is_some_and(|needle| serial.output_string().contains(needle))
                    };
                    if raise_irq {
                        let _ = platform.irqs.pulse_irq(COM1_IRQ);
                    }
                    if matched {
                        platform.request_stop(StopReason::SerialMatched);
                        break;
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
                            .is_some_and(|needle| {
                                String::from_utf8_lossy(&log).contains(needle.as_str())
                            })
                    };
                    if matched {
                        platform.request_stop(StopReason::FirmwareLogMatched);
                        break;
                    }
                } else if port == CMOS_INDEX_PORT || port == CMOS_DATA_PORT {
                    let mut cmos = platform.cmos.lock().unwrap_or_else(|e| e.into_inner());
                    for &byte in data {
                        cmos.write(port, byte);
                    }
                } else if port == PCI_RESET_PORT && (data.first().copied().unwrap_or(0) & 0x06) != 0
                {
                    platform.request_stop(StopReason::Reset);
                    break;
                } else {
                    let pci_handled = platform
                        .pci_bus
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .io_write(port, data);
                    if !pci_handled {
                        let fw_handled = platform
                            .fw_cfg
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .io_write(port, data, &platform.dma_memory)?;
                        if !fw_handled {
                            let smi_locked =
                                platform.smm.as_ref().is_some_and(|s| s.is_smi_locked());
                            let outcome = platform
                                .acpi_pm
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .write(port, data, smi_locked);
                            if outcome.trigger_smi && platform.smm.is_some() {
                                let broadcast = platform
                                    .fw_cfg
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .broadcast_smi_enabled();
                                if broadcast {
                                    platform.broadcast_smi_to_others(vcpu_id);
                                }
                                inject_self_smi = true;
                            }
                            if (outcome.handled && outcome.shutdown)
                                || (port == 0x64 && data.first() == Some(&0xfe))
                            {
                                platform.request_stop(StopReason::Shutdown);
                                break;
                            }
                        }
                    }
                }
            }
            VcpuExit::IoIn(port, data) => {
                if (COM1_PORT_BASE..=COM1_PORT_END).contains(&port) {
                    let mut serial = platform.serial.lock().unwrap_or_else(|e| e.into_inner());
                    for byte in data.iter_mut() {
                        *byte = serial.read(port - COM1_PORT_BASE);
                    }
                } else if port == OVMF_DEBUG_PORT {
                    data.fill(0xe9); // OVMF debugcon presence signature
                } else if port == CMOS_INDEX_PORT || port == CMOS_DATA_PORT {
                    let cmos = platform.cmos.lock().unwrap_or_else(|e| e.into_inner());
                    for byte in data.iter_mut() {
                        *byte = cmos.read(port);
                    }
                } else if platform
                    .pci_bus
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .io_read(port, data)
                    || platform
                        .acpi_pm
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .read(port, data)
                    || platform
                        .fw_cfg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .io_read(port, data)
                {
                    // Handled by PCI config, ACPI PM, or fw_cfg.
                } else {
                    data.fill(0xff);
                }
            }
            VcpuExit::MmioRead(addr, data) => {
                let tpm_handled = platform
                    .tpm
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|tpm| tpm.mmio_read(addr, data));
                let pflash_handled = !tpm_handled
                    && platform
                        .pflash
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .is_some_and(|pf| pf.mmio_read(addr, data));
                if !tpm_handled && !pflash_handled {
                    let handled = {
                        let mut pci = platform.pci_bus.lock().unwrap_or_else(|e| e.into_inner());
                        pci.ecam_read(addr, data) || pci.mmio_read(addr, data)
                    };
                    if !handled {
                        let mmio_handled = platform
                            .virtio_bus
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .read(addr, data);
                        if !mmio_handled {
                            data.fill(0xff);
                        }
                    }
                }
            }
            VcpuExit::MmioWrite(addr, data) => {
                let mut mmio_buf = [0u8; 8];
                let mmio_len = data.len().min(mmio_buf.len());
                mmio_buf[..mmio_len].copy_from_slice(&data[..mmio_len]);
                let mmio_data = &mmio_buf[..mmio_len];

                let tpm_handled = platform
                    .tpm
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                    .is_some_and(|tpm| tpm.mmio_write(addr, mmio_data));
                let pflash_handled = if tpm_handled {
                    false
                } else {
                    let mut pf_guard = platform.pflash.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pf) = pf_guard.as_mut()
                        && pf.contains(addr)
                    {
                        let in_smm = if pf.smm_only_writes() {
                            vcpu.get_vcpu_events()
                                .map(|ev| ev.smi.smm != 0)
                                .unwrap_or(false)
                        } else {
                            true
                        };
                        pf.mmio_write_with_smm(addr, mmio_data, in_smm)
                    } else {
                        false
                    }
                };
                if !tpm_handled && !pflash_handled {
                    let pci_handled = {
                        let mut pci = platform.pci_bus.lock().unwrap_or_else(|e| e.into_inner());
                        if pci.ecam_write(addr, mmio_data) {
                            true
                        } else {
                            pci.mmio_write(addr, mmio_data, &platform.memory, Some(&platform.irqs))?
                        }
                    };
                    if !pci_handled {
                        let irq = platform
                            .virtio_bus
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .write(addr, mmio_data, &platform.dma_memory)?;
                        if let Some(irq) = irq {
                            let _ = platform.irqs.pulse_irq(irq);
                        }
                    }
                }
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
                platform.request_stop(StopReason::Shutdown);
                return Err(VmmError::VcpuFailEntry { reason, cpu });
            }
            VcpuExit::InternalError => {
                platform.request_stop(StopReason::Shutdown);
                return Err(VmmError::VcpuInternalError { suberror: 0 });
            }
            _ => continue,
        }
        if inject_self_smi {
            let _ = vcpu.smi();
        }
    }

    Ok(())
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
            vcpus: 1,
            memory_mib: 16,
            os_family: GuestOsFamily::LinuxKvm,
            boot: BootSource::RealModePayload {
                load_addr: 0x1000,
                code,
            },
            enable_rng: false,
            enable_gpu: false,
            enable_3d: false,
            allow_venus: true,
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
        })
        .expect("create KVM VM");

        let summary = vm.run(&RunBudget::default()).expect("run VM");
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
        assert_eq!(summary.serial_output, "OK\n");
    }

    #[test]
    fn kvm_cow_checkpoint_and_rewind_over_cua_sock_is_sub_50ms() {
        if !Path::new("/dev/kvm").exists() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let cua_sock = dir.path().join("cua.sock");

        // Real-mode x86 loop:
        //   0x1000: mov dx, 0x3f8
        //   0x1003: mov al, 'R'
        //   0x1005: out dx, al        (signal ready on serial)
        //   0x1006: inc dword ptr [0x2000]   (66 ff 06 00 20)
        //   0x100b: jmp short 0x1006         (eb f9)
        let code: Vec<u8> = vec![
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb0, b'R', // mov al, 'R'
            0xee, // out dx, al
            0x66, 0xff, 0x06, 0x00, 0x20, // inc dword ptr [0x2000]
            0xeb, 0xf9, // jmp -7
        ];

        let mut vm = VmmMachine::create(&VmSpec {
            vcpus: 1,
            memory_mib: 16,
            os_family: GuestOsFamily::LinuxKvm,
            boot: BootSource::RealModePayload {
                load_addr: 0x1000,
                code,
            },
            enable_rng: false,
            enable_gpu: false,
            enable_3d: false,
            allow_venus: false,
            enable_audio: false,
            display_size: (640, 480),
            disks: Vec::new(),
            cdrom_iso: None,
            display_socket: None,
            cua_socket: Some(cua_sock.clone()),
            checkpoint_dir: Some(dir.path().join("checkpoints")),
            serial_log: None,
            vhost_net_socket: None,
            vm_name: Some("cp-test".into()),
            shared_fs: Vec::new(),
            vsock_cid: None,
            enable_smm: false,
            tpm_socket: None,
        })
        .expect("create KVM VM");

        let ctl = vm.control_handle();
        let mem = Arc::clone(&vm.platform.memory);
        let cua_sock_bg = cua_sock.clone();

        let client = thread::spawn(move || {
            use crate::cua_server::{CuaRequest, send_cua_request};

            // 1. Pause VM via cua.sock once it has started executing.
            let resp = send_cua_request(&cua_sock_bg, &CuaRequest::Pause).expect("pause");
            assert!(resp.ok);
            assert_eq!(resp.paused, Some(true));

            // Write a known sentinel into guest RAM at 0x3000 and take checkpoint "cp1".
            mem.write_u32(0x3000, 0x1122_3344).expect("write sentinel");
            let cp = send_cua_request(&cua_sock_bg, &CuaRequest::Checkpoint { name: "cp1".into() })
                .expect("checkpoint cp1");
            assert!(cp.ok, "cp1 error: {:?}", cp.error);
            let cp_info = cp.checkpoint.expect("checkpoint info");
            assert!(cp_info.dirty_tracked);
            assert!(cp_info.saved_pages >= 1);

            // Resume briefly so the guest runs and dirties page 0x2000.
            let res = send_cua_request(&cua_sock_bg, &CuaRequest::Resume).expect("resume");
            assert!(res.ok);
            assert_eq!(res.paused, Some(false));

            // Take a second incremental checkpoint "cp2" (should be tiny & fast).
            let cp2 =
                send_cua_request(&cua_sock_bg, &CuaRequest::Checkpoint { name: "cp2".into() })
                    .expect("checkpoint cp2");
            assert!(cp2.ok, "cp2 error: {:?}", cp2.error);

            // Mutate page 0x3000 directly after pausing and rewind to "cp1".
            let _ = send_cua_request(&cua_sock_bg, &CuaRequest::Pause).expect("pause2");
            mem.write_u32(0x3000, 0xdead_beef).expect("mutate sentinel");
            assert_eq!(mem.read_u32(0x3000).expect("read mutated"), 0xdead_beef);
            let rewind_start = Instant::now();
            let rw = send_cua_request(&cua_sock_bg, &CuaRequest::Rewind { name: "cp1".into() })
                .expect("rewind cp1");
            let wall_ms = rewind_start.elapsed().as_millis();
            assert!(rw.ok, "rewind error: {:?}", rw.error);
            let report = rw.rewind.expect("rewind report");
            assert!(
                report.elapsed_us < 50_000 && wall_ms < 50,
                "expected sub-50ms end-to-end rewind, engine={} us, wall={} ms",
                report.elapsed_us,
                wall_ms
            );
            assert_eq!(
                mem.read_u32(0x3000).expect("read restored sentinel"),
                0x1122_3344,
                "expected userspace-mutated sentinel to be restored by rewind"
            );
            let _ = send_cua_request(&cua_sock_bg, &CuaRequest::Resume).expect("resume2");

            // List and delete checkpoints.
            let list = send_cua_request(&cua_sock_bg, &CuaRequest::ListCheckpoints).expect("list");
            assert_eq!(list.checkpoints.as_ref().map(Vec::len), Some(2));
            let del = send_cua_request(
                &cua_sock_bg,
                &CuaRequest::DeleteCheckpoint { name: "cp2".into() },
            )
            .expect("delete");
            assert!(del.ok);
            assert_eq!(del.checkpoints.as_ref().map(Vec::len), Some(1));

            ctl.request_shutdown();
        });

        let summary = vm
            .run(&RunBudget {
                max_exits: 5_000_000,
                timeout: Some(Duration::from_secs(10)),
                stop_on_serial_contains: None,
                stop_on_firmware_log_contains: None,
                stop_on_first_frame: false,
                trace_firmware_log: false,
            })
            .expect("run VM");
        client.join().expect("client thread joins");
        assert_eq!(summary.stop_reason, StopReason::Shutdown);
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
            vcpus: 2,
            memory_mib: 512,
            os_family: GuestOsFamily::LinuxKvm,
            boot: BootSource::LinuxDirect {
                kernel: kernel_path,
                initrd: None,
                cmdline: "console=ttyS0 earlyprintk=ttyS0,keep nokaslr noapic reboot=k panic=1"
                    .into(),
            },
            enable_rng: true,
            enable_gpu: false,
            enable_3d: false,
            allow_venus: true,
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
        })
        .expect("create Linux KVM VM");

        let summary = vm
            .run(&RunBudget {
                max_exits: 500_000,
                timeout: Some(Duration::from_secs(5)),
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
    fn kvm_boots_real_ovmf_uefi_smp_with_pflash_virtio_scsi_cdrom_and_gpu() {
        if !Path::new("/dev/kvm").exists() {
            return;
        }
        let Some((code_path, vars_template)) = find_host_ovmf() else {
            return;
        };

        // Copy OVMF_VARS.fd to a writable temp file so CFI pflash01 persists real UEFI NVRAM.
        let dir = tempfile::tempdir().expect("tempdir");
        let vars_path = dir.path().join("OVMF_VARS.fd");
        fs::copy(&vars_template, &vars_path).expect("copy OVMF_VARS.fd");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&vars_path, fs::Permissions::from_mode(0o644))
                .expect("make OVMF_VARS.fd writable");
        }

        let mut vm = VmmMachine::create(&VmSpec {
            vcpus: 4,
            memory_mib: 1024,
            os_family: GuestOsFamily::LinuxKvm,
            boot: BootSource::UefiFirmware {
                code: code_path,
                vars: vars_path,
                vars_writable: true,
            },
            enable_rng: true,
            enable_gpu: true,
            enable_3d: true,
            allow_venus: true,
            enable_audio: true,
            display_size: (1280, 720),
            disks: Vec::new(),
            cdrom_iso: find_host_iso(),
            display_socket: Some(dir.path().join("display.sock")),
            cua_socket: Some(dir.path().join("cua.sock")),
            checkpoint_dir: Some(dir.path().join("checkpoints")),
            serial_log: None,
            vhost_net_socket: None,
            vm_name: Some("ovmf-test".into()),
            shared_fs: Vec::new(),
            vsock_cid: None,
            enable_smm: false,
            tpm_socket: None,
        })
        .expect("create 4-vCPU UEFI KVM VM with pflash, VirtIO-SCSI CD-ROM & VirtIO-GPU");

        let summary = vm
            .run(&RunBudget {
                max_exits: 5_000_000,
                timeout: Some(Duration::from_secs(15)),
                stop_on_serial_contains: None,
                stop_on_firmware_log_contains: None,
                stop_on_first_frame: true,
                trace_firmware_log: false,
            })
            .expect("boot 4-vCPU OVMF UEFI firmware on KVM");

        assert_eq!(
            summary.stop_reason,
            StopReason::FirstFrameRendered,
            "expected OVMF VirtIO-GPU GOP to flush a live frame, got {:?}\nframe_gen={}\nfirmware_log (tail):\n{}",
            summary.stop_reason,
            summary.frame_generation,
            &summary.firmware_log[summary.firmware_log.len().saturating_sub(2500)..]
        );
        assert!(summary.frame_generation >= 1);
        let flash_lines: Vec<&str> = summary
            .firmware_log
            .lines()
            .filter(|l| {
                l.contains("Flash")
                    || l.contains("Scsi")
                    || l.contains("Smbios")
                    || l.contains("SMBIOS")
            })
            .collect();
        assert!(
            summary
                .firmware_log
                .contains("QemuFlashDetected => FD behaves as FLASH, writable"),
            "expected OVMF to detect real CFI pflash01 NVRAM; relevant lines:\n{}",
            flash_lines.join("\n")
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
        let gpu_lines: Vec<&str> = summary
            .firmware_log
            .lines()
            .filter(|l| {
                l.contains("Virtio")
                    || l.contains("BAR[")
                    || l.contains("PMem64")
                    || l.contains("Mem64")
                    || l.contains("00/02/00")
                    || l.contains("00|02|00")
            })
            .collect();
        assert!(
            summary
                .firmware_log
                .contains("VirtioGpuDriverBindingStart: produced GOP"),
            "expected VirtioGpuDxe GOP; relevant lines:\n{}",
            gpu_lines.join("\n")
        );
    }

    #[test]
    fn kvm_boots_ovmf_secure_boot_with_smm_and_tseg() {
        if !Path::new("/dev/kvm").exists() {
            return;
        }
        let Some((code_path, vars_template)) = find_host_ovmf_secboot() else {
            return;
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let vars_path = dir.path().join("OVMF_VARS.secboot.fd");
        fs::copy(&vars_template, &vars_path).expect("copy OVMF_VARS");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&vars_path, fs::Permissions::from_mode(0o644))
                .expect("make OVMF_VARS writable");
        }

        let mut vm = VmmMachine::create(&VmSpec {
            vcpus: 4,
            memory_mib: 1024,
            os_family: GuestOsFamily::LinuxKvm,
            boot: BootSource::UefiFirmware {
                code: code_path,
                vars: vars_path,
                vars_writable: true,
            },
            enable_rng: true,
            enable_gpu: true,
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
            vm_name: Some("ovmf-secboot-test".into()),
            shared_fs: Vec::new(),
            vsock_cid: None,
            enable_smm: true,
            tpm_socket: None,
        })
        .expect("create 4-vCPU UEFI Secure Boot (SMM) KVM VM");

        let summary = vm
            .run(&RunBudget {
                max_exits: 8_000_000,
                timeout: Some(Duration::from_secs(20)),
                stop_on_serial_contains: None,
                stop_on_firmware_log_contains: Some("ASSERT".into()),
                stop_on_first_frame: true,
                trace_firmware_log: false,
            })
            .expect("boot 4-vCPU OVMF Secure Boot + SMM on KVM");

        let smm_lines: Vec<&str> = summary
            .firmware_log
            .lines()
            .filter(|l| {
                l.contains("Smm")
                    || l.contains("SMM")
                    || l.contains("Flash")
                    || l.contains("Error")
                    || l.contains("Fail")
                    || l.contains("ASSERT")
                    || l.contains("Negotiate")
                    || l.contains("Variable")
            })
            .collect();
        let ipl_context: Vec<&str> = summary
            .firmware_log
            .lines()
            .skip_while(|l| !l.contains("PiSmmIpl.efi"))
            .take(50)
            .collect();
        assert_eq!(
            summary.stop_reason,
            StopReason::FirstFrameRendered,
            "expected OVMF secboot VirtIO-GPU GOP to flush a live frame, got {:?}\nipl_context:\n{}\nsmm_lines:\n{}",
            summary.stop_reason,
            ipl_context.join("\n"),
            smm_lines.join("\n")
        );
        assert!(
            summary
                .firmware_log
                .contains("QemuFlashDetected => FD behaves as FLASH, writable"),
            "expected SMM-gated CFI pflash01 NVRAM detection"
        );
        assert!(
            summary.firmware_log.contains("SmmControl2Dxe")
                || summary.firmware_log.contains("SmmAccess")
                || summary.firmware_log.contains("SMM"),
            "expected SMM initialization in OVMF firmware log"
        );
    }

    fn find_host_ovmf_secboot() -> Option<(PathBuf, PathBuf)> {
        let home = std::env::var("HOME").ok();
        let mut candidates = vec![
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
        ];
        if let Some(h) = home {
            let nix_dir = PathBuf::from(h).join(".nix-profile/share/qemu");
            candidates.insert(
                0,
                (
                    nix_dir.join("edk2-x86_64-secure-code.fd"),
                    nix_dir.join("edk2-i386-vars.fd"),
                ),
            );
        }
        candidates
            .into_iter()
            .find(|(code, vars)| code.is_file() && vars.is_file())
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
