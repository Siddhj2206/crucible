//! Process supervision for native `crucible-vmm`, `virtiofsd`, `swtpm`, and `passt`.
//!
//! Helper processes are tied to the supervisor lifecycle via
//! `PR_SET_PDEATHSIG(SIGTERM)` (with immediate parent-PID verification) and
//! monitored using Linux `pidfd_open`, `pidfd_send_signal`, `inotify`, and
//! `poll` — zero polling sleeps.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::VmConfig;
use crate::error::{Error, Result};
use crate::helpers::{LaunchOptions, build_passt_args, build_swtpm_args, build_virtiofsd_args};
use crate::paths::RuntimePaths;
use crate::probe::{GraphicsBackend, HostCapabilities};

/// Timeout waiting for a helper (`passt`, `virtiofsd`) or VMM control socket.
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Graceful ACPI shutdown timeout before escalating to `SIGTERM`.
const ACPI_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Graceful `SIGTERM` timeout before escalating to `SIGKILL`.
const SIGTERM_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Identity of a spawned Linux process (PID + `/proc/<pid>/stat` start time in
/// clock ticks) to prevent PID-reuse signaling bugs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    /// Numeric Linux PID.
    pub pid: u32,
    /// Process start time in clock ticks since boot (field 22 of `/proc/<pid>/stat`).
    pub start_time_ticks: u64,
}

impl ProcessIdentity {
    /// Capture the identity of a currently-running process `pid`.
    pub fn capture(pid: u32) -> Result<Self> {
        let start_time_ticks = read_proc_start_time(pid).ok_or_else(|| {
            Error::io(
                PathBuf::from(format!("/proc/{pid}/stat")),
                io::Error::new(io::ErrorKind::NotFound, "could not read process start time"),
            )
        })?;
        Ok(Self {
            pid,
            start_time_ticks,
        })
    }

    /// Check whether this exact process (same PID and start time, not a zombie)
    /// is still alive.
    pub fn is_alive(&self) -> bool {
        verify_proc_identity(self)
    }
}

/// Exclusive per-VM lifecycle lock backed by `flock(LOCK_EX | LOCK_NB)` on
/// `<state_dir>/<name>/vm.lock`.
pub struct VmLifecycleLock {
    _file: File,
}

impl VmLifecycleLock {
    /// Try to acquire an exclusive non-blocking lifecycle lock for `vm_name`.
    pub fn try_acquire(vm_name: &str, runtime: &RuntimePaths) -> Result<Self> {
        fs::create_dir_all(runtime.dir()).map_err(|e| Error::io(runtime.dir(), e))?;
        let lock_path = runtime.lock_file();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| Error::io(&lock_path, e))?;

        #[allow(
            unsafe_code,
            reason = "flock(LOCK_EX | LOCK_NB) acquires an advisory per-VM lifecycle lock"
        )]
        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor for `vm.lock`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Err(Error::VmState {
                    name: vm_name.to_owned(),
                    message: "VM is already running or another lifecycle operation is in progress"
                        .into(),
                });
            }
            return Err(Error::io(&lock_path, err));
        }

        Ok(Self { _file: file })
    }
}

/// Structured startup capability handshake reported by `crucible-vmm` over `vmm.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmmHandshake {
    /// VM boot generation (1 on initial boot, incremented on each guest reset).
    pub generation: u64,
    /// Actual graphics backend initialized by `crucible-vmm` (not a host-probe guess).
    pub graphics_backend: GraphicsBackend,
    /// Whether zero-copy DMA-BUF export is active.
    pub dmabuf: bool,
    /// Whether UEFI Secure Boot / SMM is active.
    pub secure_boot: bool,
    /// Whether TPM 2.0 (`swtpm` + CRB) is active.
    pub tpm: bool,
    /// Whether vhost-user networking (`passt`) is attached.
    pub networking: bool,
    /// Whether host↔guest `vhost-vsock` is attached.
    pub vsock: bool,
    /// Any requested features that degraded during initialization.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded: Vec<String>,
}

/// Persisted runtime state written to `<state_dir>/<name>/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeState {
    /// VM name.
    pub vm_name: String,
    /// Main `crucible-vmm` process identity (PID + start time).
    pub vmm: ProcessIdentity,
    /// `passt` helper identity, if networking is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passt: Option<ProcessIdentity>,
    /// `swtpm` TPM 2.0 emulator helper identity, if TPM is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swtpm: Option<ProcessIdentity>,
    /// `virtiofsd` helper identities, one per shared folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtiofsd: Vec<ProcessIdentity>,
    /// Whether this run is ephemeral / throwaway.
    pub ephemeral: bool,
    /// Whether this run is headless (`--headless`).
    pub headless: bool,
    /// Whether this run serves Crucible's embedded zero-copy `display.sock` viewport.
    #[serde(default)]
    pub embedded_display: bool,
    /// Whether UEFI Secure Boot + SMM is active for this run.
    #[serde(default)]
    pub secure_boot: bool,
    /// Whether TPM 2.0 (`swtpm` + `tpm-crb`) is active for this run.
    #[serde(default)]
    pub tpm: bool,
    /// Actual graphics backend active for this launch.
    pub graphics_backend: GraphicsBackend,
    /// Structured capability handshake reported by `crucible-vmm` after boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<VmmHandshake>,
}

impl RuntimeState {
    /// Load runtime state from `state.json` if present.
    pub fn load(runtime: &RuntimePaths) -> Result<Option<Self>> {
        let path = runtime.state_file();
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let state: Self = serde_json::from_str(&raw).map_err(|e| Error::Protocol {
            protocol: "state",
            message: format!("invalid state.json: {e}"),
        })?;
        Ok(Some(state))
    }

    /// Save runtime state to `state.json` and `vmm.pid`.
    pub fn save(&self, runtime: &RuntimePaths) -> Result<()> {
        fs::create_dir_all(runtime.dir()).map_err(|e| Error::io(runtime.dir(), e))?;
        let pid_path = runtime.vmm_pid_file();
        fs::write(&pid_path, format!("{}\n", self.vmm.pid)).map_err(|e| Error::io(&pid_path, e))?;
        let state_path = runtime.state_file();
        let json = serde_json::to_string_pretty(self).map_err(|e| Error::Protocol {
            protocol: "state",
            message: e.to_string(),
        })?;
        fs::write(&state_path, json).map_err(|e| Error::io(&state_path, e))?;
        Ok(())
    }

    /// Return all helper process identities (`passt` + `swtpm` + `virtiofsd`).
    pub fn helpers(&self) -> Vec<ProcessIdentity> {
        let mut out = self.virtiofsd.clone();
        if let Some(p) = self.passt {
            out.push(p);
        }
        if let Some(t) = self.swtpm {
            out.push(t);
        }
        out
    }
}

/// RAII guard that owns spawned children during startup and cleans them up on
/// any early error return.
struct StartupGuard {
    runtime: RuntimePaths,
    helpers: Vec<Child>,
    vmm: Option<Child>,
    disarmed: bool,
}

impl StartupGuard {
    fn new(runtime: RuntimePaths) -> Self {
        Self {
            runtime,
            helpers: Vec::new(),
            vmm: None,
            disarmed: false,
        }
    }

    fn disarm(mut self) -> (Option<Child>, Vec<Child>, RuntimePaths) {
        self.disarmed = true;
        let vmm = self.vmm.take();
        let helpers = std::mem::take(&mut self.helpers);
        let runtime = self.runtime.clone();
        (vmm, helpers, runtime)
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if let Some(mut vmm) = self.vmm.take() {
            let _ = terminate_child(&mut vmm);
        }
        terminate_children(&mut self.helpers);
        cleanup_runtime_files(&self.runtime);
    }
}

/// Active supervisor owning a running VM, its helper processes, and its
/// exclusive lifecycle lock.
pub struct VmSupervisor {
    vm_name: String,
    runtime: RuntimePaths,
    vmm: Child,
    helpers: Vec<Child>,
    state: RuntimeState,
    _lock: VmLifecycleLock,
    cleaned_up: bool,
}

impl VmSupervisor {
    /// Spawn `virtiofsd` helpers, `passt` (if online), and `crucible-vmm`,
    /// wait for the VMM control socket to confirm startup, and persist
    /// runtime state files.
    ///
    /// Caller must hold [`VmLifecycleLock`] (acquired before preparing firmware
    /// or overlays) and pass it in so ownership lasts through teardown.
    pub fn spawn(
        config: &VmConfig,
        caps: &HostCapabilities,
        runtime: RuntimePaths,
        options: &LaunchOptions,
        ephemeral: bool,
        lock: VmLifecycleLock,
    ) -> Result<Self> {
        if is_vm_running(&runtime) {
            return Err(Error::VmState {
                name: config.name.clone(),
                message: "VM is already running".into(),
            });
        }

        fs::create_dir_all(runtime.dir()).map_err(|e| Error::io(runtime.dir(), e))?;

        let secure_boot = caps.resolve_secure_boot(config.secure_boot)?;
        let tpm = caps.resolve_tpm(config.tpm)?;
        let graphics_backend = if options.safe_2d {
            GraphicsBackend::Safe2d
        } else {
            caps.resolve_graphics(config.graphics)
        };

        let mut guard = StartupGuard::new(runtime.clone());
        let mut virtiofsd_ids = Vec::new();
        let mut passt_id = None;
        let mut swtpm_id = None;

        // 1. Spawn virtiofsd per shared folder.
        if !config.shared_folders.is_empty() {
            let vfs_bin = caps.virtiofsd.as_ref().ok_or_else(|| {
                Error::MissingCapability("virtiofsd not found (required for shared folders)".into())
            })?;

            for folder in &config.shared_folders {
                let sock = runtime.virtiofs_socket(&folder.tag);
                let _ = fs::remove_file(&sock);
                let args = build_virtiofsd_args(folder, &runtime);
                let child = spawn_with_pdeathsig(&vfs_bin.path, &args, Stdio::null())?;
                let id = ProcessIdentity::capture(child.id())?;
                guard.helpers.push(child);
                if let Some(last) = guard.helpers.last_mut() {
                    wait_for_path_or_exit(&sock, last, SOCKET_READY_TIMEOUT, None)?;
                }
                virtiofsd_ids.push(id);
            }
        }

        // 2. Spawn passt (`--vhost-user`) when networking is online.
        if config.network.online && caps.passt_vhost_user {
            let passt_bin = caps.passt.as_ref().ok_or_else(|| {
                Error::MissingCapability(
                    "passt not found (required for online networking; set network.online = false for offline)"
                        .into(),
                )
            })?;

            let sock = runtime.passt_socket();
            let _ = fs::remove_file(&sock);
            let _ = fs::remove_file(runtime.dir().join("passt.sock.repair"));
            let args = build_passt_args(config, &runtime);
            let passt_log_path = runtime.dir().join("passt.log");
            let mut passt_log = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&passt_log_path)
                .map_err(|e| Error::io(&passt_log_path, e))?;
            let passt_stderr = Stdio::from(
                passt_log
                    .try_clone()
                    .map_err(|e| Error::io(&passt_log_path, e))?,
            );
            let child = spawn_with_pdeathsig(&passt_bin.path, &args, passt_stderr)?;
            let id = ProcessIdentity::capture(child.id())?;
            guard.helpers.push(child);
            if let Some(last) = guard.helpers.last_mut() {
                wait_for_path_or_exit(&sock, last, SOCKET_READY_TIMEOUT, Some(&mut passt_log))?;
            }
            passt_id = Some(id);
        } else if config.network.online && !caps.passt_vhost_user {
            tracing::warn!(
                vm = %config.name,
                "host passt lacks --vhost-user support; booting crucible-vmm without networking"
            );
        }

        // 2b. Spawn swtpm when TPM 2.0 is active.
        if tpm {
            let swtpm_bin = caps.swtpm.as_ref().ok_or_else(|| {
                Error::MissingCapability("swtpm not found (required for TPM 2.0)".into())
            })?;
            let tpm_dir = options
                .tpm_state_dir
                .clone()
                .unwrap_or_else(|| runtime.ephemeral_tpm_dir());
            fs::create_dir_all(&tpm_dir).map_err(|e| Error::io(&tpm_dir, e))?;

            let sock = runtime.swtpm_socket();
            let _ = fs::remove_file(&sock);
            let args = build_swtpm_args(&tpm_dir, &runtime);
            let child = spawn_with_pdeathsig(&swtpm_bin.path, &args, Stdio::null())?;
            let id = ProcessIdentity::capture(child.id())?;
            guard.helpers.push(child);
            if let Some(last) = guard.helpers.last_mut() {
                wait_for_path_or_exit(&sock, last, SOCKET_READY_TIMEOUT, None)?;
            }
            swtpm_id = Some(id);
        }

        // 3. Spawn Crucible's native `crucible-vmm` (`vmm-worker`).
        // Persist stderr to `<state_dir>/vmm.log` so post-mortem debugging works even for
        // detached runs, while still reading it back on immediate startup failure.
        let vmm_log_path = runtime.dir().join("vmm.log");
        let mut stderr_file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&vmm_log_path)
            .map_err(|e| Error::io(&vmm_log_path, e))?;
        let stderr_stdio = Stdio::from(
            stderr_file
                .try_clone()
                .map_err(|e| Error::io(runtime.dir(), e))?,
        );

        let ovmf = caps.select_ovmf(secure_boot)?;
        // If the host only ships `OVMF_CODE.secboot.fd` (`-D SMM_REQUIRE=TRUE`),
        // SMM must be enabled even when `secure_boot = "off"`.
        let enable_smm = secure_boot || ovmf.secure_boot;
        let self_exe =
            std::env::current_exe().map_err(|e| Error::io(PathBuf::from("crucible"), e))?;
        let _ = fs::remove_file(runtime.display_socket());
        let _ = fs::remove_file(runtime.vmm_socket());
        let _ = fs::remove_file(runtime.cua_socket());

        if let Some(disk) = &options.effective_disk
            && crate::disk::is_qcow2_file(disk)
        {
            return Err(Error::Validation(format!(
                "disk '{}' is in qcow2 format; Crucible requires raw disk images",
                disk.display()
            )));
        }

        let mut args = vec![
            "vmm-worker".to_owned(),
            "--supervised".to_owned(),
            "--vm".to_owned(),
            config.name.clone(),
            "--vcpus".to_owned(),
            config.vcpus.to_string(),
            "--memory-mib".to_owned(),
            config.memory_mib.to_string(),
            "--ovmf-code".to_owned(),
            ovmf.code.display().to_string(),
            "--ovmf-vars".to_owned(),
            options.ovmf_vars.display().to_string(),
        ];
        if let Some(iso) = &config.iso {
            args.push("--iso".to_owned());
            args.push(iso.display().to_string());
        }
        if let Some(disk) = &options.effective_disk {
            args.push("--disk".to_owned());
            args.push(disk.display().to_string());
        }
        if enable_smm {
            args.push("--secure-boot".to_owned());
        }
        if tpm {
            args.push("--tpm-sock".to_owned());
            args.push(runtime.swtpm_socket().display().to_string());
        }
        if config.network.online && caps.passt_vhost_user {
            args.push("--passt-sock".to_owned());
            args.push(runtime.passt_socket().display().to_string());
        }
        for folder in &config.shared_folders {
            args.push("--share".to_owned());
            args.push(format!(
                "{}={}",
                folder.tag,
                runtime.virtiofs_socket(&folder.tag).display()
            ));
        }
        if options.headless {
            args.push("--headless".to_owned());
        }
        if std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/vhost-vsock")
            .is_ok()
        {
            args.push("--vsock-cid".to_owned());
            args.push(crate::guestd::derive_vsock_cid(&config.name).to_string());
        }
        if graphics_backend == GraphicsBackend::Safe2d {
            args.push("--safe-2d".to_owned());
        } else if graphics_backend == GraphicsBackend::Virgl {
            args.push("--virgl-only".to_owned());
        }

        let vmm_child = spawn_with_pdeathsig_env(
            &self_exe,
            &args,
            stderr_stdio,
            if std::env::var_os("RUST_LOG").is_none() {
                Some(("RUST_LOG", "crucible_vmm=info,crucible_core=info,warn"))
            } else {
                None
            },
        )?;
        let vmm_id = ProcessIdentity::capture(vmm_child.id())?;
        guard.vmm = Some(vmm_child);

        if let Some(ref mut vmm) = guard.vmm {
            wait_for_path_or_exit(
                &runtime.vmm_socket(),
                vmm,
                SOCKET_READY_TIMEOUT,
                Some(&mut stderr_file),
            )?;
        }
        // Perform structured capability handshake with the live VMM rather than trusting
        // only socket-path existence and optimistic host probe guesses.
        let handshake = match vmm_control_command(
            &runtime.vmm_socket(),
            "capabilities",
            SOCKET_READY_TIMEOUT,
        ) {
            Ok(raw) => serde_json::from_str::<VmmHandshake>(&raw).ok(),
            Err(_) => None,
        };
        let actual_graphics = handshake
            .as_ref()
            .map_or(graphics_backend, |h| h.graphics_backend);
        if let Some(h) = &handshake {
            for note in &h.degraded {
                tracing::warn!(vm = %config.name, degraded = %note, "VMM feature degraded during startup");
            }
        }
        let embedded_display = !options.headless;

        let state = RuntimeState {
            vm_name: config.name.clone(),
            vmm: vmm_id,
            passt: passt_id,
            swtpm: swtpm_id,
            virtiofsd: virtiofsd_ids,
            ephemeral,
            headless: options.headless,
            embedded_display,
            secure_boot,
            tpm,
            graphics_backend: actual_graphics,
            capabilities: handshake,
        };
        state.save(&runtime)?;

        let (vmm_opt, helpers, runtime) = guard.disarm();
        let vmm = vmm_opt.ok_or_else(|| Error::VmState {
            name: config.name.clone(),
            message: "internal error: missing VMM child after startup".into(),
        })?;

        tracing::info!(
            vm = %config.name,
            vmm_pid = state.vmm.pid,
            helpers = helpers.len(),
            "VM supervisor spawned"
        );

        Ok(Self {
            vm_name: config.name.clone(),
            runtime,
            vmm,
            helpers,
            state,
            _lock: lock,
            cleaned_up: false,
        })
    }

    /// Return the persisted runtime state metadata.
    pub fn state(&self) -> &RuntimeState {
        &self.state
    }

    /// Return the runtime paths for this VM.
    pub fn runtime_paths(&self) -> &RuntimePaths {
        &self.runtime
    }

    /// Wait for the VMM process to exit while continuously monitoring helper processes
    /// via `pidfd` + `poll` (0% idle CPU), then tear down all helpers and runtime files.
    pub fn wait(mut self) -> Result<ExitStatus> {
        let vmm_pidfd = open_pidfd(self.vmm.id()).ok();
        let mut helper_pidfds: Vec<(usize, Option<OwnedFd>)> = self
            .helpers
            .iter()
            .enumerate()
            .map(|(i, h)| (i, open_pidfd(h.id()).ok()))
            .collect();

        if let Some(ref vfd) = vmm_pidfd {
            loop {
                let mut pfds = Vec::with_capacity(1 + helper_pidfds.len());
                pfds.push(libc::pollfd {
                    fd: vfd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                let mut active_indices = Vec::new();
                for (idx, hfd) in &helper_pidfds {
                    if let Some(fd) = hfd {
                        pfds.push(libc::pollfd {
                            fd: fd.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        active_indices.push(*idx);
                    }
                }
                #[allow(
                    unsafe_code,
                    reason = "poll on valid pidfds for zero-CPU VMM and helper monitoring"
                )]
                // SAFETY: `pfds` points to a valid slice of `pollfd` structs for open pidfds.
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                if rc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                for (pfd_idx, &helper_idx) in active_indices.iter().enumerate() {
                    if (pfds[1 + pfd_idx].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR))
                        != 0
                    {
                        let pid = self.helpers[helper_idx].id();
                        let exit = self.helpers[helper_idx].try_wait().ok().flatten();
                        tracing::warn!(
                            vm = %self.vm_name,
                            helper_pid = pid,
                            exit_status = ?exit,
                            "VM helper process exited while VM is running"
                        );
                        helper_pidfds[helper_idx].1 = None;
                    }
                }
                if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    break;
                }
            }
        }

        let status = self
            .vmm
            .wait()
            .map_err(|e| Error::io(self.runtime.vmm_pid_file(), e))?;
        self.teardown();
        Ok(status)
    }

    /// Stop the VMM (`SIGTERM`, escalating to `SIGKILL` after timeout) and tear
    /// down all helper processes and runtime state files.
    pub fn stop(mut self, force: bool) -> Result<()> {
        if force {
            let _ = self.vmm.kill();
            let _ = self.vmm.wait();
        } else {
            terminate_child(&mut self.vmm)?;
        }
        self.teardown();
        Ok(())
    }

    fn teardown(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        let _ = terminate_child(&mut self.vmm);
        terminate_children(&mut self.helpers);
        cleanup_runtime_files(&self.runtime);
        tracing::debug!(vm = %self.vm_name, "VM supervisor cleaned up");
    }
}

impl Drop for VmSupervisor {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Send a single newline-delimited control command (`ping`, `powerdown`,
/// `reset`, `quit`) to a native `crucible-vmm` `vmm.sock` control socket.
pub fn vmm_control_command(sock: &Path, cmd: &str, timeout: Duration) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    writeln!(stream, "{cmd}")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    let n = reader.read_line(&mut resp)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "vmm control socket closed",
        ));
    }
    if let Some(message) = resp.trim().strip_prefix("err ") {
        return Err(std::io::Error::other(message.to_owned()));
    }
    Ok(resp.trim().to_owned())
}

/// Check whether a loaded [`RuntimeState`] corresponds to a live `crucible-vmm` process.
pub fn is_vm_state_alive(state: &RuntimeState, runtime: &RuntimePaths) -> bool {
    if state.vmm.is_alive() {
        return true;
    }
    runtime.vmm_socket().exists()
        && vmm_control_command(&runtime.vmm_socket(), "ping", Duration::from_secs(2)).is_ok()
}

/// Check whether a VM currently has a live `crucible-vmm` process matching its persisted
/// process identity.
pub fn is_vm_running(runtime: &RuntimePaths) -> bool {
    if let Ok(Some(state)) = RuntimeState::load(runtime) {
        return is_vm_state_alive(&state, runtime);
    }
    false
}

/// Stop an already-running VM cleanly (used by `crucible stop` from a separate
/// process).
pub fn stop_running_vm(runtime: &RuntimePaths, force: bool) -> Result<()> {
    let Some(state) = RuntimeState::load(runtime)? else {
        let _lock = VmLifecycleLock::try_acquire("vm", runtime)?;
        cleanup_runtime_files(runtime);
        return Ok(());
    };

    if let Some(pidfd) = open_verified_pidfd(&state.vmm) {
        if force {
            let _ = send_pidfd_signal(&pidfd, libc::SIGKILL);
            if !wait_pidfd_exit(&pidfd, Duration::from_secs(3)) {
                return Err(Error::Timeout(format!(
                    "VMM pid {} to exit after SIGKILL",
                    state.vmm.pid
                )));
            }
        } else {
            let acpi_sent = runtime.vmm_socket().exists()
                && vmm_control_command(&runtime.vmm_socket(), "powerdown", Duration::from_secs(2))
                    .is_ok();

            let exited = acpi_sent && wait_pidfd_exit(&pidfd, ACPI_SHUTDOWN_TIMEOUT);
            if !exited {
                let _ = send_pidfd_signal(&pidfd, libc::SIGTERM);
                if !wait_pidfd_exit(&pidfd, SIGTERM_EXIT_TIMEOUT) {
                    let _ = send_pidfd_signal(&pidfd, libc::SIGKILL);
                    if !wait_pidfd_exit(&pidfd, Duration::from_secs(3)) {
                        return Err(Error::Timeout(format!(
                            "VMM pid {} to exit after SIGKILL",
                            state.vmm.pid
                        )));
                    }
                }
            }
        }
    } else if runtime.vmm_socket().exists()
        && vmm_control_command(&runtime.vmm_socket(), "ping", Duration::from_secs(2)).is_ok()
    {
        // Cross-PID-namespace fallback for native `crucible-vmm` (e.g. separate `flatpak run`).
        if force {
            let _ = vmm_control_command(&runtime.vmm_socket(), "quit", Duration::from_secs(2));
        } else {
            let _ = vmm_control_command(&runtime.vmm_socket(), "powerdown", Duration::from_secs(2));
            let deadline = Instant::now() + ACPI_SHUTDOWN_TIMEOUT;
            while Instant::now() < deadline
                && vmm_control_command(&runtime.vmm_socket(), "ping", Duration::from_millis(500))
                    .is_ok()
            {
                crate::guest::wait_timerfd(Duration::from_millis(200));
            }
            if vmm_control_command(&runtime.vmm_socket(), "ping", Duration::from_millis(500))
                .is_ok()
            {
                let _ = vmm_control_command(&runtime.vmm_socket(), "quit", Duration::from_secs(2));
            }
        }
    }

    // A worker may exit before the supervisor finishes teardown. Never unlink
    // another process's sockets or manifest, even when a control call timed out.
    let deadline = Instant::now() + Duration::from_secs(5);
    let _lock = loop {
        match VmLifecycleLock::try_acquire(&state.vm_name, runtime) {
            Ok(lock) => break lock,
            Err(Error::VmState { .. }) if Instant::now() < deadline => {
                crate::guest::wait_timerfd(Duration::from_millis(50))
            }
            Err(err) => return Err(err),
        }
    };
    if is_vm_running(runtime) {
        return Err(Error::Timeout(format!(
            "{} is still running",
            state.vm_name
        )));
    }

    for helper in state.helpers() {
        stop_verified_process(&helper, Duration::from_secs(2));
    }

    cleanup_runtime_files(runtime);
    Ok(())
}

/// Clean up stale runtime state (sockets, PID files, orphaned helpers) if the VMM
/// is no longer alive.
///
/// Callers should hold [`VmLifecycleLock`] before calling this so an active
/// launch's files are never touched.
pub fn cleanup_stale_runtime(runtime: &RuntimePaths) -> Result<()> {
    if !runtime.dir().exists() {
        return Ok(());
    }
    if let Ok(Some(state)) = RuntimeState::load(runtime) {
        if is_vm_state_alive(&state, runtime) {
            return Ok(());
        }
        for helper in state.helpers() {
            stop_verified_process(&helper, Duration::from_secs(1));
        }
        cleanup_runtime_files(runtime);
    } else {
        cleanup_runtime_files(runtime);
    }
    Ok(())
}

/// Remove transient runtime sockets, PID/state manifests, disposable overlays,
/// and throwaway firmware copies (preserving `serial.log` and `vm.lock`).
pub fn cleanup_runtime_files(runtime: &RuntimePaths) {
    let dir = runtime.dir();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.ends_with(".sock")
                || name_str.ends_with(".sock.repair")
                || name_str == "vmm.pid"
                || name_str == "state.json"
                || name_str == "ovmf_vars.fd"
                || name_str == "ephemeral-overlay.img"
                || name_str == "ephemeral.json"
            {
                let _ = fs::remove_file(path);
            } else if (name_str == "tpm" || name_str == "checkpoints") && path.is_dir() {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

/// Spawn a child process configured with `PR_SET_PDEATHSIG(SIGTERM)` and an
/// immediate parent-PID verification so it cannot outlive its parent on crash
/// or `SIGKILL`.
pub fn spawn_with_pdeathsig(program: &Path, args: &[String], stderr: Stdio) -> Result<Child> {
    spawn_with_pdeathsig_env(program, args, stderr, None)
}

fn spawn_with_pdeathsig_env(
    program: &Path,
    args: &[String],
    stderr: Stdio,
    extra_env: Option<(&str, &str)>,
) -> Result<Child> {
    #[allow(
        unsafe_code,
        reason = "libc::getpid reads current PID to detect parent death race in pre_exec"
    )]
    // SAFETY: `getpid()` is always safe and returns the calling process's PID.
    let expected_ppid = unsafe { libc::getpid() };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    if let Some((k, v)) = extra_env {
        cmd.env(k, v);
    }
    let is_vmm_worker = args.first().is_some_and(|a| a == "vmm-worker");
    apply_nix_host_gl_env(&mut cmd, is_vmm_worker);

    #[allow(
        unsafe_code,
        reason = "pre_exec requires unsafe to call prctl(PR_SET_PDEATHSIG/PR_SET_NO_NEW_PRIVS), setrlimit(RLIMIT_CORE), and getppid() before exec"
    )]
    // SAFETY: `prctl`, `setrlimit`, and `getppid` are async-signal-safe and touch no heap allocations.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != expected_ppid {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "parent process exited before exec",
                ));
            }
            // Irrevocably prevent privilege escalation via setuid/file-cap binaries.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            // Disable core dumps so guest RAM / TPM secrets are never written to disk on crash.
            let zero_core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            let _ = libc::setrlimit(libc::RLIMIT_CORE, &zero_core);
            Ok(())
        });
    }

    cmd.spawn().map_err(|e| Error::CommandFailed {
        program: program.display().to_string(),
        message: e.to_string(),
    })
}

/// On non-NixOS Linux hosts (e.g. Fedora/Silverblue) running a Nix-installed
/// `vmm-worker`, Nix's Mesa looks for `/run/opengl-driver/lib/gbm` which does
/// not exist outside NixOS, causing `egl: gbm_create_device failed`. Point it
/// at the host's `/usr/lib64/{gbm,dri}` only when that exact mismatch applies.
fn apply_nix_host_gl_env(cmd: &mut Command, is_vmm_worker: bool) {
    if !is_vmm_worker
        || Path::new("/.flatpak-info").exists()
        || std::env::var_os("GBM_BACKENDS_PATH").is_some()
    {
        return;
    }
    // Outside Flatpak, `vmm-worker` may dynamically load `/nix/store/*virglrenderer-*`
    // when the host distro doesn't ship `/usr/lib64/libvirglrenderer.so.1`.
    if Path::new("/usr/lib64/libvirglrenderer.so.1").exists()
        || Path::new("/run/opengl-driver/lib/gbm").exists()
        || !Path::new("/usr/lib64/gbm").exists()
    {
        return;
    }
    cmd.env("GBM_BACKENDS_PATH", "/usr/lib64/gbm");
    if std::env::var_os("LIBGL_DRIVERS_PATH").is_none() && Path::new("/usr/lib64/dri").exists() {
        cmd.env("LIBGL_DRIVERS_PATH", "/usr/lib64/dri");
    }
}

/// Configure `cmd` to start in a new POSIX session (`setsid`) so a detached
/// supervisor process survives parent shell exit and terminal signals.
pub fn configure_detached_session(cmd: &mut Command) {
    #[allow(
        unsafe_code,
        reason = "pre_exec requires unsafe to call setsid() in the forked child before exec"
    )]
    // SAFETY: `setsid()` is async-signal-safe and touches no pointers or heap allocations.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Redirect `stdin`, `stdout`, and `stderr` of the current process to `/dev/null`.
///
/// Called by a detached supervisor immediately after reporting readiness so it
/// releases any parent pipes and never fails with `EPIPE`.
pub fn redirect_stdio_to_devnull() -> Result<()> {
    let devnull = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .map_err(|e| Error::io(PathBuf::from("/dev/null"), e))?;
    let null_fd = devnull.as_raw_fd();

    for target_fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        #[allow(
            unsafe_code,
            reason = "dup2 redirects standard file descriptors of a detached supervisor to /dev/null"
        )]
        // SAFETY: `null_fd` is a valid open file descriptor for `/dev/null` and
        // `target_fd` is one of the three standard POSIX descriptors (0, 1, 2).
        let rc = unsafe { libc::dup2(null_fd, target_fd) };
        if rc == -1 {
            return Err(Error::io(
                PathBuf::from("/dev/null"),
                io::Error::last_os_error(),
            ));
        }
    }
    Ok(())
}

/// Wait for `path` to appear in its parent directory using Linux `inotify` +
/// `pidfd_open` + `poll` (no sleeping/polling loops).
pub fn wait_for_path_or_exit(
    path: &Path,
    child: &mut Child,
    timeout: Duration,
    mut stderr_capture: Option<&mut File>,
) -> Result<()> {
    if path.exists() {
        return Ok(());
    }

    let parent = path
        .parent()
        .ok_or_else(|| Error::io(path, io::Error::other("socket path has no parent")))?;
    let inotify_fd = init_inotify_watch(parent)?;
    let pidfd = open_pidfd(child.id())?;
    let deadline = Instant::now() + timeout;

    if path.exists() {
        return Ok(());
    }

    loop {
        if let Some(status) = child.try_wait().map_err(|e| Error::io(path, e))? {
            let stderr_note = stderr_capture
                .as_deref_mut()
                .map(read_tempfile_text)
                .filter(|s| !s.is_empty())
                .map(|s| format!("; stderr: {s}"))
                .unwrap_or_default();
            return Err(Error::CommandFailed {
                program: format!("pid {}", child.id()),
                message: format!(
                    "exited prematurely with {status} before creating {}{stderr_note}",
                    path.display()
                ),
            });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Timeout(format!(
                "socket {} to be created",
                path.display()
            )));
        }

        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut fds = [
            libc::pollfd {
                fd: inotify_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let ready = poll_fds(&mut fds, timeout_ms)?;
        if ready == 0 {
            return Err(Error::Timeout(format!(
                "socket {} to be created",
                path.display()
            )));
        }

        if fds[0].revents & libc::POLLIN != 0 {
            drain_fd(inotify_fd.as_raw_fd());
        }

        if path.exists() {
            return Ok(());
        }
    }
}

/// Check if a numeric PID is currently alive (and not a zombie).
pub fn is_pid_alive(pid: u32) -> bool {
    read_proc_state_and_start(pid).is_some_and(|(state, _)| state != 'Z')
}

fn read_proc_start_time(pid: u32) -> Option<u64> {
    read_proc_state_and_start(pid).map(|(_, start)| start)
}

fn read_proc_state_and_start(pid: u32) -> Option<(char, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    // Field 3 (index 0 after comm): state; field 22 (index 19 after comm): starttime.
    let state = fields.next()?.chars().next()?;
    let start_ticks: u64 = fields.nth(18)?.parse().ok()?;
    Some((state, start_ticks))
}

fn verify_proc_identity(id: &ProcessIdentity) -> bool {
    read_proc_state_and_start(id.pid)
        .is_some_and(|(state, start)| state != 'Z' && start == id.start_time_ticks)
}

/// Open a `pidfd` for `id` and verify its `/proc/<pid>/stat` start time matches
/// AFTER opening the `pidfd` so the descriptor is guaranteed to reference the
/// exact process we spawned (immune to PID reuse).
fn open_verified_pidfd(id: &ProcessIdentity) -> Option<OwnedFd> {
    let pidfd = open_pidfd(id.pid).ok()?;
    if !verify_proc_identity(id) {
        return None;
    }
    Some(pidfd)
}

fn send_pidfd_signal(pidfd: &OwnedFd, sig: i32) -> io::Result<()> {
    #[allow(
        unsafe_code,
        reason = "Linux SYS_pidfd_send_signal sends a signal safely via verified pidfd"
    )]
    // SAFETY: `pidfd` is a valid open pidfd; NULL siginfo and 0 flags are defined by Linux ABI.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_pidfd_exit(pidfd: &OwnedFd, timeout: Duration) -> bool {
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let mut fds = [libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    matches!(poll_fds(&mut fds, timeout_ms), Ok(n) if n > 0)
}

fn stop_verified_process(id: &ProcessIdentity, grace: Duration) {
    let Some(pidfd) = open_verified_pidfd(id) else {
        return;
    };
    let _ = send_pidfd_signal(&pidfd, libc::SIGTERM);
    if !wait_pidfd_exit(&pidfd, grace) {
        let _ = send_pidfd_signal(&pidfd, libc::SIGKILL);
        let _ = wait_pidfd_exit(&pidfd, Duration::from_secs(2));
    }
}

fn terminate_child(child: &mut Child) -> Result<()> {
    if child
        .try_wait()
        .map_err(|e| Error::io(PathBuf::from("/proc"), e))?
        .is_some()
    {
        return Ok(());
    }
    if let Ok(pidfd) = open_pidfd(child.id()) {
        let _ = send_pidfd_signal(&pidfd, libc::SIGTERM);
        if !wait_pidfd_exit(&pidfd, SIGTERM_EXIT_TIMEOUT) {
            let _ = send_pidfd_signal(&pidfd, libc::SIGKILL);
        }
    } else {
        let _ = child.kill();
    }
    let _ = child.wait();
    Ok(())
}

fn terminate_children(children: &mut [Child]) {
    for child in children.iter_mut() {
        let _ = terminate_child(child);
    }
}

fn read_tempfile_text(file: &mut File) -> String {
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = String::new();
    let _ = file.read_to_string(&mut buf);
    buf.trim().to_owned()
}

fn open_pidfd(pid: u32) -> Result<OwnedFd> {
    #[allow(
        unsafe_code,
        reason = "Linux SYS_pidfd_open syscall has no std wrapper"
    )]
    // SAFETY: `SYS_pidfd_open(pid, 0)` returns a new file descriptor or -1 on error.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        return Err(Error::io(
            PathBuf::from(format!("/proc/{pid}")),
            io::Error::last_os_error(),
        ));
    }
    #[allow(
        unsafe_code,
        reason = "wrap newly returned pidfd in OwnedFd for RAII close"
    )]
    // SAFETY: `fd` was just returned by `pidfd_open` and is uniquely owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn init_inotify_watch(dir: &Path) -> Result<OwnedFd> {
    #[allow(
        unsafe_code,
        reason = "Linux inotify_init1 syscall for event-driven socket readiness"
    )]
    // SAFETY: `inotify_init1` returns a new file descriptor or -1 on error.
    let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw_fd < 0 {
        return Err(Error::io(dir, io::Error::last_os_error()));
    }
    #[allow(
        unsafe_code,
        reason = "wrap newly created inotify fd in OwnedFd for RAII close"
    )]
    // SAFETY: `raw_fd` is valid and uniquely owned.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut c_path = dir.as_os_str().as_bytes().to_vec();
    c_path.push(0);

    #[allow(
        unsafe_code,
        reason = "inotify_add_watch registers directory creation events"
    )]
    // SAFETY: `c_path` is NUL-terminated and valid for the duration of the call.
    let wd = unsafe {
        libc::inotify_add_watch(
            owned.as_raw_fd(),
            c_path.as_ptr().cast(),
            libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ATTRIB,
        )
    };
    if wd < 0 {
        return Err(Error::io(dir, io::Error::last_os_error()));
    }
    Ok(owned)
}

fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: i32) -> Result<i32> {
    loop {
        #[allow(
            unsafe_code,
            reason = "libc::poll waits on file descriptors without busy-polling"
        )]
        // SAFETY: `fds` slice pointer and length are valid for the duration of `poll`.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Error::io(PathBuf::from("poll"), err));
        }
        return Ok(rc);
    }
}

fn drain_fd(fd: i32) {
    let mut buf = [0u8; 4096];
    loop {
        #[allow(unsafe_code, reason = "drain non-blocking inotify fd")]
        // SAFETY: `buf` is a valid stack buffer of 4096 bytes.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::StorageLayout;

    #[test]
    fn rejected_control_commands_are_not_successes() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vmm.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut line = [0; 6];
            client.read_exact(&mut line).unwrap();
            assert_eq!(&line, b"pause\n");
            client.write_all(b"err pause failed\n").unwrap();
        });
        let error = vmm_control_command(&path, "pause", Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.to_string(), "pause failed");
        server.join().unwrap();
    }

    #[test]
    fn wait_for_path_detects_helper_socket_creation_without_polling() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("helper.sock");
        let cmd_str = format!("touch '{}'; exec sleep 30", marker.display());
        let mut child =
            spawn_with_pdeathsig(Path::new("/bin/sh"), &["-c".into(), cmd_str], Stdio::null())
                .unwrap();

        wait_for_path_or_exit(&marker, &mut child, Duration::from_secs(3), None).unwrap();
        assert!(marker.exists());

        let id = ProcessIdentity::capture(child.id()).unwrap();
        assert!(id.is_alive());
        terminate_child(&mut child).unwrap();
        assert!(!id.is_alive());
    }

    #[test]
    fn stop_and_stale_cleanup_verify_identity_and_remove_pid_files() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("demo").unwrap();

        let mut vmm_fake = spawn_with_pdeathsig(
            Path::new("/bin/sh"),
            &["-c".into(), "exec sleep 30".into()],
            Stdio::null(),
        )
        .unwrap();
        let mut helper_fake = spawn_with_pdeathsig(
            Path::new("/bin/sh"),
            &["-c".into(), "exec sleep 30".into()],
            Stdio::null(),
        )
        .unwrap();

        let vmm_id = ProcessIdentity::capture(vmm_fake.id()).unwrap();
        let helper_id = ProcessIdentity::capture(helper_fake.id()).unwrap();

        let state = RuntimeState {
            vm_name: "demo".into(),
            vmm: vmm_id,
            passt: Some(helper_id),
            swtpm: None,
            virtiofsd: Vec::new(),
            ephemeral: false,
            headless: true,
            embedded_display: false,
            secure_boot: false,
            tpm: false,
            graphics_backend: GraphicsBackend::Safe2d,
            capabilities: None,
        };
        state.save(&rt).unwrap();
        fs::write(rt.vmm_socket(), b"").unwrap();
        fs::write(rt.passt_socket(), b"").unwrap();

        assert!(is_vm_running(&rt));
        stop_running_vm(&rt, true).unwrap();

        let _ = vmm_fake.wait();
        let _ = helper_fake.wait();

        assert!(!vmm_id.is_alive());
        assert!(!helper_id.is_alive());
        assert!(!rt.vmm_pid_file().exists());
        assert!(!rt.state_file().exists());
        assert!(!rt.vmm_socket().exists());
        assert!(!rt.passt_socket().exists());
    }

    #[test]
    fn lifecycle_lock_blocks_concurrent_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("locked").unwrap();

        let _lock1 = VmLifecycleLock::try_acquire("locked", &rt).unwrap();
        let err = VmLifecycleLock::try_acquire("locked", &rt).err().unwrap();
        assert!(matches!(err, Error::VmState { .. }));
    }
}
