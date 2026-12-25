//! Agent-first CLI subcommands, JSON output formatting, and predictable exit codes.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode, Stdio};

use clap::{Parser, Subcommand, ValueEnum};
use crucible_core::{
    CreationMode, DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, Error, FeatureMode, GraphicsMode,
    HostCapabilities, LaunchOptions, PortForward, PortProtocol, QmpClient, RuntimePaths,
    RuntimeState, SharedFolder, StorageLayout, VmConfig, VmLifecycleLock, VmPaths, VmStatus,
    VmSupervisor, cleanup_runtime_files, cleanup_stale_runtime, configure_detached_session,
    create_vm, delete_vm, exec_in_guest, follow_serial, follow_serial_chunks, is_vm_running,
    prepare_ovmf_vars, query_vm_status, read_serial_log, recreate_ephemeral_overlay,
    redirect_stdio_to_devnull, stop_running_vm, verify_ephemeral_overlay,
};
use serde::Serialize;

/// Predictable CLI exit codes documented in `SKILL.md`.
pub mod exit_code {
    /// Success.
    pub const OK: u8 = 0;
    /// General runtime or I/O error.
    pub const GENERAL: u8 = 1;
    /// Invalid arguments or configuration validation/parse error.
    pub const INVALID: u8 = 2;
    /// Requested VM or required host capability not found.
    pub const NOT_FOUND: u8 = 3;
    /// VM state conflict (e.g. already running, not running, or stale overlay).
    pub const STATE: u8 = 4;
}

/// Map a `crucible_core::Error` to a predictable process exit code.
pub fn error_to_exit_code(err: &Error) -> u8 {
    match err {
        Error::InvalidVmName { .. } | Error::Validation(_) | Error::TomlParse { .. } => {
            exit_code::INVALID
        }
        Error::VmNotFound(_) | Error::MissingCapability(_) => exit_code::NOT_FOUND,
        Error::VmState { .. } | Error::VmAlreadyExists(_) | Error::StaleOverlay { .. } => {
            exit_code::STATE
        }
        _ => exit_code::GENERAL,
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "crucible",
    version,
    about = "Fast, lightweight, Wayland-native Linux VM manager and agent-first CLI"
)]
pub struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliGraphicsMode {
    Auto,
    Venus,
    NativeContext,
    Virgl,
    #[value(name = "2d")]
    Safe2d,
}

impl From<CliGraphicsMode> for GraphicsMode {
    fn from(value: CliGraphicsMode) -> Self {
        match value {
            CliGraphicsMode::Auto => Self::Auto,
            CliGraphicsMode::Venus => Self::Venus,
            CliGraphicsMode::NativeContext => Self::NativeContext,
            CliGraphicsMode::Virgl => Self::Virgl,
            CliGraphicsMode::Safe2d => Self::Safe2d,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliFeatureMode {
    Auto,
    On,
    Off,
}

impl From<CliFeatureMode> for FeatureMode {
    fn from(value: CliFeatureMode) -> Self {
        match value {
            CliFeatureMode::Auto => Self::Auto,
            CliFeatureMode::On => Self::Enabled,
            CliFeatureMode::Off => Self::Disabled,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show Crucible environment and host virtualization capabilities.
    Doctor,

    /// List all configured VMs and their live state.
    List,

    /// Create a new VM configuration and (when installing from ISO) sparse qcow2 disk.
    Create {
        /// Unique VM name.
        name: String,
        /// ISO image path (required for install-from-iso and --live modes).
        #[arg(long)]
        iso: Option<PathBuf>,
        /// Existing disk image path (.img or .qcow2) for boot-disk-image mode.
        #[arg(long)]
        disk: Option<PathBuf>,
        /// Boot as a throwaway live ISO with no persistent disk.
        #[arg(long)]
        live: bool,
        /// Sparse disk size in GiB (for install-from-iso mode).
        #[arg(long, default_value_t = 32)]
        size_gib: u64,
        /// Number of vCPUs.
        #[arg(long, default_value_t = DEFAULT_VCPUS)]
        vcpus: u32,
        /// Guest RAM in MiB.
        #[arg(long, default_value_t = DEFAULT_MEMORY_MIB)]
        memory_mib: u64,
        /// Graphics acceleration mode.
        #[arg(long, value_enum, default_value_t = CliGraphicsMode::Auto)]
        graphics: CliGraphicsMode,
        /// UEFI Secure Boot policy (`auto`, `on`, `off`).
        #[arg(long, value_enum, default_value_t = CliFeatureMode::Auto)]
        secure_boot: CliFeatureMode,
        /// Emulated TPM 2.0 policy (`auto`, `on`, `off`).
        #[arg(long, value_enum, default_value_t = CliFeatureMode::Auto)]
        tpm: CliFeatureMode,
        /// Disable networking (`passt`).
        #[arg(long)]
        offline: bool,
        /// Port forward in `host:guest` or `host:guest/udp` format (repeatable).
        #[arg(long = "port")]
        ports: Vec<String>,
        /// Shared folder in `host_path:tag` or `host_path:tag:ro` format (repeatable).
        #[arg(long = "share")]
        shares: Vec<String>,
    },

    /// Remove a VM's persistent data and runtime state.
    Rm {
        /// VM name.
        vm: String,
        /// Stop the VM first if it is currently running.
        #[arg(long)]
        force: bool,
    },

    /// Boot a named VM or a direct disk/ISO image path.
    Run {
        /// Named VM or path to an `.iso`, `.img`, or `.qcow2` file.
        target: String,
        /// Boot via a separate disposable qcow2 overlay (leaves persistent overlay untouched).
        #[arg(long)]
        ephemeral: bool,
        /// Run without a graphical window (`-display none`, `virtio-vga`).
        #[arg(long)]
        headless: bool,
        /// Use QEMU's peer-to-peer D-Bus display (`-display dbus,p2p=on`) for Crucible's embedded zero-copy viewport.
        #[arg(long)]
        embedded: bool,
        /// Force safe 2D graphics (`virtio-vga`), bypassing 3D acceleration.
        #[arg(long)]
        safe_2d: bool,
        /// Detach into a background supervisor session once QEMU is ready.
        #[arg(short, long)]
        detach: bool,
        /// Internal flag used by `--detach` to run as the detached supervisor child.
        #[arg(long, hide = true)]
        detached_supervisor: bool,
    },

    /// Stop a running VM (graceful ACPI shutdown by default, or --force kill).
    Stop {
        /// VM name.
        vm: String,
        /// Force-kill QEMU and helper processes immediately.
        #[arg(long)]
        force: bool,
    },

    /// Show honest live status for a VM (state, display_size, guest_agent, serial_ready).
    Status {
        /// VM name.
        vm: String,
    },

    /// Read or follow a VM's serial console output.
    Console {
        /// VM name.
        vm: String,
        /// Print only the last N lines of the serial log.
        #[arg(long)]
        tail: Option<usize>,
        /// Stream live output from `serial.sock` (NDJSON when `--json` is set).
        #[arg(long)]
        follow: bool,
    },

    /// Capture a PNG screenshot of a running VM with exact pixel dimensions.
    Screenshot {
        /// VM name.
        vm: String,
        /// Output PNG file path (defaults to `<state_dir>/<vm>/screenshot.png`).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Execute a command inside a running VM (vsock guestd first, QGA, then SSH-over-passt).
    Exec {
        /// VM name.
        vm: String,
        /// SSH username used if falling back to SSH-over-passt.
        #[arg(long)]
        user: Option<String>,
        /// Command and arguments to run inside the guest.
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },

    /// Save a sub-50ms CoW memory + disk checkpoint of a running VM.
    Checkpoint {
        /// VM name.
        vm: String,
        /// Checkpoint name (alphanumeric, '-', '_').
        name: String,
    },

    /// Rewind a running VM back to a named CoW checkpoint (<50 ms).
    Rewind {
        /// VM name.
        vm: String,
        /// Checkpoint name to restore.
        name: String,
    },

    /// List or delete active CoW checkpoints for a running VM.
    Checkpoints {
        /// VM name.
        vm: String,
        /// Delete the named checkpoint instead of listing.
        #[arg(long)]
        delete: Option<String>,
    },

    /// Native Skydive Computer-Use (CUA) actions, perception, and guestd RPC.
    Cua {
        /// VM name.
        vm: String,
        #[command(subcommand)]
        action: CuaSubcommand,
    },

    /// Run Crucible's native Rust KVM VMM worker for a VM (UEFI + VirtIO + display.sock).
    VmmWorker {
        /// VM name (used for runtime sockets, NVRAM, and MAC derivation).
        #[arg(long)]
        vm: String,
        /// Bootable ISO image attached as VirtIO-SCSI CD-ROM.
        #[arg(long)]
        iso: Option<PathBuf>,
        /// Primary disk image attached as VirtIO-Blk.
        #[arg(long)]
        disk: Option<PathBuf>,
        /// Number of vCPUs.
        #[arg(long, default_value_t = DEFAULT_VCPUS)]
        vcpus: u32,
        /// Guest RAM in MiB.
        #[arg(long, default_value_t = DEFAULT_MEMORY_MIB as u32)]
        memory_mib: u32,
        /// Optional OVMF code flash image path (defaults to probed host OVMF).
        #[arg(long)]
        ovmf_code: Option<PathBuf>,
        /// Optional OVMF NVRAM variables image path.
        #[arg(long)]
        ovmf_vars: Option<PathBuf>,
        /// Enable UEFI Secure Boot (SMM + Q35 TSEG + SMM-gated pflash01).
        #[arg(long)]
        secure_boot: bool,
        /// Optional `swtpm` Unix control socket path for TPM 2.0 CRB.
        #[arg(long)]
        tpm_sock: Option<PathBuf>,
        /// Optional `passt --vhost-user` socket path (`virtio-net`).
        #[arg(long)]
        passt_sock: Option<PathBuf>,
        /// Repeatable `virtiofsd` shared folder (`tag=socket_path`).
        #[arg(long = "share")]
        shares: Vec<String>,
        /// Optional guest CID (>= 3) for kernel `/dev/vhost-vsock`.
        #[arg(long)]
        vsock_cid: Option<u64>,
        /// Disable 3D acceleration and use safe 2D VirtIO-GPU.
        #[arg(long)]
        safe_2d: bool,
        /// Force Virgl2/OpenGL-only 3D (disable Vulkan Venus tiers).
        #[arg(long)]
        virgl_only: bool,
        /// Run headless without VirtIO-GPU, display.sock, or audio.
        #[arg(long)]
        headless: bool,
        /// Run under `VmSupervisor` (skip re-acquiring lifecycle lock and state.json writes).
        #[arg(long, hide = true)]
        supervised: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CuaSubcommand {
    /// Show CUA frame metadata, input arbitration state, and active checkpoints.
    Status,
    /// Execute a JSON `ActionBatch` array (e.g. `[{"type":"click","at":{"space":"pixel","x":100,"y":200}}]`).
    Batch {
        /// JSON array of `CuaAction` objects.
        actions_json: String,
    },
    /// Wait event-driven (0% CPU) until the guest display flushes a new frame.
    WaitChange {
        /// Last seen frame generation.
        #[arg(long, default_value_t = 0)]
        since: u64,
        /// Maximum wait time in milliseconds.
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
    },
    /// Wait event-driven until the guest display is idle for `quiet_ms`.
    WaitIdle {
        /// Quiet window in milliseconds.
        #[arg(long, default_value_t = 250)]
        quiet_ms: u64,
        /// Maximum wait time in milliseconds.
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
    },
    /// Release any held keys/buttons for `agent`, `human`, or `all`.
    ReleaseInput {
        #[arg(default_value = "agent")]
        source: String,
    },
    /// Query the guest desktop AT-SPI2 accessibility tree via `crucible-guestd` (vsock).
    A11y {
        #[arg(long, default_value_t = 8)]
        max_depth: usize,
        #[arg(long, default_value_t = 256)]
        max_nodes: usize,
    },
    /// Read the guest clipboard via `crucible-guestd` (vsock).
    ClipboardGet,
    /// Write text to the guest clipboard via `crucible-guestd` (vsock).
    ClipboardSet { text: String },
    /// Inject arbitrary Unicode text inside the guest via `crucible-guestd` (vsock).
    TypeUnicode { text: String },
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    app: &'static str,
    ready: bool,
    storage: StorageLayout,
    capabilities: HostCapabilities,
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct VmListEntry {
    name: String,
    mode: CreationMode,
    vcpus: u32,
    memory_mib: u64,
    state: String,
    pid: Option<u32>,
}

#[derive(Debug, Serialize)]
struct ErrorReport {
    error: String,
    code: u8,
}

/// Emit a structured JSON error report and return its exit code.
pub fn emit_json_error(message: &str, code: u8) -> ExitCode {
    let report = ErrorReport {
        error: message.to_owned(),
        code,
    };
    if let Ok(text) = serde_json::to_string_pretty(&report) {
        println!("{text}");
    }
    ExitCode::from(code)
}

/// Run the parsed CLI command and return a predictable [`ExitCode`].
pub fn dispatch(cli: Cli) -> ExitCode {
    let as_json = cli.json;
    match run_command(cli) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            let code = error_to_exit_code(&err);
            if as_json {
                emit_json_error(&err.to_string(), code)
            } else {
                eprintln!("error: {err}");
                ExitCode::from(code)
            }
        }
    }
}

fn run_command(cli: Cli) -> crucible_core::Result<u8> {
    let as_json = cli.json;
    let Some(command) = cli.command else {
        crate::gui::run_gui()?;
        return Ok(exit_code::OK);
    };

    match command {
        Command::Doctor => cmd_doctor(as_json),
        Command::List => cmd_list(as_json),
        Command::Create {
            name,
            iso,
            disk,
            live,
            size_gib,
            vcpus,
            memory_mib,
            graphics,
            secure_boot,
            tpm,
            offline,
            ports,
            shares,
        } => cmd_create(
            CreateArgs {
                name,
                iso,
                disk,
                live,
                size_gib,
                vcpus,
                memory_mib,
                graphics: graphics.into(),
                secure_boot: secure_boot.into(),
                tpm: tpm.into(),
                offline,
                ports,
                shares,
            },
            as_json,
        ),
        Command::Rm { vm, force } => cmd_rm(&vm, force, as_json),
        Command::Run {
            target,
            ephemeral,
            headless,
            embedded,
            safe_2d,
            detach,
            detached_supervisor,
        } => {
            if detach && !detached_supervisor {
                cmd_run_detached(&target, ephemeral, headless, embedded, safe_2d, as_json)
            } else {
                cmd_run(
                    &target,
                    ephemeral,
                    headless,
                    embedded,
                    safe_2d,
                    detached_supervisor,
                    as_json,
                )
            }
        }
        Command::Stop { vm, force } => cmd_stop(&vm, force, as_json),
        Command::Status { vm } => cmd_status(&vm, as_json),
        Command::Console { vm, tail, follow } => cmd_console(&vm, tail, follow, as_json),
        Command::Screenshot { vm, output } => cmd_screenshot(&vm, output, as_json),
        Command::Exec { vm, user, cmd } => cmd_exec(&vm, user.as_deref(), &cmd, as_json),
        Command::Checkpoint { vm, name } => cmd_checkpoint(&vm, &name, as_json),
        Command::Rewind { vm, name } => cmd_rewind(&vm, &name, as_json),
        Command::Checkpoints { vm, delete } => cmd_checkpoints(&vm, delete.as_deref(), as_json),
        Command::Cua { vm, action } => cmd_cua(&vm, action, as_json),
        Command::VmmWorker {
            vm,
            iso,
            disk,
            vcpus,
            memory_mib,
            ovmf_code,
            ovmf_vars,
            secure_boot,
            tpm_sock,
            passt_sock,
            shares,
            vsock_cid,
            safe_2d,
            virgl_only,
            headless,
            supervised,
        } => cmd_vmm_worker(VmmWorkerArgs {
            vm,
            iso,
            disk,
            vcpus,
            memory_mib,
            ovmf_code,
            ovmf_vars,
            secure_boot,
            tpm_sock,
            passt_sock,
            shares,
            vsock_cid,
            safe_2d,
            virgl_only,
            headless,
            supervised,
        }),
    }
}

/// Resolve an existing VM (either persisted in `vms/<name>/vm.toml` or having an
/// active/recent runtime directory) and return `Error::VmNotFound` otherwise.
fn lookup_existing_vm(
    layout: &StorageLayout,
    vm: &str,
) -> crucible_core::Result<(VmPaths, RuntimePaths)> {
    let vm_paths = layout.vm_paths(vm)?;
    let rt_paths = layout.runtime_paths(vm)?;
    if !vm_paths.config_file().exists() && !rt_paths.dir().exists() {
        return Err(Error::VmNotFound(vm.to_owned()));
    }
    Ok((vm_paths, rt_paths))
}

fn resolve_user_path(path: PathBuf) -> crucible_core::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()
            .map_err(|e| Error::io(&path, e))?
            .join(path))
    }
}

fn cmd_doctor(as_json: bool) -> crucible_core::Result<u8> {
    let storage = StorageLayout::from_env()?;
    let capabilities = HostCapabilities::probe();
    let warnings = capabilities.warnings();
    let report = DoctorReport {
        app: crucible_core::APP_ID,
        ready: capabilities.is_ready_to_boot(),
        storage,
        capabilities,
        warnings,
    };

    if as_json {
        print_json(&report)?;
        return Ok(exit_code::OK);
    }

    println!(
        "crucible {} — host check ({})",
        env!("CARGO_PKG_VERSION"),
        if report.ready { "ready" } else { "not ready" }
    );
    println!("  data dir:   {}", report.storage.data_dir.display());
    println!("  state dir:  {}", report.storage.state_dir.display());
    println!(
        "  kvm:        {} ({})",
        report.capabilities.kvm.path.display(),
        if report.capabilities.kvm.accessible {
            "rw"
        } else if report.capabilities.kvm.exists {
            "no access"
        } else {
            "missing"
        }
    );
    print_binary("qemu", report.capabilities.qemu.as_ref());
    print_binary("qemu-img", report.capabilities.qemu_img.as_ref());
    print_binary("virtiofsd", report.capabilities.virtiofsd.as_ref());
    print_binary("passt", report.capabilities.passt.as_ref());
    match &report.capabilities.ovmf {
        Some(ovmf) => println!("  ovmf:       {}", ovmf.code.display()),
        None => println!("  ovmf:       missing"),
    }
    println!(
        "  graphics:   recommended={:?} (venus={}, virgl={}, render_node={}, displays=[{}])",
        report.capabilities.graphics.recommended,
        report.capabilities.graphics.venus,
        report.capabilities.graphics.virgl,
        report.capabilities.graphics.render_node_accessible,
        report.capabilities.graphics.display_backends.join(", ")
    );
    if !report.warnings.is_empty() {
        println!("warnings:");
        for w in &report.warnings {
            println!("  - {w}");
        }
    }
    Ok(exit_code::OK)
}

fn cmd_list(as_json: bool) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let names = layout.list_vm_names()?;
    let mut entries = Vec::with_capacity(names.len());

    for name in names {
        let vm_paths = layout.vm_paths(&name)?;
        let rt_paths = layout.runtime_paths(&name)?;
        let cfg = VmConfig::load(&vm_paths.config_file())?;
        let status = query_vm_status(&name, &rt_paths)?;
        entries.push(VmListEntry {
            name: cfg.name,
            mode: cfg.mode,
            vcpus: cfg.vcpus,
            memory_mib: cfg.memory_mib,
            state: status.state,
            pid: status.pid,
        });
    }

    if as_json {
        print_json(&entries)?;
    } else if entries.is_empty() {
        println!("No VMs configured. Run `crucible create <name> ...` to create one.");
    } else {
        println!(
            "{:<20} {:<16} {:<6} {:<10} STATE",
            "NAME", "MODE", "VCPUS", "RAM(MiB)"
        );
        for e in &entries {
            println!(
                "{:<20} {:<16} {:<6} {:<10} {}",
                e.name,
                format!("{:?}", e.mode),
                e.vcpus,
                e.memory_mib,
                e.state
            );
        }
    }
    Ok(exit_code::OK)
}

struct CreateArgs {
    name: String,
    iso: Option<PathBuf>,
    disk: Option<PathBuf>,
    live: bool,
    size_gib: u64,
    vcpus: u32,
    memory_mib: u64,
    graphics: GraphicsMode,
    secure_boot: FeatureMode,
    tpm: FeatureMode,
    offline: bool,
    ports: Vec<String>,
    shares: Vec<String>,
}

fn cmd_create(args: CreateArgs, as_json: bool) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;

    if args.live && args.disk.is_some() {
        return Err(Error::Validation(
            "--live cannot be combined with --disk".into(),
        ));
    }

    let mode = if args.live {
        CreationMode::LiveIso
    } else if args.disk.is_some() {
        CreationMode::BootDiskImage
    } else {
        CreationMode::InstallFromIso
    };

    let mut cfg = VmConfig::new(args.name, mode);
    cfg.vcpus = args.vcpus;
    cfg.memory_mib = args.memory_mib;
    cfg.graphics = args.graphics;
    cfg.secure_boot = args.secure_boot;
    cfg.tpm = args.tpm;
    cfg.network.online = !args.offline;
    cfg.iso = args.iso.map(resolve_user_path).transpose()?;
    if mode == CreationMode::BootDiskImage {
        cfg.disk = args.disk.map(resolve_user_path).transpose()?;
    }

    for spec in &args.ports {
        cfg.network.port_forwards.push(parse_port_forward(spec)?);
    }
    for spec in &args.shares {
        let mut folder = parse_shared_folder(spec)?;
        folder.host_path = resolve_user_path(folder.host_path)?;
        cfg.shared_folders.push(folder);
    }

    let (cfg, vm_paths) = create_vm(&layout, cfg, args.size_gib)?;

    if as_json {
        print_json(&cfg)?;
    } else {
        println!(
            "created VM '{}' ({:?}) at {}",
            cfg.name,
            cfg.mode,
            vm_paths.config_file().display()
        );
    }
    Ok(exit_code::OK)
}

fn cmd_rm(vm: &str, force: bool, as_json: bool) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let _ = lookup_existing_vm(&layout, vm)?;
    delete_vm(&layout, vm, force)?;

    if as_json {
        print_json(&serde_json::json!({ "removed": vm }))?;
    } else {
        println!("removed VM '{vm}'");
    }
    Ok(exit_code::OK)
}

fn cmd_run_detached(
    target: &str,
    ephemeral: bool,
    headless: bool,
    embedded: bool,
    safe_2d: bool,
    as_json: bool,
) -> crucible_core::Result<u8> {
    let exe = env::current_exe().map_err(|e| Error::io(PathBuf::from("crucible"), e))?;
    let mut cmd = ProcessCommand::new(&exe);
    cmd.arg("run").arg(target);
    if ephemeral {
        cmd.arg("--ephemeral");
    }
    if headless {
        cmd.arg("--headless");
    }
    if embedded {
        cmd.arg("--embedded");
    }
    if safe_2d {
        cmd.arg("--safe-2d");
    }
    cmd.arg("--detached-supervisor")
        .arg("--json")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_detached_session(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| Error::CommandFailed {
        program: exe.display().to_string(),
        message: format!("failed to spawn detached supervisor: {e}"),
    })?;

    let child_stdout = child.stdout.take().ok_or_else(|| Error::CommandFailed {
        program: exe.display().to_string(),
        message: "detached supervisor stdout pipe was not captured".into(),
    })?;
    let mut child_stderr = child.stderr.take();

    let mut reader = BufReader::new(child_stdout);
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .map_err(|e| Error::io(PathBuf::from("detached-supervisor-stdout"), e))?;

    if let Ok(state) = serde_json::from_str::<RuntimeState>(first_line.trim()) {
        // Detached child emitted its readiness state and redirected stdio to /dev/null.
        // Drop pipe handles without waiting on `child` so it continues supervising in background.
        drop(reader);
        drop(child_stderr);

        if as_json {
            print_json(&state)?;
        } else {
            println!(
                "running VM '{}' in background (pid={}, graphics={:?}, headless={}, ephemeral={})",
                state.vm_name,
                state.qemu.pid,
                state.graphics_backend,
                state.headless,
                state.ephemeral
            );
        }
        return Ok(exit_code::OK);
    }

    // Startup failed before readiness — collect remaining output and preserve child's exit code.
    let mut full_stdout = first_line;
    let _ = reader.read_to_string(&mut full_stdout);
    let mut full_stderr = String::new();
    if let Some(ref mut err_pipe) = child_stderr {
        let _ = err_pipe.read_to_string(&mut full_stderr);
    }
    let status = child
        .wait()
        .map_err(|e| Error::io(PathBuf::from("detached-supervisor"), e))?;
    let code = status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .filter(|&c| c != 0)
        .unwrap_or(exit_code::GENERAL);

    if let Ok(err_obj) = serde_json::from_str::<serde_json::Value>(full_stdout.trim())
        && let Some(msg) = err_obj.get("error").and_then(|v| v.as_str())
    {
        if as_json {
            println!("{}", full_stdout.trim());
        } else {
            eprintln!("error: {msg}");
        }
        return Ok(code);
    }

    let detail = if !full_stderr.trim().is_empty() {
        full_stderr.trim().to_owned()
    } else if !full_stdout.trim().is_empty() {
        full_stdout.trim().to_owned()
    } else {
        format!("detached supervisor exited with {status}")
    };
    if as_json {
        let _ = emit_json_error(&detail, code);
    } else {
        eprintln!("error: {detail}");
    }
    Ok(code)
}

fn cmd_run(
    target: &str,
    ephemeral: bool,
    headless: bool,
    embedded: bool,
    safe_2d: bool,
    detached_supervisor: bool,
    as_json: bool,
) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let caps = HostCapabilities::probe();

    let target_path = Path::new(target);
    let (cfg, vm_paths, rt_paths, is_ephemeral, is_throwaway) = if target_path.is_file() {
        let abs_target = resolve_user_path(target_path.to_path_buf())?;
        let stem = abs_target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("vm")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>();
        let vm_name = if stem.is_empty()
            || !stem
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            format!("run-{stem}")
        } else {
            stem
        };
        let is_iso = abs_target
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("iso"));

        let mut cfg = VmConfig::new(
            vm_name.clone(),
            if is_iso {
                CreationMode::LiveIso
            } else {
                CreationMode::BootDiskImage
            },
        );
        if is_iso {
            cfg.iso = Some(abs_target);
        } else {
            cfg.disk = Some(abs_target);
        }
        let rt_paths = layout.ensure_runtime_dir(&vm_name)?;
        (cfg, None, rt_paths, true, true)
    } else {
        let vm_paths = layout.vm_paths(target)?;
        if !vm_paths.config_file().exists() {
            return Err(Error::VmNotFound(target.to_owned()));
        }
        let cfg = VmConfig::load(&vm_paths.config_file())?;
        let rt_paths = layout.ensure_runtime_dir(&cfg.name)?;
        let eph = ephemeral || cfg.mode == CreationMode::LiveIso;
        (cfg, Some(vm_paths), rt_paths, eph, false)
    };

    // 1. Acquire exclusive per-VM lifecycle lock BEFORE any cleanup or asset prep.
    let lock = VmLifecycleLock::try_acquire(&cfg.name, &rt_paths)?;

    // 2. Clean up any stale runtime artifacts from earlier crashes BEFORE preparing
    //    this launch's firmware and disposable overlays.
    cleanup_stale_runtime(&rt_paths)?;

    // 3. Resolve Secure Boot firmware and prepare writable OVMF vars file.
    let secure_boot = caps.resolve_secure_boot(cfg.secure_boot)?;
    let ovmf = caps.select_ovmf(secure_boot)?;
    let ovmf_vars = match (&vm_paths, is_ephemeral) {
        (Some(vp), false) => {
            let p = vp.ovmf_vars_file();
            prepare_ovmf_vars(&ovmf.vars_template, &p, false)?;
            p
        }
        _ => {
            let p = rt_paths.runtime_ovmf_vars_file();
            prepare_ovmf_vars(&ovmf.vars_template, &p, true)?;
            p
        }
    };
    let tpm_state_dir = match (&vm_paths, is_ephemeral) {
        (Some(vp), false) => Some(vp.tpm_dir()),
        _ => None,
    };

    // 4. Prepare effective disk:
    //    - Native `crucible-vmm` uses sparse raw images and Linux `FICLONE` reflink
    //      overlays (`*.img`), requiring zero `qemu-img` dependency.
    //    - Legacy `CRUCIBLE_ENGINE=qemu` uses `qcow2` overlays via `qemu-img`.
    let use_qemu = env::var("CRUCIBLE_ENGINE")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("qemu"))
        || !cfg.extra_qemu_args.is_empty();
    let effective_disk = if let Some(backing) = &cfg.disk {
        if is_ephemeral {
            if use_qemu {
                let qemu_img = caps
                    .qemu_img
                    .as_ref()
                    .ok_or_else(|| Error::MissingCapability("qemu-img not found".into()))?;
                let overlay_path = rt_paths.ephemeral_overlay_file();
                let meta_path = rt_paths.ephemeral_meta_file();
                recreate_ephemeral_overlay(&qemu_img.path, backing, &overlay_path, &meta_path)?;
                Some(overlay_path)
            } else {
                let overlay_path = rt_paths.ephemeral_raw_overlay_file();
                let meta_path = rt_paths.ephemeral_meta_file();
                crucible_core::recreate_raw_overlay(
                    backing,
                    &overlay_path,
                    &meta_path,
                    caps.qemu_img.as_ref().map(|b| b.path.as_path()),
                )?;
                Some(overlay_path)
            }
        } else if cfg.mode == CreationMode::BootDiskImage {
            let vp = vm_paths.as_ref().ok_or_else(|| {
                Error::Validation("persistent boot-disk-image requires a named VM".into())
            })?;
            let meta_path = vp.overlay_meta_file();
            if use_qemu {
                let qemu_img = caps
                    .qemu_img
                    .as_ref()
                    .ok_or_else(|| Error::MissingCapability("qemu-img not found".into()))?;
                let overlay_path = vp.overlay_file();
                if !verify_ephemeral_overlay(backing, &overlay_path, &meta_path)? {
                    recreate_ephemeral_overlay(&qemu_img.path, backing, &overlay_path, &meta_path)?;
                }
                Some(overlay_path)
            } else {
                let overlay_path = vp.raw_overlay_file();
                if !verify_ephemeral_overlay(backing, &overlay_path, &meta_path)? {
                    crucible_core::recreate_raw_overlay(
                        backing,
                        &overlay_path,
                        &meta_path,
                        caps.qemu_img.as_ref().map(|b| b.path.as_path()),
                    )?;
                }
                Some(overlay_path)
            }
        } else {
            Some(backing.clone())
        }
    } else {
        None
    };

    let launch_opts = LaunchOptions {
        headless,
        embedded_display: embedded,
        safe_2d,
        effective_disk,
        disk_format: None,
        ovmf_vars,
        tpm_state_dir,
    };

    let supervisor = VmSupervisor::spawn(
        &cfg,
        &caps,
        rt_paths.clone(),
        &launch_opts,
        is_ephemeral,
        lock,
    )?;
    if detached_supervisor {
        let ready_line =
            serde_json::to_string(supervisor.state()).map_err(|e| Error::Protocol {
                protocol: "json",
                message: e.to_string(),
            })?;
        {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{ready_line}").map_err(|e| Error::io(PathBuf::from("stdout"), e))?;
            stdout
                .flush()
                .map_err(|e| Error::io(PathBuf::from("stdout"), e))?;
        }
        redirect_stdio_to_devnull()?;
    } else if as_json {
        print_json(supervisor.state())?;
    } else {
        println!(
            "running VM '{}' (pid={}, graphics={:?}, headless={}, ephemeral={})",
            cfg.name,
            supervisor.state().qemu.pid,
            supervisor.state().graphics_backend,
            headless,
            is_ephemeral
        );
    }

    let status = supervisor.wait()?;
    if is_throwaway {
        cleanup_runtime_files(&rt_paths);
        let _ = fs::remove_dir_all(rt_paths.dir());
    }

    if status.success() {
        Ok(exit_code::OK)
    } else {
        Ok(exit_code::GENERAL)
    }
}

fn cmd_stop(vm: &str, force: bool, as_json: bool) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let (_, rt_paths) = lookup_existing_vm(&layout, vm)?;

    if !is_vm_running(&rt_paths) {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM is not running".into(),
        });
    }

    stop_running_vm(&rt_paths, force)?;

    if as_json {
        print_json(&serde_json::json!({ "stopped": vm, "force": force }))?;
    } else {
        println!("stopped VM '{vm}'");
    }
    Ok(exit_code::OK)
}

fn cmd_status(vm: &str, as_json: bool) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let (_, rt_paths) = lookup_existing_vm(&layout, vm)?;

    let status: VmStatus = query_vm_status(vm, &rt_paths)?;
    if as_json {
        print_json(&status)?;
    } else {
        println!("vm:           {}", status.name);
        println!("state:        {}", status.state);
        if let Some(pid) = status.pid {
            println!("pid:          {pid}");
        }
        if let Some((w, h)) = status.display_size {
            println!("display_size: {w}x{h}");
        }
        println!("guest_agent:  {}", status.guest_agent);
        println!("serial_ready: {}", status.serial_ready);
    }
    Ok(exit_code::OK)
}

fn cmd_console(
    vm: &str,
    tail: Option<usize>,
    follow: bool,
    as_json: bool,
) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let (_, rt_paths) = lookup_existing_vm(&layout, vm)?;

    let log = read_serial_log(&rt_paths, tail)?;
    if as_json {
        if !follow {
            print_json(&serde_json::json!({ "vm": vm, "output": log }))?;
            return Ok(exit_code::OK);
        }
        if !log.is_empty() {
            println!("{}", serde_json::json!({ "vm": vm, "chunk": log }));
        }
        follow_serial_chunks(&rt_paths, |chunk| {
            let text = String::from_utf8_lossy(chunk);
            println!("{}", serde_json::json!({ "vm": vm, "chunk": text }));
            Ok(())
        })?;
        return Ok(exit_code::OK);
    }

    if !log.is_empty() {
        print!("{log}");
    }
    if follow {
        let mut stdout = io::stdout().lock();
        follow_serial(&rt_paths, &mut stdout)?;
    }
    Ok(exit_code::OK)
}

fn cmd_screenshot(vm: &str, output: Option<PathBuf>, as_json: bool) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let (_, rt_paths) = lookup_existing_vm(&layout, vm)?;

    if !is_vm_running(&rt_paths) {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM is not running".into(),
        });
    }

    let dest = match output {
        Some(p) if p.is_absolute() => p,
        Some(p) => env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p),
        None => rt_paths.dir().join("screenshot.png"),
    };
    if rt_paths.cua_socket().exists() {
        let resp = crucible_vmm::cua_server::send_cua_request(
            &rt_paths.cua_socket(),
            &crucible_vmm::CuaRequest::Capture { path: dest.clone() },
        )
        .map_err(|e| Error::Protocol {
            protocol: "cua",
            message: e.to_string(),
        })?;
        if !resp.ok {
            return Err(Error::Protocol {
                protocol: "cua",
                message: resp.error.unwrap_or_else(|| "screenshot failed".into()),
            });
        }
        let frame = resp.frame.unwrap_or(crucible_vmm::FrameMeta {
            generation: 0,
            width: 0,
            height: 0,
            dirty_rects: Vec::new(),
        });
        let info = crucible_core::ScreenshotInfo {
            path: dest,
            width: frame.width,
            height: frame.height,
        };
        if as_json {
            print_json(&info)?;
        } else {
            println!("{} ({}x{})", info.path.display(), info.width, info.height);
        }
        return Ok(exit_code::OK);
    }

    let mut qmp = QmpClient::connect(&rt_paths.qmp_socket())?;
    let info = qmp.screendump_png(&dest)?;

    if as_json {
        print_json(&info)?;
    } else {
        println!("{} ({}x{})", info.path.display(), info.width, info.height);
    }
    Ok(exit_code::OK)
}

fn call_vm_cua(
    vm: &str,
    req: &crucible_vmm::CuaRequest,
) -> crucible_core::Result<crucible_vmm::CuaResponse> {
    let layout = StorageLayout::from_env()?;
    let (_, rt_paths) = lookup_existing_vm(&layout, vm)?;
    if !is_vm_running(&rt_paths) {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM is not running".into(),
        });
    }
    let sock = rt_paths.cua_socket();
    if !sock.exists() {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM does not expose cua.sock (native crucible-vmm required)".into(),
        });
    }
    let resp =
        crucible_vmm::cua_server::send_cua_request(&sock, req).map_err(|e| Error::Protocol {
            protocol: "cua",
            message: e.to_string(),
        })?;
    if !resp.ok {
        return Err(Error::Protocol {
            protocol: "cua",
            message: resp
                .error
                .unwrap_or_else(|| "CUA request returned error".into()),
        });
    }
    Ok(resp)
}

fn cmd_checkpoint(vm: &str, name: &str, as_json: bool) -> crucible_core::Result<u8> {
    let resp = call_vm_cua(
        vm,
        &crucible_vmm::CuaRequest::Checkpoint {
            name: name.to_owned(),
        },
    )?;
    if as_json {
        print_json(&resp)?;
    } else if let Some(cp) = resp.checkpoint {
        println!(
            "Saved checkpoint '{}' ({} pages, {} disks, {:.2} ms)",
            cp.name,
            cp.saved_pages,
            cp.disk_snapshots,
            cp.elapsed_us as f64 / 1000.0
        );
    }
    Ok(exit_code::OK)
}

fn cmd_rewind(vm: &str, name: &str, as_json: bool) -> crucible_core::Result<u8> {
    let resp = call_vm_cua(
        vm,
        &crucible_vmm::CuaRequest::Rewind {
            name: name.to_owned(),
        },
    )?;
    if as_json {
        print_json(&resp)?;
    } else if let Some(rw) = resp.rewind {
        println!(
            "Rewound '{}' to '{}' ({} pages, {} disks, {:.2} ms)",
            vm,
            rw.name,
            rw.restored_pages,
            rw.restored_disks,
            rw.elapsed_us as f64 / 1000.0
        );
    }
    Ok(exit_code::OK)
}

fn cmd_checkpoints(vm: &str, delete: Option<&str>, as_json: bool) -> crucible_core::Result<u8> {
    let req = match delete {
        Some(name) => crucible_vmm::CuaRequest::DeleteCheckpoint {
            name: name.to_owned(),
        },
        None => crucible_vmm::CuaRequest::ListCheckpoints,
    };
    let resp = call_vm_cua(vm, &req)?;
    if as_json {
        print_json(&resp)?;
    } else {
        let list = resp.checkpoints.unwrap_or_default();
        if list.is_empty() {
            println!("No active checkpoints for '{vm}'.");
        } else {
            for cp in list {
                println!(
                    "{:<20} {:>6} pages  {:>2} disks  {:>6.2} ms",
                    cp.name,
                    cp.saved_pages,
                    cp.disk_snapshots,
                    cp.elapsed_us as f64 / 1000.0
                );
            }
        }
    }
    Ok(exit_code::OK)
}

fn cmd_cua(vm: &str, action: CuaSubcommand, as_json: bool) -> crucible_core::Result<u8> {
    match action {
        CuaSubcommand::Status => {
            let resp = call_vm_cua(vm, &crucible_vmm::CuaRequest::Status)?;
            if as_json {
                print_json(&resp)?;
            } else {
                let f = resp.frame.as_ref();
                println!(
                    "vm={vm} paused={} frame={}x{} gen={} checkpoints={}",
                    resp.paused.unwrap_or(false),
                    f.map_or(0, |m| m.width),
                    f.map_or(0, |m| m.height),
                    f.map_or(0, |m| m.generation),
                    resp.checkpoints.as_ref().map_or(0, Vec::len),
                );
            }
        }
        CuaSubcommand::Batch { actions_json } => {
            let actions: Vec<crucible_vmm::CuaAction> = serde_json::from_str(&actions_json)
                .map_err(|e| Error::Validation(format!("invalid CUA actions JSON array: {e}")))?;
            let resp = call_vm_cua(vm, &crucible_vmm::CuaRequest::Batch { actions })?;
            if as_json {
                print_json(&resp)?;
            } else if let Some(b) = resp.batch {
                println!(
                    "Executed {} actions (gen={}, timed_out={})",
                    b.executed, b.frame.generation, b.timed_out
                );
            }
        }
        CuaSubcommand::WaitChange { since, timeout_ms } => {
            let resp = call_vm_cua(
                vm,
                &crucible_vmm::CuaRequest::WaitChange {
                    since_generation: since,
                    timeout_ms,
                },
            )?;
            if as_json {
                print_json(&resp)?;
            } else {
                println!(
                    "changed={} gen={}",
                    resp.changed.unwrap_or(false),
                    resp.frame.as_ref().map_or(0, |m| m.generation)
                );
            }
        }
        CuaSubcommand::WaitIdle {
            quiet_ms,
            timeout_ms,
        } => {
            let resp = call_vm_cua(
                vm,
                &crucible_vmm::CuaRequest::WaitIdle {
                    quiet_ms,
                    timeout_ms,
                },
            )?;
            if as_json {
                print_json(&resp)?;
            } else {
                println!(
                    "settled={} gen={}",
                    resp.settled.unwrap_or(false),
                    resp.frame.as_ref().map_or(0, |m| m.generation)
                );
            }
        }
        CuaSubcommand::ReleaseInput { source } => {
            let parsed = match source.as_str() {
                "agent" => crucible_vmm::ReleaseInputSource::Agent,
                "human" => crucible_vmm::ReleaseInputSource::Human,
                "all" => crucible_vmm::ReleaseInputSource::All,
                other => {
                    return Err(Error::Validation(format!(
                        "invalid input source '{other}' (expected agent, human, or all)"
                    )));
                }
            };
            let resp = call_vm_cua(
                vm,
                &crucible_vmm::CuaRequest::ReleaseInput { source: parsed },
            )?;
            if as_json {
                print_json(&resp)?;
            } else {
                println!("Released held input.");
            }
        }
        CuaSubcommand::A11y {
            max_depth,
            max_nodes,
        } => {
            let mut client = connect_vm_guestd(vm)?;
            let tree = client.atspi_tree(max_depth, max_nodes)?;
            print_json(&tree)?;
        }
        CuaSubcommand::ClipboardGet => {
            let mut client = connect_vm_guestd(vm)?;
            let text = client.clipboard_get()?;
            if as_json {
                print_json(&serde_json::json!({ "text": text }))?;
            } else {
                print!("{text}");
            }
        }
        CuaSubcommand::ClipboardSet { text } => {
            let mut client = connect_vm_guestd(vm)?;
            client.clipboard_set(text)?;
            if as_json {
                print_json(&serde_json::json!({ "ok": true }))?;
            } else {
                println!("Clipboard updated.");
            }
        }
        CuaSubcommand::TypeUnicode { text } => {
            let mut client = connect_vm_guestd(vm)?;
            let method = client.type_unicode(text)?;
            if as_json {
                print_json(&serde_json::json!({ "ok": true, "method": method }))?;
            } else {
                println!("Injected Unicode text via {method}.");
            }
        }
    }
    Ok(exit_code::OK)
}

fn connect_vm_guestd(vm: &str) -> crucible_core::Result<crucible_core::GuestdClient> {
    let layout = StorageLayout::from_env()?;
    let (_, rt_paths) = lookup_existing_vm(&layout, vm)?;
    if !is_vm_running(&rt_paths) {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM is not running".into(),
        });
    }
    if !rt_paths.cua_socket().exists() && !rt_paths.vmm_socket().exists() {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM is not running on native crucible-vmm (virtio-vsock guestd unavailable)"
                .into(),
        });
    }
    let cid = crucible_core::derive_vsock_cid(vm) as u32;
    crucible_core::GuestdClient::connect_vsock(cid, crucible_core::CRUCIBLE_GUESTD_PORT)
}

fn cmd_exec(
    vm: &str,
    user: Option<&str>,
    cmd: &[String],
    as_json: bool,
) -> crucible_core::Result<u8> {
    let layout = StorageLayout::from_env()?;
    let (vm_paths, rt_paths) = lookup_existing_vm(&layout, vm)?;

    if !is_vm_running(&rt_paths) {
        return Err(Error::VmState {
            name: vm.to_owned(),
            message: "VM is not running".into(),
        });
    }

    let cfg = if vm_paths.config_file().exists() {
        VmConfig::load(&vm_paths.config_file())?
    } else {
        VmConfig::new(vm, CreationMode::LiveIso)
    };

    let output = exec_in_guest(&cfg, &rt_paths, cmd, user)?;
    if as_json {
        print_json(&output)?;
    } else {
        if !output.stdout.is_empty() {
            print!("{}", output.stdout);
        }
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr);
        }
    }

    Ok(u8::try_from(output.exit_code).unwrap_or(exit_code::GENERAL))
}

fn parse_port_forward(spec: &str) -> crucible_core::Result<PortForward> {
    let (ports_part, proto) = match spec.split_once('/') {
        Some((p, "tcp")) => (p, PortProtocol::Tcp),
        Some((p, "udp")) => (p, PortProtocol::Udp),
        Some((_, other)) => {
            return Err(Error::Validation(format!(
                "invalid port protocol '{other}' in '{spec}' (expected tcp or udp)"
            )));
        }
        None => (spec, PortProtocol::Tcp),
    };

    let (host_str, guest_str) = ports_part.split_once(':').ok_or_else(|| {
        Error::Validation(format!(
            "invalid port forward '{spec}' (expected host_port:guest_port[/tcp|udp])"
        ))
    })?;

    let host_port: u16 = host_str
        .parse()
        .map_err(|_| Error::Validation(format!("invalid host_port '{host_str}'")))?;
    let guest_port: u16 = guest_str
        .parse()
        .map_err(|_| Error::Validation(format!("invalid guest_port '{guest_str}'")))?;

    Ok(PortForward {
        host_port,
        guest_port,
        protocol: proto,
    })
}

fn parse_shared_folder(spec: &str) -> crucible_core::Result<SharedFolder> {
    let parts: Vec<&str> = spec.split(':').collect();
    match parts.as_slice() {
        [host_path, tag] => Ok(SharedFolder {
            host_path: PathBuf::from(host_path),
            tag: (*tag).to_owned(),
            readonly: false,
        }),
        [host_path, tag, mode] if *mode == "ro" || *mode == "rw" => Ok(SharedFolder {
            host_path: PathBuf::from(host_path),
            tag: (*tag).to_owned(),
            readonly: *mode == "ro",
        }),
        _ => Err(Error::Validation(format!(
            "invalid shared folder '{spec}' (expected host_path:tag[:ro|rw])"
        ))),
    }
}

fn print_json<T: Serialize>(value: &T) -> crucible_core::Result<()> {
    let text = serde_json::to_string_pretty(value).map_err(|e| Error::Protocol {
        protocol: "json",
        message: e.to_string(),
    })?;
    println!("{text}");
    Ok(())
}

struct VmmWorkerArgs {
    vm: String,
    iso: Option<PathBuf>,
    disk: Option<PathBuf>,
    vcpus: u32,
    memory_mib: u32,
    ovmf_code: Option<PathBuf>,
    ovmf_vars: Option<PathBuf>,
    secure_boot: bool,
    tpm_sock: Option<PathBuf>,
    passt_sock: Option<PathBuf>,
    shares: Vec<String>,
    vsock_cid: Option<u64>,
    safe_2d: bool,
    virgl_only: bool,
    headless: bool,
    supervised: bool,
}

fn cmd_vmm_worker(args: VmmWorkerArgs) -> crucible_core::Result<u8> {
    crucible_vmm::virtio::virgl::ensure_host_graphics_env();
    let layout = StorageLayout::from_env()?;
    let runtime = layout.ensure_runtime_dir(&args.vm)?;
    let _lock = if args.supervised {
        None
    } else {
        Some(VmLifecycleLock::try_acquire(&args.vm, &runtime)?)
    };

    let (code_path, vars_path) = match (args.ovmf_code, args.ovmf_vars) {
        (Some(code), Some(vars)) => (code, vars),
        (code_opt, vars_opt) => {
            let caps = HostCapabilities::probe();
            let ovmf = caps.select_ovmf(args.secure_boot)?;
            let code = code_opt.unwrap_or_else(|| ovmf.code.clone());
            let vars = match vars_opt {
                Some(v) => v,
                None => {
                    let vm_paths = layout.vm_paths(&args.vm)?;
                    let p = if vm_paths.dir().is_dir() {
                        vm_paths.ovmf_vars_file()
                    } else {
                        runtime.runtime_ovmf_vars_file()
                    };
                    prepare_ovmf_vars(&ovmf.vars_template, &p, !vm_paths.dir().is_dir())?;
                    p
                }
            };
            (code, vars)
        }
    };

    let mut disks = Vec::new();
    if let Some(disk_path) = args.disk {
        disks.push(crucible_vmm::DiskSpec {
            path: disk_path,
            read_only: false,
            serial: format!("crucible-{}", args.vm),
        });
    }

    let mut shared_fs = Vec::new();
    for entry in &args.shares {
        let (tag, sock) = entry.split_once('=').ok_or_else(|| {
            Error::Validation(format!(
                "invalid --share '{entry}' (expected tag=socket_path)"
            ))
        })?;
        shared_fs.push(crucible_vmm::SharedFsSpec {
            tag: tag.to_owned(),
            socket_path: PathBuf::from(sock),
        });
    }

    let spec = crucible_vmm::VmSpec {
        vcpus: args.vcpus,
        memory_mib: args.memory_mib,
        os_family: crucible_vmm::GuestOsFamily::LinuxKvm,
        boot: crucible_vmm::BootSource::UefiFirmware {
            code: code_path,
            vars: vars_path,
            vars_writable: true,
        },
        enable_rng: true,
        enable_gpu: !args.headless,
        enable_3d: !args.headless && !args.safe_2d,
        allow_venus: !args.virgl_only,
        enable_audio: !args.headless,
        display_size: (1280, 800),
        disks,
        cdrom_iso: args.iso,
        display_socket: (!args.headless).then(|| runtime.display_socket()),
        cua_socket: Some(runtime.cua_socket()),
        checkpoint_dir: Some(runtime.checkpoints_dir()),
        serial_log: Some(runtime.serial_log_file()),
        vhost_net_socket: args.passt_sock,
        vm_name: Some(args.vm.clone()),
        shared_fs,
        vsock_cid: args.vsock_cid,
        enable_smm: args.secure_boot,
        tpm_socket: args.tpm_sock,
    };

    // Block SIGTERM/SIGINT so a dedicated `sigwait` thread can trigger clean VMM shutdown
    // (flushing pflash NVRAM and sending swtpm PTM_SHUTDOWN) with 0% idle CPU.
    let active_ctl: std::sync::Arc<std::sync::Mutex<Option<crucible_vmm::VmmControlHandle>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    spawn_vmm_signal_watcher(std::sync::Arc::clone(&active_ctl));
    let mut ctl_server_started = false;

    loop {
        let mut machine =
            crucible_vmm::VmmMachine::create(&spec).map_err(|e| Error::CommandFailed {
                program: "crucible-vmm".into(),
                message: e.to_string(),
            })?;
        let ctl = machine.control_handle();
        *active_ctl.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctl.clone());
        if !ctl_server_started {
            spawn_vmm_control_server(runtime.vmm_socket(), std::sync::Arc::clone(&active_ctl))?;
            ctl_server_started = true;
        }

        if env::var_os("CRUCIBLE_SERIAL_STDERR").is_some() {
            let serial_ctl = ctl;
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0u8; 64];
                while let Ok(n) = stdin.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    serial_ctl.send_serial_input(&buf[..n]);
                }
            });
        }
        // When launched directly (not via `VmSupervisor`), publish RuntimeState so Triton GUI's
        // `ViewportManager` discovers and attaches to `display.sock`.
        if !args.supervised
            && let Ok(self_id) = crucible_core::ProcessIdentity::capture(std::process::id())
        {
            let graphics_backend = if machine.has_venus() {
                crucible_core::GraphicsBackend::Venus
            } else if machine.has_3d() {
                crucible_core::GraphicsBackend::Virgl
            } else {
                crucible_core::GraphicsBackend::Safe2d
            };
            let rt_state = RuntimeState {
                vm_name: args.vm.clone(),
                qemu: self_id,
                passt: None,
                swtpm: None,
                virtiofsd: Vec::new(),
                ephemeral: false,
                headless: false,
                embedded_display: true,
                secure_boot: spec.enable_smm,
                tpm: spec.tpm_socket.is_some(),
                graphics_backend,
            };
            let _ = rt_state.save(&runtime);
        }
        let budget = crucible_vmm::RunBudget {
            max_exits: u64::MAX,
            timeout: None,
            stop_on_serial_contains: None,
            stop_on_firmware_log_contains: None,
            stop_on_first_frame: false,
            trace_firmware_log: false,
        };
        let summary = machine.run(&budget).map_err(|e| Error::CommandFailed {
            program: "crucible-vmm".into(),
            message: e.to_string(),
        })?;
        *active_ctl.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if summary.stop_reason == crucible_vmm::StopReason::Reset {
            // Keep `swtpm` running across guest reboots so the next iteration can reconnect.
            machine.preserve_tpm_on_drop();
            tracing::info!(vm = %args.vm, "guest requested reset; rebooting native VMM");
            continue;
        }
        break;
    }

    let _ = fs::remove_file(runtime.vmm_socket());
    if !args.supervised {
        cleanup_runtime_files(&runtime);
    }
    Ok(exit_code::OK)
}

/// Spawns a 0%-idle-CPU multi-client `vmm.sock` control listener (`ping`, `powerdown`,
/// `reset`, `quit`) so CLI/GUI and cross-PID-namespace Flatpak commands can query
/// liveness and drive graceful ACPI shutdown without disturbing `display.sock`.
fn spawn_vmm_control_server(
    sock_path: PathBuf,
    active_ctl: std::sync::Arc<std::sync::Mutex<Option<crucible_vmm::VmmControlHandle>>>,
) -> crucible_core::Result<()> {
    use std::io::{BufRead, BufReader, Write as _};
    use std::os::unix::net::UnixListener;

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).map_err(|e| Error::io(&sock_path, e))?;
    let _ = std::thread::Builder::new()
        .name("crucible-vmm-ctl".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    let cmd = line.trim();
                    let resp = match cmd {
                        "ping" => "ok\n",
                        "powerdown" => {
                            if let Some(ctl) =
                                active_ctl.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                ctl.request_power_button();
                            }
                            "ok\n"
                        }
                        "reset" => {
                            if let Some(ctl) =
                                active_ctl.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                ctl.request_reset();
                            }
                            "ok\n"
                        }
                        "quit" => {
                            if let Some(ctl) =
                                active_ctl.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                ctl.request_shutdown();
                            }
                            "ok\n"
                        }
                        "pause" => {
                            if let Some(ctl) =
                                active_ctl.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                ctl.pause();
                            }
                            "ok\n"
                        }
                        "resume" => {
                            if let Some(ctl) =
                                active_ctl.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                ctl.resume();
                            }
                            "ok\n"
                        }
                        _ => "err unknown command\n",
                    };
                    let mut stream = reader.into_inner();
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
        });
    Ok(())
}

#[allow(
    unsafe_code,
    reason = "POSIX pthread_sigmask + sigwait thread for clean SIGTERM/SIGINT VMM shutdown"
)]
fn spawn_vmm_signal_watcher(
    active_ctl: std::sync::Arc<std::sync::Mutex<Option<crucible_vmm::VmmControlHandle>>>,
) {
    // SAFETY: Standard POSIX sigset manipulation before spawning VMM threads.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is initialized above; blocking SIGTERM/SIGINT on the main thread ensures
    // all subsequently spawned threads inherit the mask so `crucible-sigwait` receives them.
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        let _ = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    let _ = std::thread::Builder::new()
        .name("crucible-sigwait".into())
        .spawn(move || {
            let mut sig: libc::c_int = 0;
            // SAFETY: `set` and `sig` are valid stack variables; `sigwait` blocks with 0% CPU.
            if unsafe { libc::sigwait(&set, &mut sig) } == 0
                && let Some(ctl) = active_ctl
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
            {
                ctl.request_shutdown();
            }
        });
}

fn print_binary(label: &str, info: Option<&crucible_core::BinaryInfo>) {
    let tag = format!("{label}:");
    match info {
        Some(b) => match &b.version {
            Some(v) => println!("  {tag:<11} {} ({v})", b.path.display()),
            None => println!("  {tag:<11} {}", b.path.display()),
        },
        None => println!("  {tag:<11} missing"),
    }
}
