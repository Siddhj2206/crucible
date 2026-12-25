//! `vm.toml` schema, validation, and persistence.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::error::{Error, Result};
use crate::paths::validate_vm_name;

/// Default vCPU count for newly created VMs.
pub const DEFAULT_VCPUS: u32 = 4;

/// Default RAM allocation in MiB for newly created VMs (4 GiB).
pub const DEFAULT_MEMORY_MIB: u64 = 4096;

/// Minimum allowed RAM allocation in MiB.
pub const MIN_MEMORY_MIB: u64 = 256;

/// How a VM was created / how its storage is managed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CreationMode {
    /// Persistent sparse `qcow2` disk installed from an ISO image.
    #[default]
    InstallFromIso,
    /// Boot an existing disk image (e.g. BuildStream `.img`/`.qcow2`), typically
    /// via an ephemeral `qcow2` overlay.
    BootDiskImage,
    /// Throwaway live ISO boot with no persistent disk.
    LiveIso,
}

/// Three-state toggle for optional modern VM hardware features (Secure Boot,
/// TPM 2.0) so Linux VMs work out of the box when the host supports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeatureMode {
    /// Enable automatically when the host provides the required firmware/helper,
    /// otherwise boot cleanly without it.
    #[default]
    Auto,
    /// Require the feature; fail launch with an actionable error if unavailable.
    #[serde(rename = "on")]
    Enabled,
    /// Explicitly disable the feature.
    #[serde(rename = "off")]
    Disabled,
}

impl FeatureMode {
    /// Short human-readable label for UI controls and CLI output.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Enabled => "On",
            Self::Disabled => "Off",
        }
    }
}

/// Auto-detected Linux OS profile derived from an ISO or disk image filename
/// to pre-fill GNOME Boxes-style smart defaults without requiring libosinfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsProfile {
    /// Human-readable OS family name (e.g. `"Fedora"`, `"Mercury OS"`, `"Linux"`).
    pub display_name: &'static str,
    /// Minimum recommended vCPUs.
    pub recommended_vcpus: u32,
    /// Minimum recommended RAM in MiB.
    pub recommended_memory_mib: u64,
    /// Recommended sparse disk size in GiB for `install-from-iso`.
    pub recommended_disk_gib: u64,
    /// Recommended Secure Boot mode.
    pub secure_boot: FeatureMode,
    /// Recommended TPM 2.0 mode.
    pub tpm: FeatureMode,
}

/// Detect an [`OsProfile`] from an ISO or disk image path using filename heuristics.
pub fn detect_os_profile(path: &Path) -> OsProfile {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if name.contains("mercury") {
        OsProfile {
            display_name: "Mercury OS",
            recommended_vcpus: 4,
            recommended_memory_mib: 6144,
            recommended_disk_gib: 32,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("fedora") || name.contains("silverblue") || name.contains("kinoite") {
        OsProfile {
            display_name: "Fedora Linux",
            recommended_vcpus: 4,
            recommended_memory_mib: 4096,
            recommended_disk_gib: 40,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("bazzite") || name.contains("aurora") || name.contains("bluefin") {
        OsProfile {
            display_name: "Universal Blue",
            recommended_vcpus: 4,
            recommended_memory_mib: 8192,
            recommended_disk_gib: 64,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("ubuntu") || name.contains("kubuntu") || name.contains("pop-os") {
        OsProfile {
            display_name: "Ubuntu Linux",
            recommended_vcpus: 4,
            recommended_memory_mib: 4096,
            recommended_disk_gib: 40,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("cachyos") {
        OsProfile {
            display_name: "CachyOS",
            recommended_vcpus: 4,
            recommended_memory_mib: 4096,
            recommended_disk_gib: 40,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("arch") || name.contains("endeavour") || name.contains("manjaro") {
        OsProfile {
            display_name: "Arch Linux",
            recommended_vcpus: 4,
            recommended_memory_mib: 4096,
            recommended_disk_gib: 32,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("nixos") {
        OsProfile {
            display_name: "NixOS",
            recommended_vcpus: 4,
            recommended_memory_mib: 6144,
            recommended_disk_gib: 48,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("debian") {
        OsProfile {
            display_name: "Debian",
            recommended_vcpus: 4,
            recommended_memory_mib: 4096,
            recommended_disk_gib: 32,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("opensuse") || name.contains("tumbleweed") || name.contains("aeon") {
        OsProfile {
            display_name: "openSUSE",
            recommended_vcpus: 4,
            recommended_memory_mib: 4096,
            recommended_disk_gib: 40,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else if name.contains("alpine") {
        OsProfile {
            display_name: "Alpine Linux",
            recommended_vcpus: 2,
            recommended_memory_mib: 1024,
            recommended_disk_gib: 16,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    } else {
        OsProfile {
            display_name: "Linux",
            recommended_vcpus: DEFAULT_VCPUS,
            recommended_memory_mib: DEFAULT_MEMORY_MIB,
            recommended_disk_gib: 32,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
        }
    }
}

/// Requested graphics acceleration mode in `vm.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GraphicsMode {
    /// Probe host capabilities at launch and pick Venus -> Virgl -> 2D.
    #[default]
    Auto,
    /// Vulkan Venus (`virtio-vga-gl,blob=true,venus=true`).
    Venus,
    /// DRM native context + Venus (`virtio-vga-gl,blob=true,venus=true,drm_native_context=true`).
    /// Opt-in: delivers near-native OpenGL/Vulkan via native guest Mesa drivers,
    /// but can break Wayland DMA-BUF `create_immed` for Flatpak apps inside the
    /// guest when the Flatpak runtime's Mesa differs from the guest compositor's.
    NativeContext,
    /// OpenGL Virgl (`virtio-vga-gl`).
    Virgl,
    /// Safe 2D fallback (`virtio-vga`).
    #[serde(rename = "2d")]
    Safe2d,
}

/// Host directory exposed to the guest via `virtiofsd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFolder {
    /// Absolute or host-relative path on the host filesystem.
    pub host_path: PathBuf,
    /// Mount tag visible inside the guest (`mount -t virtiofs <tag> <mnt>`).
    pub tag: String,
    /// Whether the guest sees the folder as read-only.
    #[serde(default)]
    pub readonly: bool,
}

/// Transport protocol for a `passt` port forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    /// TCP port forward.
    #[default]
    Tcp,
    /// UDP port forward.
    Udp,
}

/// Host-to-guest port forward rule for `passt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForward {
    /// Port bound on the host (`127.0.0.1` by default in `passt`).
    pub host_port: u16,
    /// Destination port inside the guest.
    pub guest_port: u16,
    /// Transport protocol (`tcp` or `udp`).
    #[serde(default)]
    pub protocol: PortProtocol,
}

/// Networking configuration for a VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Whether the VM has user-mode networking enabled via `passt`.
    #[serde(default = "default_true")]
    pub online: bool,
    /// Host-to-guest port forwarding rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub port_forwards: Vec<PortForward>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            online: true,
            port_forwards: Vec::new(),
        }
    }
}

/// Persistent VM definition stored in `~/.local/share/crucible/vms/<name>/vm.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmConfig {
    /// Unique VM name (matches its directory name).
    pub name: String,
    /// Creation / storage mode.
    #[serde(default)]
    pub mode: CreationMode,
    /// Number of virtual CPUs.
    #[serde(default = "default_vcpus")]
    pub vcpus: u32,
    /// Guest RAM in MiB.
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u64,
    /// Primary disk or backing image path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<PathBuf>,
    /// Attached ISO image path (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<PathBuf>,
    /// Requested graphics mode (`auto`, `venus`, `virgl`, `2d`).
    #[serde(default)]
    pub graphics: GraphicsMode,
    /// UEFI Secure Boot policy (`auto`, `on`, `off`). Defaults to `auto`.
    #[serde(default)]
    pub secure_boot: FeatureMode,
    /// Emulated TPM 2.0 (`swtpm` + `tpm-crb`) policy (`auto`, `on`, `off`). Defaults to `auto`.
    #[serde(default)]
    pub tpm: FeatureMode,
    /// Host directories shared with the guest via `virtiofsd`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_folders: Vec<SharedFolder>,
    /// Networking configuration (`passt`).
    #[serde(default)]
    pub network: NetworkConfig,
    /// Escape-hatch extra arguments appended to the QEMU invocation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_qemu_args: Vec<String>,
}

impl VmConfig {
    /// Create a new [`VmConfig`] with sensible max-perf defaults.
    pub fn new(name: impl Into<String>, mode: CreationMode) -> Self {
        Self {
            name: name.into(),
            mode,
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            disk: None,
            iso: None,
            graphics: GraphicsMode::Auto,
            secure_boot: FeatureMode::Auto,
            tpm: FeatureMode::Auto,
            shared_folders: Vec::new(),
            network: NetworkConfig::default(),
            extra_qemu_args: Vec::new(),
        }
    }

    /// Validate all structural invariants of this configuration.
    pub fn validate(&self) -> Result<()> {
        validate_vm_name(&self.name)?;

        if self.vcpus == 0 {
            return Err(Error::Validation("vcpus must be at least 1".into()));
        }

        if self.memory_mib < MIN_MEMORY_MIB {
            return Err(Error::Validation(format!(
                "memory_mib must be at least {MIN_MEMORY_MIB} MiB (got {})",
                self.memory_mib
            )));
        }

        match self.mode {
            CreationMode::LiveIso => {
                if self.iso.is_none() {
                    return Err(Error::Validation(
                        "live-iso VM requires an 'iso' path".into(),
                    ));
                }
                if self.disk.is_some() {
                    return Err(Error::Validation(
                        "live-iso VM must not configure a persistent 'disk'".into(),
                    ));
                }
            }
            CreationMode::BootDiskImage => {
                if self.disk.is_none() {
                    return Err(Error::Validation(
                        "boot-disk-image VM requires a 'disk' path".into(),
                    ));
                }
            }
            CreationMode::InstallFromIso => {
                if self.disk.is_none() {
                    return Err(Error::Validation(
                        "install-from-iso VM requires a 'disk' path".into(),
                    ));
                }
            }
        }

        let mut seen_tags = HashSet::new();
        for folder in &self.shared_folders {
            validate_virtiofs_tag(&folder.tag)?;
            if folder.host_path.as_os_str().is_empty() {
                return Err(Error::Validation(format!(
                    "shared folder '{}' must have a non-empty host_path",
                    folder.tag
                )));
            }
            if !seen_tags.insert(folder.tag.as_str()) {
                return Err(Error::Validation(format!(
                    "duplicate shared folder tag '{}'",
                    folder.tag
                )));
            }
        }

        let mut seen_ports = HashSet::new();
        for pf in &self.network.port_forwards {
            if pf.host_port == 0 || pf.guest_port == 0 {
                return Err(Error::Validation(
                    "port_forwards host_port and guest_port must be non-zero".into(),
                ));
            }
            if !seen_ports.insert((pf.protocol, pf.host_port)) {
                return Err(Error::Validation(format!(
                    "duplicate {:?} port forward for host_port {}",
                    pf.protocol, pf.host_port
                )));
            }
        }

        Ok(())
    }

    /// Serialize this configuration to pretty, human-readable TOML.
    pub fn to_toml_string(&self) -> Result<String> {
        self.validate()?;
        Ok(toml::to_string_pretty(self)?)
    }

    /// Parse and validate a `vm.toml` string.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(input).map_err(|source| Error::TomlParse {
            path: PathBuf::from("<memory>"),
            source,
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load and validate a `vm.toml` file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        let cfg: Self = toml::from_str(&raw).map_err(|source| Error::TomlParse {
            path: path.to_path_buf(),
            source,
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Additional validation enforced when initially creating a VM (before
    /// installation media can be ejected).
    pub fn validate_for_creation(&self) -> Result<()> {
        self.validate()?;
        if self.mode == CreationMode::InstallFromIso && self.iso.is_none() {
            return Err(Error::Validation(
                "install-from-iso VM requires an '--iso' installation image at creation".into(),
            ));
        }
        Ok(())
    }

    /// Validate and atomically write this configuration to `path` using a
    /// unique temporary file in the destination directory (symlink-safe).
    pub fn save(&self, path: &Path) -> Result<()> {
        let content = self.to_toml_string()?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        let mut tmp = NamedTempFile::new_in(parent).map_err(|e| Error::io(parent, e))?;
        tmp.write_all(content.as_bytes())
            .map_err(|e| Error::io(tmp.path(), e))?;
        tmp.as_file()
            .sync_all()
            .map_err(|e| Error::io(tmp.path(), e))?;
        tmp.persist(path).map_err(|e| Error::io(path, e.error))?;
        Ok(())
    }
}

fn validate_virtiofs_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag.len() > 36 {
        return Err(Error::Validation(format!(
            "shared folder tag '{tag}' must be 1..=36 characters"
        )));
    }
    if !tag
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(Error::Validation(format!(
            "shared folder tag '{tag}' may contain only ASCII letters, digits, '-', '_' and '.'"
        )));
    }
    Ok(())
}

const fn default_true() -> bool {
    true
}

const fn default_vcpus() -> u32 {
    DEFAULT_VCPUS
}

const fn default_memory_mib() -> u64 {
    DEFAULT_MEMORY_MIB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_vm_toml_uses_sensible_defaults() {
        let parsed =
            VmConfig::from_toml_str("name = \"mercury\"\ndisk = \"/tmp/disk.qcow2\"").unwrap();
        assert_eq!(parsed.name, "mercury");
        assert_eq!(parsed.mode, CreationMode::InstallFromIso);
        assert_eq!(parsed.vcpus, DEFAULT_VCPUS);
        assert_eq!(parsed.memory_mib, DEFAULT_MEMORY_MIB);
        assert_eq!(parsed.graphics, GraphicsMode::Auto);
        assert!(parsed.network.online);
        assert!(parsed.shared_folders.is_empty());
        assert!(parsed.extra_qemu_args.is_empty());
    }

    #[test]
    fn full_config_round_trips_through_toml_and_disk() {
        let mut cfg = VmConfig::new("mercury-dev", CreationMode::BootDiskImage);
        cfg.vcpus = 6;
        cfg.memory_mib = 8192;
        cfg.disk = Some(PathBuf::from("/var/home/sid/mercury/disk.img"));
        cfg.iso = Some(PathBuf::from("/var/home/sid/Downloads/fedora.iso"));
        cfg.graphics = GraphicsMode::Safe2d;
        cfg.shared_folders.push(SharedFolder {
            host_path: PathBuf::from("/var/home/sid/Projects"),
            tag: "projects".into(),
            readonly: true,
        });
        cfg.network.port_forwards.push(PortForward {
            host_port: 2222,
            guest_port: 22,
            protocol: PortProtocol::Tcp,
        });
        cfg.extra_qemu_args = vec!["-d".into(), "guest_errors".into()];

        let toml_str = cfg.to_toml_string().unwrap();
        assert!(toml_str.contains(r#"mode = "boot-disk-image""#));
        assert!(toml_str.contains(r#"graphics = "2d""#));

        let reparsed = VmConfig::from_toml_str(&toml_str).unwrap();
        assert_eq!(reparsed, cfg);

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vm.toml");
        cfg.save(&path).unwrap();
        let loaded = VmConfig::load(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn validation_catches_invalid_fields() {
        let mut live_no_iso = VmConfig::new("demo", CreationMode::LiveIso);
        assert!(live_no_iso.validate().is_err());
        live_no_iso.iso = Some(PathBuf::from("/tmp/live.iso"));
        assert!(live_no_iso.validate().is_ok());

        let mut live_with_disk = live_no_iso.clone();
        live_with_disk.disk = Some(PathBuf::from("/tmp/disk.qcow2"));
        assert!(live_with_disk.validate().is_err());

        let mut install_no_iso = VmConfig::new("inst", CreationMode::InstallFromIso);
        install_no_iso.disk = Some(PathBuf::from("/tmp/inst.qcow2"));
        // Valid after ISO is ejected, but invalid at creation time.
        assert!(install_no_iso.validate().is_ok());
        assert!(install_no_iso.validate_for_creation().is_err());

        let mut bad_cpu = live_no_iso.clone();
        bad_cpu.vcpus = 0;
        assert!(bad_cpu.validate().is_err());

        let mut bad_mem = live_no_iso.clone();
        bad_mem.memory_mib = 128;
        assert!(bad_mem.validate().is_err());

        let mut dup_tag = live_no_iso.clone();
        dup_tag.shared_folders = vec![
            SharedFolder {
                host_path: PathBuf::from("/tmp/a"),
                tag: "share".into(),
                readonly: false,
            },
            SharedFolder {
                host_path: PathBuf::from("/tmp/b"),
                tag: "share".into(),
                readonly: true,
            },
        ];
        assert!(dup_tag.validate().is_err());

        let mut bad_port = live_no_iso.clone();
        bad_port.network.port_forwards.push(PortForward {
            host_port: 0,
            guest_port: 22,
            protocol: PortProtocol::Tcp,
        });
        assert!(bad_port.validate().is_err());

        let mut dup_port = live_no_iso;
        dup_port.network.port_forwards = vec![
            PortForward {
                host_port: 8080,
                guest_port: 80,
                protocol: PortProtocol::Tcp,
            },
            PortForward {
                host_port: 8080,
                guest_port: 8080,
                protocol: PortProtocol::Tcp,
            },
        ];
        assert!(dup_port.validate().is_err());
    }
}
