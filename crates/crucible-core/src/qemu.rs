//! Deterministic command-line builders for `qemu-system-x86_64`, `passt`,
//! `virtiofsd`, and `swtpm`.

use std::path::{Path, PathBuf};

use crate::config::{GraphicsMode, PortProtocol, SharedFolder, VmConfig};
use crate::error::{Error, Result};
use crate::paths::RuntimePaths;
use crate::probe::{GraphicsBackend, HostCapabilities};

/// Disk image format passed to QEMU `-drive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFormat {
    /// QEMU Copy-on-Write v2 (`qcow2`).
    Qcow2,
    /// Raw disk image (`.img`, `.raw`).
    Raw,
}

impl DiskFormat {
    /// Infer format from a file extension (defaults to `Raw` for `.img`/`.raw`, `Qcow2` for `.qcow2`).
    pub fn from_path(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()) {
            Some("qcow2" | "qcow") => Self::Qcow2,
            _ => Self::Raw,
        }
    }

    /// QEMU format string (`"qcow2"` or `"raw"`).
    pub const fn as_qemu_str(self) -> &'static str {
        match self {
            Self::Qcow2 => "qcow2",
            Self::Raw => "raw",
        }
    }
}

/// Launch-time overrides for a VM invocation.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// Run without a GUI window (`-display none`, `virtio-vga`, no PipeWire audio).
    pub headless: bool,
    /// Use QEMU's peer-to-peer D-Bus display backend (`-display dbus,p2p=on`) so
    /// Crucible's GUI can embed the VM framebuffer directly via zero-copy DMA-BUF
    /// instead of spawning a separate GTK/SDL window.
    pub embedded_display: bool,
    /// Force safe 2D graphics (`virtio-vga`), overriding `vm.toml`.
    pub safe_2d: bool,
    /// Effective primary disk path (e.g. persistent `disk.qcow2` or `overlay.qcow2`).
    pub effective_disk: Option<PathBuf>,
    /// Format of `effective_disk` (inferred from extension if `None`).
    pub disk_format: Option<DiskFormat>,
    /// Path to the writable per-VM UEFI NVRAM vars file.
    pub ovmf_vars: PathBuf,
    /// Directory where `swtpm` stores TPM 2.0 state (defaults to runtime ephemeral
    /// TPM dir if `None`).
    pub tpm_state_dir: Option<PathBuf>,
}

/// Assembled QEMU invocation ready for execution or inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuCommandSpec {
    /// Path to `qemu-system-x86_64`.
    pub program: PathBuf,
    /// Deterministic argument list.
    pub args: Vec<String>,
    /// Resolved graphics backend used for this launch.
    pub graphics_backend: GraphicsBackend,
    /// Whether UEFI Secure Boot + SMM is enabled for this launch.
    pub secure_boot: bool,
    /// Whether TPM 2.0 (`swtpm` + `tpm-crb`) is enabled for this launch.
    pub tpm: bool,
}

/// Escape commas in QEMU comma-delimited key-value option values (`","` -> `",,"`).
pub fn escape_qemu_opt(value: &str) -> String {
    value.replace(',', ",,")
}

fn escape_qemu_path(path: &Path) -> String {
    escape_qemu_opt(&path.display().to_string())
}

/// Build the `qemu-system-x86_64` command specification from `vm.toml`,
/// [`HostCapabilities`], [`RuntimePaths`], and [`LaunchOptions`].
pub fn build_qemu_command(
    config: &VmConfig,
    caps: &HostCapabilities,
    runtime: &RuntimePaths,
    options: &LaunchOptions,
) -> Result<QemuCommandSpec> {
    config.validate()?;

    let qemu = caps
        .qemu
        .as_ref()
        .ok_or_else(|| Error::MissingCapability("qemu-system-x86_64 not found".into()))?;

    if !caps.kvm.accessible {
        return Err(Error::MissingCapability(
            "/dev/kvm is not accessible".into(),
        ));
    }

    let secure_boot = caps.resolve_secure_boot(config.secure_boot)?;
    let ovmf = caps.select_ovmf(secure_boot)?;
    let tpm = caps.resolve_tpm(config.tpm)?;

    // `-display none` has no OpenGL context, so headless launches always use
    // `virtio-vga` (Safe2d) rather than `virtio-vga-gl`.
    let requested_gfx = if options.headless || options.safe_2d {
        GraphicsMode::Safe2d
    } else {
        config.graphics
    };
    let graphics_backend = caps.resolve_graphics(requested_gfx);

    let mut args = Vec::new();

    // Disable legacy defaults (no floppy, no PS/2, no Cirrus VGA, no default NIC).
    args.push("-nodefaults".into());

    // Identity, KVM acceleration, modern q35 (+ SMM for Secure Boot) + memfd shared memory.
    // Note: QEMU forbids specifying both `-accel kvm` and `-machine accel=kvm`.
    args.extend(["-name".into(), config.name.clone()]);
    args.extend(["-accel".into(), "kvm".into()]);
    args.extend(["-cpu".into(), "host".into()]);
    let machine = if secure_boot {
        "q35,smm=on,memory-backend=mem"
    } else {
        "q35,memory-backend=mem"
    };
    args.extend(["-machine".into(), machine.into()]);
    if secure_boot {
        args.extend([
            "-global".into(),
            "driver=cfi.pflash01,property=secure,value=on".into(),
        ]);
        args.extend(["-global".into(), "ICH9-LPC.disable_s3=1".into()]);
    }
    args.extend([
        "-smp".into(),
        format!(
            "cpus={},sockets=1,cores={},threads=1",
            config.vcpus, config.vcpus
        ),
    ]);
    args.extend(["-m".into(), format!("{}M", config.memory_mib)]);
    args.extend([
        "-object".into(),
        format!(
            "memory-backend-memfd,id=mem,size={}M,share=on",
            config.memory_mib
        ),
    ]);

    // Accurate host-synced UTC clock without timer drift or lost-tick storms.
    args.extend(["-rtc".into(), "base=utc,clock=host".into()]);
    args.extend(["-global".into(), "kvm-pit.lost_tick_policy=discard".into()]);

    // UEFI firmware (OVMF code read-only + writable per-VM NVRAM).
    args.extend([
        "-drive".into(),
        format!(
            "if=pflash,format=raw,readonly=on,file={}",
            escape_qemu_path(&ovmf.code)
        ),
    ]);
    args.extend([
        "-drive".into(),
        format!(
            "if=pflash,format=raw,file={}",
            escape_qemu_path(&options.ovmf_vars)
        ),
    ]);

    // TPM 2.0 via supervised `swtpm` emulator (`tpm-crb` on q35).
    if tpm {
        let tpm_sock = runtime.swtpm_socket();
        args.extend([
            "-chardev".into(),
            format!("socket,id=chrtpm,path={}", escape_qemu_path(&tpm_sock)),
        ]);
        args.extend(["-tpmdev".into(), "emulator,id=tpm0,chardev=chrtpm".into()]);
        args.extend(["-device".into(), "tpm-crb,tpmdev=tpm0".into()]);
    }

    // Graphics device & display backend.
    // `drm_native_context=true` is opt-in (`GraphicsMode::NativeContext`) because
    // Flatpak apps *inside the guest* (e.g. Zen Browser) ship their own Mesa
    // runtime, which can fail Wayland `zwp_linux_dmabuf_v1::create_immed`
    // against a guest compositor (`niri`) using AMD/Intel native context modifiers.
    let hostmem = if config.memory_mib <= 4096 {
        "2G"
    } else {
        "4G"
    };
    let vga_device = match graphics_backend {
        GraphicsBackend::NativeContext => {
            format!("virtio-vga-gl,blob=true,venus=true,drm_native_context=true,hostmem={hostmem}")
        }
        GraphicsBackend::Venus => format!("virtio-vga-gl,blob=true,venus=true,hostmem={hostmem}"),
        GraphicsBackend::Virgl => "virtio-vga-gl".into(),
        GraphicsBackend::Safe2d => "virtio-vga".into(),
    };
    args.extend(["-device".into(), vga_device]);

    if options.headless {
        args.extend(["-display".into(), "none".into()]);
    } else {
        let gl_flag = if graphics_backend == GraphicsBackend::Safe2d {
            "off"
        } else {
            "on"
        };
        if options.embedded_display && caps.graphics.supports_dbus_display() {
            args.extend(["-display".into(), format!("dbus,p2p=on,gl={gl_flag}")]);
        } else {
            let display = caps.graphics.preferred_window_display().unwrap_or("gtk");
            args.extend(["-display".into(), format!("{display},gl={gl_flag}")]);
        }
        // Modern virtio input devices (replacing legacy PS/2):
        // - keyboard for raw scancodes
        // - tablet for seamless absolute cursor positioning
        // - mouse for locked relative motion (`zwp_relative_pointer_v1`)
        args.extend(["-device".into(), "virtio-keyboard-pci".into()]);
        args.extend(["-device".into(), "virtio-tablet-pci".into()]);
        args.extend(["-device".into(), "virtio-mouse-pci".into()]);
    }

    // Primary virtio-blk storage (aio=io_uring, cache.direct=on) on a dedicated
    // IOThread so disk completions never contend with virtio-gpu or D-Bus display
    // on QEMU's main event loop (BQL).
    if let Some(disk_path) = options.effective_disk.as_ref().or(config.disk.as_ref()) {
        let fmt = options
            .disk_format
            .unwrap_or_else(|| DiskFormat::from_path(disk_path));
        args.extend(["-object".into(), "iothread,id=io0".into()]);
        args.extend([
            "-drive".into(),
            format!(
                "id=disk0,if=none,format={},file={},aio=io_uring,cache.direct=on,discard=unmap,detect-zeroes=unmap",
                fmt.as_qemu_str(),
                escape_qemu_path(disk_path)
            ),
        ]);
        args.extend([
            "-device".into(),
            "virtio-blk-pci,drive=disk0,iothread=io0,bootindex=1".into(),
        ]);
    }

    // Virtio-SCSI CD-ROM (present even without an ISO so live QMP insert works).
    args.extend(["-device".into(), "virtio-scsi-pci,id=scsi0".into()]);
    if let Some(iso_path) = &config.iso {
        args.extend([
            "-drive".into(),
            format!(
                "id=cd0-media,if=none,media=cdrom,readonly=on,file={}",
                escape_qemu_path(iso_path)
            ),
        ]);
        args.extend([
            "-device".into(),
            "scsi-cd,id=cd0,bus=scsi0.0,drive=cd0-media,bootindex=2".into(),
        ]);
    } else {
        args.extend(["-device".into(), "scsi-cd,id=cd0,bus=scsi0.0".into()]);
    }

    // Audio (PipeWire virtio-sound) when graphical and PipeWire is available.
    if !options.headless && caps.pipewire_available {
        args.extend(["-audiodev".into(), "pipewire,id=snd0".into()]);
        args.extend(["-device".into(), "virtio-sound-pci,audiodev=snd0".into()]);
    }

    // Hardware RNG so Linux guests never stall on early-boot kernel entropy.
    args.extend(["-device".into(), "virtio-rng-pci".into()]);

    // Modern USB 3.0 xHCI controller for USB devices & seamless passthrough.
    args.extend(["-device".into(), "qemu-xhci,id=usb".into()]);

    // Memory ballooning so idle VMs return unused RAM.
    args.extend(["-device".into(), "virtio-balloon-pci".into()]);

    // Shared folders (vhost-user-fs-pci backed by virtiofsd).
    for (idx, folder) in config.shared_folders.iter().enumerate() {
        let sock = runtime.virtiofs_socket(&folder.tag);
        args.extend([
            "-chardev".into(),
            format!("socket,id=vfs{idx},path={}", escape_qemu_path(&sock)),
        ]);
        args.extend([
            "-device".into(),
            format!(
                "vhost-user-fs-pci,chardev=vfs{idx},tag={}",
                escape_qemu_opt(&folder.tag)
            ),
        ]);
    }

    // Networking via passt or offline (with -nodefaults, omitting netdev leaves it offline).
    // Prefer `vhost-user` when passt supports it so packets bypass QEMU's main loop (BQL).
    if config.network.online {
        let passt_sock = runtime.passt_socket();
        if caps.passt_vhost_user {
            args.extend([
                "-chardev".into(),
                format!("socket,id=net0-chr,path={}", escape_qemu_path(&passt_sock)),
            ]);
            args.extend([
                "-netdev".into(),
                "vhost-user,id=net0,chardev=net0-chr".into(),
            ]);
        } else {
            args.extend([
                "-netdev".into(),
                format!(
                    "stream,id=net0,server=off,addr.type=unix,addr.path={}",
                    escape_qemu_path(&passt_sock)
                ),
            ]);
        }
        args.extend(["-device".into(), "virtio-net-pci,netdev=net0".into()]);
    }

    // QMP control socket.
    args.extend([
        "-qmp".into(),
        format!(
            "unix:{},server=on,wait=off",
            escape_qemu_path(&runtime.qmp_socket())
        ),
    ]);

    // Serial console socket + log file so `--tail` always has full boot output.
    args.extend([
        "-chardev".into(),
        format!(
            "socket,id=serial0,path={},server=on,wait=off,logfile={},logappend=on",
            escape_qemu_path(&runtime.serial_socket()),
            escape_qemu_path(&runtime.serial_log_file())
        ),
    ]);
    args.extend(["-serial".into(), "chardev:serial0".into()]);

    // QEMU Guest Agent virtio-serial channel.
    args.extend(["-device".into(), "virtio-serial-pci".into()]);
    args.extend([
        "-chardev".into(),
        format!(
            "socket,id=qga0,path={},server=on,wait=off",
            escape_qemu_path(&runtime.qga_socket())
        ),
    ]);
    args.extend([
        "-device".into(),
        "virtserialport,chardev=qga0,name=org.qemu.guest_agent.0".into(),
    ]);

    // User escape hatch.
    args.extend(config.extra_qemu_args.iter().cloned());

    Ok(QemuCommandSpec {
        program: qemu.path.clone(),
        args,
        graphics_backend,
        secure_boot,
        tpm,
    })
}

/// Build arguments for `swtpm` TPM 2.0 emulator helper process.
pub fn build_swtpm_args(tpm_state_dir: &Path, runtime: &RuntimePaths) -> Vec<String> {
    vec![
        "socket".into(),
        "--tpmstate".into(),
        format!("dir={}", tpm_state_dir.display()),
        "--ctrl".into(),
        format!("type=unixio,path={}", runtime.swtpm_socket().display()),
        "--tpm2".into(),
        "--log".into(),
        "level=0".into(),
    ]
}

/// Build arguments for `passt` rootless user-mode networking.
///
/// When `vhost_user` is `true`, passes `--vhost-user` so `passt` maps guest
/// memory directly and bypasses QEMU's main event loop (BQL).
pub fn build_passt_args(
    config: &VmConfig,
    runtime: &RuntimePaths,
    vhost_user: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if vhost_user {
        args.push("--vhost-user".into());
    }
    args.extend([
        "--foreground".into(),
        "--quiet".into(),
        "--socket".into(),
        runtime.passt_socket().display().to_string(),
    ]);

    for pf in &config.network.port_forwards {
        let flag = match pf.protocol {
            PortProtocol::Tcp => "-t",
            PortProtocol::Udp => "-u",
        };
        args.push(flag.into());
        args.push(format!("{}:{}", pf.host_port, pf.guest_port));
    }

    args
}

/// Build arguments for a `virtiofsd` shared-folder helper process.
pub fn build_virtiofsd_args(folder: &SharedFolder, runtime: &RuntimePaths) -> Vec<String> {
    let mut args = vec![
        "--socket-path".into(),
        runtime.virtiofs_socket(&folder.tag).display().to_string(),
        "--shared-dir".into(),
        folder.host_path.display().to_string(),
        "--sandbox".into(),
        "none".into(),
    ];
    if folder.readonly {
        args.push("--readonly".into());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CreationMode, PortForward};
    use crate::paths::StorageLayout;
    use crate::probe::{BinaryInfo, GraphicsCapabilities, KvmStatus, OvmfFirmware};

    fn fake_caps(venus: bool, virgl: bool) -> HostCapabilities {
        let gl_help = if venus {
            Some("blob=<bool>\nvenus=<bool>\n")
        } else if virgl {
            Some("blob=<bool>\n")
        } else {
            None
        };
        let display_help = Some("Available display backend types:\nnone\ngtk\nsdl\n");

        HostCapabilities {
            kvm: KvmStatus {
                path: PathBuf::from("/dev/kvm"),
                exists: true,
                accessible: true,
            },
            qemu: Some(BinaryInfo {
                path: PathBuf::from("/usr/bin/qemu-system-x86_64"),
                version: Some("QEMU 11.1.2".into()),
            }),
            qemu_img: Some(BinaryInfo {
                path: PathBuf::from("/usr/bin/qemu-img"),
                version: None,
            }),
            virtiofsd: Some(BinaryInfo {
                path: PathBuf::from("/usr/libexec/virtiofsd"),
                version: None,
            }),
            passt: Some(BinaryInfo {
                path: PathBuf::from("/usr/bin/passt"),
                version: None,
            }),
            passt_vhost_user: true,
            swtpm: Some(BinaryInfo {
                path: PathBuf::from("/usr/bin/swtpm"),
                version: None,
            }),
            ovmf: Some(OvmfFirmware {
                code: PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.fd"),
                vars_template: PathBuf::from("/usr/share/edk2/ovmf/OVMF_VARS.fd"),
                secure_boot: false,
                enrolled_keys: false,
            }),
            ovmf_secure_boot: Some(OvmfFirmware {
                code: PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd"),
                vars_template: PathBuf::from("/usr/share/edk2/ovmf/OVMF_VARS.secboot.fd"),
                secure_boot: true,
                enrolled_keys: true,
            }),
            pipewire_available: true,
            resources: crate::probe::HostResources::default(),
            graphics: GraphicsCapabilities::from_qemu_probe(gl_help, display_help),
        }
    }

    #[test]
    fn qemu_args_cover_venus_virgl_2d_and_headless() {
        let layout = StorageLayout::with_roots("/data", "/state");
        let rt = layout.runtime_paths("mercury").unwrap();
        let mut cfg = VmConfig::new("mercury", CreationMode::BootDiskImage);
        cfg.disk = Some(PathBuf::from("/data/vms/mercury/disk.qcow2"));

        let opts = LaunchOptions {
            ovmf_vars: PathBuf::from("/data/vms/mercury/ovmf_vars.fd"),
            ..Default::default()
        };

        // Venus auto: uses `-accel kvm` + `-machine q35,smm=on,memory-backend=mem` + TPM 2.0 + virtio-rng
        let spec = build_qemu_command(&cfg, &fake_caps(true, true), &rt, &opts).unwrap();
        assert_eq!(spec.graphics_backend, GraphicsBackend::Venus);
        assert!(spec.secure_boot);
        assert!(spec.tpm);
        assert!(spec.args.contains(&"-nodefaults".into()));
        assert!(spec.args.contains(&"q35,smm=on,memory-backend=mem".into()));
        assert!(
            spec.args
                .contains(&"driver=cfi.pflash01,property=secure,value=on".into())
        );
        assert!(spec.args.contains(&"tpm-crb,tpmdev=tpm0".into()));
        assert!(spec.args.contains(&"virtio-rng-pci".into()));
        assert!(spec.args.contains(&"qemu-xhci,id=usb".into()));
        assert!(!spec.args.iter().any(|a| a.contains("accel=kvm")));
        assert!(
            spec.args
                .contains(&"virtio-vga-gl,blob=true,venus=true,hostmem=2G".into())
        );
        assert!(
            spec.args
                .contains(&"cpus=4,sockets=1,cores=4,threads=1".into())
        );
        assert!(spec.args.contains(&"iothread,id=io0".into()));
        assert!(
            spec.args
                .contains(&"virtio-blk-pci,drive=disk0,iothread=io0,bootindex=1".into())
        );
        assert!(spec.args.contains(&"gtk,gl=on".into()));
        assert!(spec.args.contains(&"virtio-keyboard-pci".into()));
        assert!(spec.args.contains(&"virtio-tablet-pci".into()));
        assert!(
            spec.args
                .contains(&"memory-backend-memfd,id=mem,size=4096M,share=on".into())
        );
        assert!(spec.args.iter().any(|a| a.contains("aio=io_uring")));
        assert!(spec.args.iter().any(|a| a.contains("discard=unmap")));
        assert!(
            spec.args
                .contains(&"vhost-user,id=net0,chardev=net0-chr".into())
        );
        assert!(spec.args.contains(&"virtio-balloon-pci".into()));
        assert!(spec.args.contains(&"pipewire,id=snd0".into()));

        // Opt-in `GraphicsMode::NativeContext` enables `drm_native_context=true`
        let mut native_cfg = cfg.clone();
        native_cfg.graphics = GraphicsMode::NativeContext;
        native_cfg.memory_mib = 8192;
        let spec = build_qemu_command(&native_cfg, &fake_caps(true, true), &rt, &opts).unwrap();
        assert_eq!(spec.graphics_backend, GraphicsBackend::NativeContext);
        assert!(spec.args.contains(
            &"virtio-vga-gl,blob=true,venus=true,drm_native_context=true,hostmem=4G".into()
        ));

        // Legacy passt without `--vhost-user` falls back to `-netdev stream`
        let mut legacy_net_caps = fake_caps(true, true);
        legacy_net_caps.passt_vhost_user = false;
        let spec = build_qemu_command(&cfg, &legacy_net_caps, &rt, &opts).unwrap();
        assert!(
            spec.args
                .iter()
                .any(|a| a.starts_with("stream,id=net0,server=off,addr.type=unix"))
        );

        // Virgl fallback
        let spec = build_qemu_command(&cfg, &fake_caps(false, true), &rt, &opts).unwrap();
        assert_eq!(spec.graphics_backend, GraphicsBackend::Virgl);
        assert!(spec.args.contains(&"virtio-vga-gl".into()));
        assert!(spec.args.contains(&"gtk,gl=on".into()));

        // Safe 2D override
        let safe_opts = LaunchOptions {
            safe_2d: true,
            ..opts.clone()
        };
        let spec = build_qemu_command(&cfg, &fake_caps(true, true), &rt, &safe_opts).unwrap();
        assert_eq!(spec.graphics_backend, GraphicsBackend::Safe2d);
        assert!(spec.args.contains(&"virtio-vga".into()));
        assert!(spec.args.contains(&"gtk,gl=off".into()));

        // Headless forces Safe2d (`virtio-vga`) alongside `-display none` and skips audio
        let headless_opts = LaunchOptions {
            headless: true,
            ..opts.clone()
        };
        let spec = build_qemu_command(&cfg, &fake_caps(true, true), &rt, &headless_opts).unwrap();
        assert_eq!(spec.graphics_backend, GraphicsBackend::Safe2d);
        assert!(spec.args.contains(&"virtio-vga".into()));
        assert!(!spec.args.iter().any(|a| a.contains("virtio-vga-gl")));
        assert!(spec.args.contains(&"none".into()));
        assert!(!spec.args.iter().any(|a| a.contains("pipewire")));

        // Embedded D-Bus display uses `-display dbus,p2p=on,gl=on` + virtio-mouse-pci
        let mut dbus_caps = fake_caps(true, true);
        dbus_caps.graphics.display_backends.push("dbus".into());
        let embedded_opts = LaunchOptions {
            embedded_display: true,
            ..opts
        };
        let spec = build_qemu_command(&cfg, &dbus_caps, &rt, &embedded_opts).unwrap();
        assert_eq!(spec.graphics_backend, GraphicsBackend::Venus);
        assert!(spec.args.contains(&"dbus,p2p=on,gl=on".into()));
        assert!(spec.args.contains(&"virtio-keyboard-pci".into()));
        assert!(spec.args.contains(&"virtio-tablet-pci".into()));
        assert!(spec.args.contains(&"virtio-mouse-pci".into()));
    }

    #[test]
    fn qemu_args_escape_commas_and_cover_offline_shared_folders_iso_and_extra_args() {
        let layout = StorageLayout::with_roots("/data", "/state");
        let rt = layout.runtime_paths("testvm").unwrap();
        let mut cfg = VmConfig::new("testvm", CreationMode::LiveIso);
        cfg.iso = Some(PathBuf::from("/isos/fedora,42.iso"));
        cfg.network.online = false;
        cfg.shared_folders.push(SharedFolder {
            host_path: PathBuf::from("/home/user/src"),
            tag: "src".into(),
            readonly: true,
        });
        cfg.extra_qemu_args = vec!["-d".into(), "guest_errors".into()];

        let opts = LaunchOptions {
            ovmf_vars: PathBuf::from("/state/testvm/ovmf_vars.fd"),
            ..Default::default()
        };

        let spec = build_qemu_command(&cfg, &fake_caps(true, true), &rt, &opts).unwrap();
        assert!(!spec.args.iter().any(|a| a.contains("passt.sock")));
        assert!(!spec.args.iter().any(|a| a.contains("virtio-net-pci")));
        assert!(
            spec.args
                .iter()
                .any(|a| a.contains("vhost-user-fs-pci,chardev=vfs0,tag=src"))
        );
        assert!(
            spec.args
                .iter()
                .any(|a| a.contains("file=/isos/fedora,,42.iso"))
        );
        assert_eq!(
            &spec.args[spec.args.len() - 2..],
            &["-d".to_owned(), "guest_errors".to_owned()]
        );

        let vfs_args = build_virtiofsd_args(&cfg.shared_folders[0], &rt);
        assert!(vfs_args.contains(&"--readonly".into()));
        assert!(vfs_args.contains(&"/state/testvm/virtiofs-src.sock".into()));
    }

    #[test]
    fn passt_args_include_socket_and_port_forwards() {
        let layout = StorageLayout::with_roots("/data", "/state");
        let rt = layout.runtime_paths("netvm").unwrap();
        let mut cfg = VmConfig::new("netvm", CreationMode::BootDiskImage);
        cfg.disk = Some(PathBuf::from("/tmp/disk.img"));
        cfg.network.port_forwards = vec![
            PortForward {
                host_port: 2222,
                guest_port: 22,
                protocol: PortProtocol::Tcp,
            },
            PortForward {
                host_port: 5353,
                guest_port: 53,
                protocol: PortProtocol::Udp,
            },
        ];

        let args = build_passt_args(&cfg, &rt, true);
        assert!(args.contains(&"--vhost-user".into()));
        assert!(args.contains(&"/state/netvm/passt.sock".into()));
        assert!(args.windows(2).any(|w| w == ["-t", "2222:22"]));
        assert!(args.windows(2).any(|w| w == ["-u", "5353:53"]));

        let legacy_args = build_passt_args(&cfg, &rt, false);
        assert!(!legacy_args.contains(&"--vhost-user".into()));
        assert!(legacy_args.contains(&"/state/netvm/passt.sock".into()));
    }
}
