//! Process supervision for QEMU, `virtiofsd`, and `passt`.
//!
//! Helper processes are tied to the supervisor lifecycle via
//! `PR_SET_PDEATHSIG(SIGTERM)` and monitored using Linux `pidfd_open` +
//! `inotify` + `poll` — zero polling sleeps.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::VmConfig;
use crate::error::{Error, Result};
use crate::paths::RuntimePaths;
use crate::probe::{GraphicsBackend, HostCapabilities};
use crate::qemu::{LaunchOptions, build_passt_args, build_qemu_command, build_virtiofsd_args};

/// Timeout waiting for a helper (`passt`, `virtiofsd`) to create its Unix socket.
const HELPER_SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// Graceful stop timeout before escalating to `SIGKILL`.
const GRACEFUL_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Persisted runtime state written to `~/.local/state/crucible/<name>/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeState {
    /// VM name.
    pub vm_name: String,
    /// Main QEMU process PID.
    pub qemu_pid: u32,
    /// `passt` helper PID, if networking is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passt_pid: Option<u32>,
    /// `virtiofsd` helper PIDs, one per shared folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtiofsd_pids: Vec<u32>,
    /// Whether this run is ephemeral / throwaway.
    pub ephemeral: bool,
    /// Whether this run is headless (`-display none`).
    pub headless: bool,
    /// Graphics backend selected for this launch.
    pub graphics_backend: GraphicsBackend,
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

    /// Save runtime state to `state.json` and `qemu.pid`.
    pub fn save(&self, runtime: &RuntimePaths) -> Result<()> {
        fs::create_dir_all(runtime.dir()).map_err(|e| Error::io(runtime.dir(), e))?;
        let pid_path = runtime.qemu_pid_file();
        fs::write(&pid_path, format!("{}\n", self.qemu_pid))
            .map_err(|e| Error::io(&pid_path, e))?;
        let state_path = runtime.state_file();
        let json = serde_json::to_string_pretty(self).map_err(|e| Error::Protocol {
            protocol: "state",
            message: e.to_string(),
        })?;
        fs::write(&state_path, json).map_err(|e| Error::io(&state_path, e))?;
        Ok(())
    }

    /// Return all helper PIDs (`passt` + `virtiofsd`).
    pub fn helper_pids(&self) -> Vec<u32> {
        let mut pids = self.virtiofsd_pids.clone();
        if let Some(p) = self.passt_pid {
            pids.push(p);
        }
        pids
    }
}

/// Active supervisor owning a running VM and its helper processes.
pub struct VmSupervisor {
    vm_name: String,
    runtime: RuntimePaths,
    qemu: Child,
    helpers: Vec<Child>,
    state: RuntimeState,
    cleaned_up: bool,
}

impl VmSupervisor {
    /// Spawn `virtiofsd` helpers, `passt` (if online), and `qemu-system-x86_64`,
    /// writing runtime state files to `runtime`.
    pub fn spawn(
        config: &VmConfig,
        caps: &HostCapabilities,
        runtime: RuntimePaths,
        options: &LaunchOptions,
        ephemeral: bool,
    ) -> Result<Self> {
        // Reclaim any stale files left behind by an earlier crash.
        cleanup_stale_runtime(&runtime)?;
        if is_vm_running(&runtime) {
            return Err(Error::VmState {
                name: config.name.clone(),
                message: "VM is already running".into(),
            });
        }

        fs::create_dir_all(runtime.dir()).map_err(|e| Error::io(runtime.dir(), e))?;

        let qemu_spec = build_qemu_command(config, caps, &runtime, options)?;

        let mut helpers = Vec::new();
        let mut virtiofsd_pids = Vec::new();
        let mut passt_pid = None;

        // 1. Spawn virtiofsd per shared folder.
        if !config.shared_folders.is_empty() {
            let vfs_bin = caps.virtiofsd.as_ref().ok_or_else(|| {
                Error::MissingCapability("virtiofsd not found (required for shared folders)".into())
            })?;

            for folder in &config.shared_folders {
                let sock = runtime.virtiofs_socket(&folder.tag);
                let _ = fs::remove_file(&sock);
                let args = build_virtiofsd_args(folder, &runtime);
                let mut child = spawn_with_pdeathsig(&vfs_bin.path, &args)?;
                if let Err(err) = wait_for_path_or_exit(&sock, &mut child, HELPER_SOCKET_TIMEOUT) {
                    terminate_children(&mut helpers);
                    let _ = terminate_child(&mut child);
                    cleanup_runtime_files(&runtime);
                    return Err(err);
                }
                virtiofsd_pids.push(child.id());
                helpers.push(child);
            }
        }

        // 2. Spawn passt when networking is online.
        if config.network.online {
            let passt_bin = caps.passt.as_ref().ok_or_else(|| {
                Error::MissingCapability(
                    "passt not found (required for online networking; set network.online = false for offline)"
                        .into(),
                )
            })?;

            let sock = runtime.passt_socket();
            let _ = fs::remove_file(&sock);
            let args = build_passt_args(config, &runtime);
            let mut child = spawn_with_pdeathsig(&passt_bin.path, &args)?;
            if let Err(err) = wait_for_path_or_exit(&sock, &mut child, HELPER_SOCKET_TIMEOUT) {
                terminate_children(&mut helpers);
                let _ = terminate_child(&mut child);
                cleanup_runtime_files(&runtime);
                return Err(err);
            }
            passt_pid = Some(child.id());
            helpers.push(child);
        }

        // 3. Spawn QEMU.
        let qemu = match spawn_with_pdeathsig(&qemu_spec.program, &qemu_spec.args) {
            Ok(child) => child,
            Err(err) => {
                terminate_children(&mut helpers);
                cleanup_runtime_files(&runtime);
                return Err(err);
            }
        };

        let state = RuntimeState {
            vm_name: config.name.clone(),
            qemu_pid: qemu.id(),
            passt_pid,
            virtiofsd_pids,
            ephemeral,
            headless: options.headless,
            graphics_backend: qemu_spec.graphics_backend,
        };
        state.save(&runtime)?;

        tracing::info!(
            vm = %config.name,
            qemu_pid = state.qemu_pid,
            helpers = helpers.len(),
            "VM supervisor spawned"
        );

        Ok(Self {
            vm_name: config.name.clone(),
            runtime,
            qemu,
            helpers,
            state,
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

    /// Wait for the QEMU process to exit, then tear down all helper processes
    /// and clean up runtime state files.
    pub fn wait(mut self) -> Result<ExitStatus> {
        let status = self
            .qemu
            .wait()
            .map_err(|e| Error::io(self.runtime.qemu_pid_file(), e))?;
        self.teardown();
        Ok(status)
    }

    /// Stop QEMU (`SIGTERM`, escalating to `SIGKILL` after timeout) and tear down
    /// all helper processes and runtime state files.
    pub fn stop(mut self, force: bool) -> Result<()> {
        if force {
            let _ = self.qemu.kill();
            let _ = self.qemu.wait();
        } else {
            terminate_child(&mut self.qemu)?;
        }
        self.teardown();
        Ok(())
    }

    fn teardown(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        let _ = terminate_child(&mut self.qemu);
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

/// Check whether a VM currently has a live QEMU process according to its runtime state.
pub fn is_vm_running(runtime: &RuntimePaths) -> bool {
    if let Ok(Some(state)) = RuntimeState::load(runtime) {
        return is_pid_alive(state.qemu_pid);
    }
    if let Ok(raw) = fs::read_to_string(runtime.qemu_pid_file())
        && let Ok(pid) = raw.trim().parse::<u32>()
    {
        return is_pid_alive(pid);
    }
    false
}

/// Stop an already-running VM by PID (used by `crucible stop` from a separate process).
pub fn stop_running_vm(runtime: &RuntimePaths, force: bool) -> Result<()> {
    let Some(state) = RuntimeState::load(runtime)? else {
        cleanup_runtime_files(runtime);
        return Ok(());
    };

    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    if is_pid_alive(state.qemu_pid) {
        send_signal(state.qemu_pid, sig);
        if !force && !wait_pid_exit(state.qemu_pid, GRACEFUL_EXIT_TIMEOUT) {
            send_signal(state.qemu_pid, libc::SIGKILL);
            let _ = wait_pid_exit(state.qemu_pid, Duration::from_secs(2));
        }
    }

    for helper_pid in state.helper_pids() {
        if is_pid_alive(helper_pid) {
            send_signal(helper_pid, libc::SIGTERM);
            if !wait_pid_exit(helper_pid, Duration::from_secs(2)) {
                send_signal(helper_pid, libc::SIGKILL);
            }
        }
    }

    cleanup_runtime_files(runtime);
    Ok(())
}

/// Clean up stale runtime state (sockets, PID files, orphaned helpers) if QEMU
/// is no longer alive.
pub fn cleanup_stale_runtime(runtime: &RuntimePaths) -> Result<()> {
    if !runtime.dir().exists() {
        return Ok(());
    }
    if let Ok(Some(state)) = RuntimeState::load(runtime) {
        if is_pid_alive(state.qemu_pid) {
            return Ok(());
        }
        for helper_pid in state.helper_pids() {
            if is_pid_alive(helper_pid) {
                send_signal(helper_pid, libc::SIGTERM);
                if !wait_pid_exit(helper_pid, Duration::from_secs(1)) {
                    send_signal(helper_pid, libc::SIGKILL);
                }
            }
        }
        cleanup_runtime_files(runtime);
    } else if !is_vm_running(runtime) {
        cleanup_runtime_files(runtime);
    }
    Ok(())
}

/// Remove runtime sockets and PID/state files (preserving `serial.log` if desired,
/// or removing transient sockets/PIDs).
pub fn cleanup_runtime_files(runtime: &RuntimePaths) {
    let dir = runtime.dir();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.ends_with(".sock")
                || name_str == "qemu.pid"
                || name_str == "state.json"
                || name_str == "ovmf_vars.fd"
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Spawn a child process configured with `PR_SET_PDEATHSIG(SIGTERM)` so it
/// cannot outlive its parent on crash or `SIGKILL`.
pub fn spawn_with_pdeathsig(program: &Path, args: &[String]) -> Result<Child> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[allow(
        unsafe_code,
        reason = "pre_exec requires unsafe to call prctl(PR_SET_PDEATHSIG) in the forked child before exec"
    )]
    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is async-signal-safe and takes no
    // pointers or heap allocations; calling it in `pre_exec` binds the child's
    // lifetime to its parent process.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn().map_err(|e| Error::CommandFailed {
        program: program.display().to_string(),
        message: e.to_string(),
    })
}

/// Wait for `path` to appear in its parent directory using Linux `inotify` +
/// `pidfd_open` + `poll` (no sleeping/polling loops).
pub fn wait_for_path_or_exit(path: &Path, child: &mut Child, timeout: Duration) -> Result<()> {
    if path.exists() {
        return Ok(());
    }

    let parent = path
        .parent()
        .ok_or_else(|| Error::io(path, io::Error::other("socket path has no parent")))?;
    let inotify_fd = init_inotify_watch(parent)?;
    let pidfd = open_pidfd(child.id())?;
    let deadline = Instant::now() + timeout;

    // Re-check after arming the watch to close the race window.
    if path.exists() {
        return Ok(());
    }

    loop {
        if let Some(status) = child.try_wait().map_err(|e| Error::io(path, e))? {
            return Err(Error::CommandFailed {
                program: format!("pid {}", child.id()),
                message: format!(
                    "exited prematurely with {status} before creating {}",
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

/// Check if a process ID is currently alive (and not a zombie).
pub fn is_pid_alive(pid: u32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 0 {
        return false;
    }

    #[allow(
        unsafe_code,
        reason = "kill(pid, 0) checks process existence without sending a signal"
    )]
    // SAFETY: `kill(pid, 0)` performs only an existence/permission check.
    let rc = unsafe { libc::kill(pid_i32, 0) };
    if rc != 0 {
        return false;
    }

    // Check `/proc/<pid>/stat` so zombies aren't treated as live processes.
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some(after_comm) = stat.rsplit_once(')')
        && after_comm.1.trim_start().starts_with('Z')
    {
        return false;
    }

    true
}

/// Send a POSIX signal to `pid`.
fn send_signal(pid: u32, sig: i32) {
    if let Ok(pid_i32) = i32::try_from(pid)
        && pid_i32 > 0
    {
        #[allow(
            unsafe_code,
            reason = "libc::kill sends termination signals to supervised child processes"
        )]
        // SAFETY: `pid_i32 > 0` targets a specific child PID; `sig` is a valid signal constant.
        let _ = unsafe { libc::kill(pid_i32, sig) };
    }
}

/// Wait for an arbitrary PID to exit using `pidfd_open` + `poll` (zero sleep).
pub fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
    let Ok(pidfd) = open_pidfd(pid) else {
        return !is_pid_alive(pid);
    };
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let mut fds = [libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    match poll_fds(&mut fds, timeout_ms) {
        Ok(n) => n > 0,
        Err(_) => !is_pid_alive(pid),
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
    send_signal(child.id(), libc::SIGTERM);
    if !wait_pid_exit(child.id(), GRACEFUL_EXIT_TIMEOUT) {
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
    fn wait_for_path_detects_helper_socket_creation_without_polling() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("helper.sock");
        let cmd_str = format!("touch '{}'; exec sleep 30", marker.display());
        let mut child =
            spawn_with_pdeathsig(Path::new("/bin/sh"), &["-c".into(), cmd_str]).unwrap();

        wait_for_path_or_exit(&marker, &mut child, Duration::from_secs(3)).unwrap();
        assert!(marker.exists());

        let pid = child.id();
        assert!(is_pid_alive(pid));
        terminate_child(&mut child).unwrap();
        assert!(!is_pid_alive(pid));
    }

    #[test]
    fn stop_and_stale_cleanup_remove_helpers_and_pid_files() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("demo").unwrap();

        let mut qemu_fake =
            spawn_with_pdeathsig(Path::new("/bin/sh"), &["-c".into(), "exec sleep 30".into()])
                .unwrap();
        let mut helper_fake =
            spawn_with_pdeathsig(Path::new("/bin/sh"), &["-c".into(), "exec sleep 30".into()])
                .unwrap();

        let state = RuntimeState {
            vm_name: "demo".into(),
            qemu_pid: qemu_fake.id(),
            passt_pid: Some(helper_fake.id()),
            virtiofsd_pids: Vec::new(),
            ephemeral: false,
            headless: true,
            graphics_backend: GraphicsBackend::Safe2d,
        };
        state.save(&rt).unwrap();
        fs::write(rt.qmp_socket(), b"").unwrap();
        fs::write(rt.passt_socket(), b"").unwrap();

        assert!(is_vm_running(&rt));
        stop_running_vm(&rt, true).unwrap();

        // Reap our test child handles so they aren't zombies.
        let _ = qemu_fake.wait();
        let _ = helper_fake.wait();

        assert!(!is_pid_alive(state.qemu_pid));
        assert!(!is_pid_alive(state.passt_pid.unwrap()));
        assert!(!rt.qemu_pid_file().exists());
        assert!(!rt.state_file().exists());
        assert!(!rt.qmp_socket().exists());
        assert!(!rt.passt_socket().exists());
    }
}
