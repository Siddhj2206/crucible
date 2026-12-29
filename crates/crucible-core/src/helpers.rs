//! Launch options and helper process argument builders (`passt`, `swtpm`, `virtiofsd`).

use std::path::PathBuf;

use crate::config::{PortProtocol, SharedFolder, VmConfig};
use crate::paths::RuntimePaths;

/// Launch-time overrides for a VM invocation.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// Run without a graphical display (`--headless`, no PipeWire audio).
    pub headless: bool,
    /// Force safe 2D graphics, bypassing 3D Virgl2/Venus acceleration.
    pub safe_2d: bool,
    /// Effective primary disk path (e.g. persistent `disk.img` or `overlay.img`).
    pub effective_disk: Option<PathBuf>,
    /// Path to the writable per-VM UEFI NVRAM vars file.
    pub ovmf_vars: PathBuf,
    /// Directory where `swtpm` stores TPM 2.0 state (defaults to runtime ephemeral
    /// TPM dir if `None`).
    pub tpm_state_dir: Option<PathBuf>,
}

/// Build arguments for `swtpm` TPM 2.0 emulator helper process.
pub fn build_swtpm_args(tpm_state_dir: &std::path::Path, runtime: &RuntimePaths) -> Vec<String> {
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

/// Build arguments for `passt --vhost-user` rootless user-mode networking.
pub fn build_passt_args(config: &VmConfig, runtime: &RuntimePaths) -> Vec<String> {
    let mut args = vec![
        "--vhost-user".into(),
        "--foreground".into(),
        "--quiet".into(),
        "--socket".into(),
        runtime.passt_socket().display().to_string(),
    ];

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
    use crate::config::{CreationMode, NetworkConfig, PortForward, VmConfig};
    use crate::paths::StorageLayout;

    #[test]
    fn passt_args_include_vhost_user_socket_and_port_forwards() {
        let mut cfg = VmConfig::new("netvm", CreationMode::LiveIso);
        cfg.iso = Some(PathBuf::from("/tmp/f.iso"));
        cfg.network = NetworkConfig {
            online: true,
            port_forwards: vec![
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
            ],
        };
        let layout = StorageLayout::with_roots(PathBuf::from("/data"), PathBuf::from("/state"));
        let rt = layout.runtime_paths("netvm").unwrap();
        let args = build_passt_args(&cfg, &rt);
        assert!(args.contains(&"--vhost-user".into()));
        assert!(args.contains(&"/state/netvm/passt.sock".into()));
        assert!(args.contains(&"2222:22".into()));
        assert!(args.contains(&"5353:53".into()));
    }
}
