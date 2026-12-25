//! Host virtualization capability probing.
//!
//! Produces a structured [`HostCapabilities`] report used by both the CLI
//! (`crucible doctor --json`, QEMU command assembly) and the GUI.

use std::env;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::{FeatureMode, GraphicsMode};
use crate::error::{Error, Result};

const KVM_DEVICE_PATH: &str = "/dev/kvm";

const EXTRA_VIRTIOFSD_PATHS: &[&str] = &[
    "/app/libexec/virtiofsd",
    "/usr/libexec/virtiofsd",
    "/usr/lib/virtiofsd",
    "/usr/lib/qemu/virtiofsd",
    "/usr/lib64/virtiofsd",
];

const EXTRA_SWTPM_PATHS: &[&str] = &["/app/bin/swtpm", "/usr/bin/swtpm", "/usr/libexec/swtpm"];

const WELL_KNOWN_OVMF_PAIRS: &[(&str, &str)] = &[
    (
        "/usr/share/edk2/ovmf/OVMF_CODE.fd",
        "/usr/share/edk2/ovmf/OVMF_VARS.fd",
    ),
    (
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_VARS_4M.fd",
    ),
    (
        "/usr/share/OVMF/OVMF_CODE.fd",
        "/usr/share/OVMF/OVMF_VARS.fd",
    ),
    (
        "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
        "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    ),
    (
        "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
        "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd",
    ),
];

const WELL_KNOWN_OVMF_SECURE_BOOT_PAIRS: &[(&str, &str)] = &[
    (
        "/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd",
        "/usr/share/edk2/ovmf/OVMF_VARS.secboot.fd",
    ),
    (
        "/usr/share/OVMF/OVMF_CODE_4M.secboot.fd",
        "/usr/share/OVMF/OVMF_VARS_4M.ms.fd",
    ),
    (
        "/usr/share/OVMF/OVMF_CODE_4M.ms.fd",
        "/usr/share/OVMF/OVMF_VARS_4M.ms.fd",
    ),
    (
        "/usr/share/OVMF/OVMF_CODE.secboot.fd",
        "/usr/share/OVMF/OVMF_VARS.ms.fd",
    ),
    (
        "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd",
        "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    ),
    (
        "/usr/share/edk2-ovmf/x64/OVMF_CODE.secboot.fd",
        "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd",
    ),
];

/// Host CPU and RAM resources used to choose safe default VM sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostResources {
    /// Logical host CPU threads available.
    pub cpus: u32,
    /// Total host physical memory in MiB.
    pub memory_mib: u64,
}

impl Default for HostResources {
    fn default() -> Self {
        Self {
            cpus: 4,
            memory_mib: 16384,
        }
    }
}

impl HostResources {
    /// Probe the host's CPU count and `/proc/meminfo` total RAM.
    pub fn probe() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4)
            .max(1);
        let memory_mib = read_host_memory_mib().unwrap_or(16384);
        Self { cpus, memory_mib }
    }

    /// Recommend a responsive default vCPU count (half of host threads, clamped to 2..=8).
    pub fn recommended_vcpus(self) -> u32 {
        (self.cpus / 2).clamp(2, 8).min(self.cpus.max(1))
    }

    /// Recommend a safe default RAM size in MiB (quarter of host RAM, clamped to 4..=8 GiB
    /// when the host has enough memory, rounded to whole GiB).
    pub fn recommended_memory_mib(self) -> u64 {
        let max_safe = (self.memory_mib / 2).max(1024);
        let target = (self.memory_mib / 4).clamp(4096, 8192).min(max_safe);
        let gib = (target / 1024).max(1);
        gib * 1024
    }
}

/// KVM kernel acceleration status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvmStatus {
    /// Device path checked (typically `/dev/kvm`).
    pub path: PathBuf,
    /// Whether the device node exists.
    pub exists: bool,
    /// Whether the current user can open the device read/write.
    pub accessible: bool,
}

/// Discovered host binary and optional version string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryInfo {
    /// Resolved path to the executable.
    pub path: PathBuf,
    /// First line of `--version` output, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Discovered UEFI (OVMF / EDK2) firmware pair for `x86_64` `q35` guests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OvmfFirmware {
    /// Read-only UEFI code flash image.
    pub code: PathBuf,
    /// Template NVRAM variables image (copied per VM to `ovmf_vars.fd`).
    pub vars_template: PathBuf,
    /// Whether this firmware requires SMM / Secure Boot.
    pub secure_boot: bool,
    /// Whether the NVRAM template ships with pre-enrolled Secure Boot keys.
    #[serde(default)]
    pub enrolled_keys: bool,
}

/// Concrete graphics acceleration backend selected for a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GraphicsBackend {
    /// Vulkan Venus (`virtio-vga-gl,blob=true,venus=true`).
    Venus,
    /// DRM native context + Venus (`virtio-vga-gl,blob=true,venus=true,drm_native_context=true`).
    NativeContext,
    /// OpenGL Virgl (`virtio-vga-gl`).
    Virgl,
    /// Safe 2D fallback (`virtio-vga`).
    #[serde(rename = "2d")]
    Safe2d,
}

/// Probed host graphics and QEMU display capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphicsCapabilities {
    /// QEMU supports `virtio-vga-gl` with `venus=true` and `blob=true`.
    pub venus: bool,
    /// QEMU supports `virtio-vga-gl` with `drm_native_context=true` and `blob=true`
    /// (allows native AMDGPU/Intel/Freedreno Mesa drivers in guest without Virgl BQL stalls).
    #[serde(default)]
    pub drm_native_context: bool,
    /// QEMU supports `virtio-vga-gl` (Virgl 3D).
    pub virgl: bool,
    /// Whether an accessible DRM render node (`/dev/dri/renderD*`) was found.
    #[serde(default)]
    pub render_node_accessible: bool,
    /// Available QEMU `-display` backends (e.g. `gtk`, `sdl`, `egl-headless`, `none`).
    pub display_backends: Vec<String>,
    /// Best graphics backend supported by this host (`venus` -> `virgl` -> `2d`).
    pub recommended: GraphicsBackend,
}

impl GraphicsCapabilities {
    /// Compute capabilities from raw QEMU `-device virtio-vga-gl,help` and
    /// `-display help` outputs.
    pub fn from_qemu_probe(virtio_vga_gl_help: Option<&str>, display_help: Option<&str>) -> Self {
        Self::from_qemu_probe_with_render_node(virtio_vga_gl_help, display_help, true)
    }

    /// Compute capabilities with explicit DRM render-node availability.
    pub fn from_qemu_probe_with_render_node(
        virtio_vga_gl_help: Option<&str>,
        display_help: Option<&str>,
        render_node_accessible: bool,
    ) -> Self {
        let virgl = virtio_vga_gl_help.is_some();
        let venus =
            virtio_vga_gl_help.is_some_and(|out| out.contains("venus=") && out.contains("blob="));
        let drm_native_context = virtio_vga_gl_help
            .is_some_and(|out| out.contains("drm_native_context=") && out.contains("blob="));
        let display_backends = display_help.map(parse_display_backends).unwrap_or_default();

        let has_gl_display = display_backends
            .iter()
            .any(|b| matches!(b.as_str(), "gtk" | "sdl" | "egl-headless" | "dbus"));

        let recommended = if render_node_accessible && venus && virgl && has_gl_display {
            GraphicsBackend::Venus
        } else if render_node_accessible && virgl && has_gl_display {
            GraphicsBackend::Virgl
        } else {
            GraphicsBackend::Safe2d
        };

        Self {
            venus,
            drm_native_context,
            virgl,
            render_node_accessible,
            display_backends,
            recommended,
        }
    }

    /// Pick the preferred external window display backend (`gtk`, then `sdl`).
    pub fn preferred_window_display(&self) -> Option<&str> {
        ["gtk", "sdl"]
            .into_iter()
            .find(|&candidate| self.display_backends.iter().any(|b| b == candidate))
    }

    /// Whether QEMU supports `-display dbus` for embedded zero-copy viewports.
    pub fn supports_dbus_display(&self) -> bool {
        self.display_backends.iter().any(|b| b == "dbus")
    }
}

/// Complete host virtualization capability report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    /// `/dev/kvm` availability and access.
    pub kvm: KvmStatus,
    /// `qemu-system-x86_64` binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qemu: Option<BinaryInfo>,
    /// `qemu-img` binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qemu_img: Option<BinaryInfo>,
    /// `virtiofsd` binary (for shared folders).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtiofsd: Option<BinaryInfo>,
    /// `passt` binary (for rootless user-mode networking).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passt: Option<BinaryInfo>,
    /// Whether `passt` supports `--vhost-user` (bypasses QEMU's main loop / BQL).
    #[serde(default)]
    pub passt_vhost_user: bool,
    /// `swtpm` binary (for TPM 2.0 emulation via `tpm-crb`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swtpm: Option<BinaryInfo>,
    /// Discovered standard x86_64 OVMF/EDK2 UEFI firmware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ovmf: Option<OvmfFirmware>,
    /// Discovered Secure Boot + SMM x86_64 OVMF/EDK2 UEFI firmware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ovmf_secure_boot: Option<OvmfFirmware>,
    /// Whether PipeWire audio socket (`$XDG_RUNTIME_DIR/pipewire-0`) is accessible.
    #[serde(default = "default_true")]
    pub pipewire_available: bool,
    /// Host CPU and RAM totals for smart VM sizing.
    #[serde(default)]
    pub resources: HostResources,
    /// Graphics & display capabilities.
    pub graphics: GraphicsCapabilities,
}

impl HostCapabilities {
    /// Probe the current host environment.
    pub fn probe() -> Self {
        let kvm = probe_kvm(Path::new(KVM_DEVICE_PATH));
        let qemu = find_binary("qemu-system-x86_64", &[]).map(probe_binary_version);
        let qemu_img = find_binary("qemu-img", &[]).map(probe_binary_version);
        let virtiofsd = find_binary("virtiofsd", EXTRA_VIRTIOFSD_PATHS).map(probe_binary_version);
        let passt = find_binary("passt", &[]).map(probe_binary_version);
        let passt_vhost_user = probe_passt_vhost_user(passt.as_ref().map(|b| b.path.as_path()));
        let swtpm = find_binary("swtpm", EXTRA_SWTPM_PATHS).map(probe_binary_version);

        let qemu_path = qemu.as_ref().map(|b| b.path.as_path());
        let (ovmf, ovmf_secure_boot) = discover_ovmf_variants(qemu_path);
        let pipewire_available = probe_pipewire();
        let resources = HostResources::probe();
        let graphics = probe_graphics(qemu_path);

        Self {
            kvm,
            qemu,
            qemu_img,
            virtiofsd,
            passt,
            passt_vhost_user,
            swtpm,
            ovmf,
            ovmf_secure_boot,
            pipewire_available,
            resources,
            graphics,
        }
    }

    /// Whether the minimum requirements to boot a KVM UEFI VM are satisfied.
    /// Crucible's native `crucible-vmm` engine only requires `/dev/kvm` and OVMF UEFI firmware.
    pub fn is_ready_to_boot(&self) -> bool {
        self.kvm.accessible && (self.ovmf.is_some() || self.ovmf_secure_boot.is_some())
    }

    /// Resolve whether Secure Boot should be active for a VM launch.
    pub fn resolve_secure_boot(&self, requested: FeatureMode) -> Result<bool> {
        match requested {
            FeatureMode::Disabled => Ok(false),
            FeatureMode::Auto => Ok(self.ovmf_secure_boot.is_some()),
            FeatureMode::Enabled => {
                if self.ovmf_secure_boot.is_some() {
                    Ok(true)
                } else {
                    Err(Error::MissingCapability(
                        "UEFI Secure Boot OVMF firmware (with SMM) not found on this host".into(),
                    ))
                }
            }
        }
    }

    /// Select the OVMF firmware pair matching the resolved Secure Boot state.
    pub fn select_ovmf(&self, secure_boot: bool) -> Result<&OvmfFirmware> {
        if secure_boot {
            self.ovmf_secure_boot.as_ref().ok_or_else(|| {
                Error::MissingCapability(
                    "UEFI Secure Boot OVMF firmware (with SMM) not found on this host".into(),
                )
            })
        } else {
            self.ovmf
                .as_ref()
                .or(self.ovmf_secure_boot.as_ref())
                .ok_or_else(|| Error::MissingCapability("OVMF/EDK2 UEFI firmware not found".into()))
        }
    }

    /// Resolve whether TPM 2.0 (`swtpm` + `tpm-crb`) should be active for a VM launch.
    pub fn resolve_tpm(&self, requested: FeatureMode) -> Result<bool> {
        match requested {
            FeatureMode::Disabled => Ok(false),
            FeatureMode::Auto => Ok(self.swtpm.is_some()),
            FeatureMode::Enabled => {
                if self.swtpm.is_some() {
                    Ok(true)
                } else {
                    Err(Error::MissingCapability(
                        "swtpm not found (required for TPM 2.0; install swtpm or set tpm = \"off\")"
                            .into(),
                    ))
                }
            }
        }
    }

    /// Resolve a requested [`GraphicsMode`] against the host's capabilities.
    pub fn resolve_graphics(&self, requested: GraphicsMode) -> GraphicsBackend {
        match requested {
            GraphicsMode::Auto => self.graphics.recommended,
            GraphicsMode::Venus => GraphicsBackend::Venus,
            GraphicsMode::NativeContext => GraphicsBackend::NativeContext,
            GraphicsMode::Virgl => GraphicsBackend::Virgl,
            GraphicsMode::Safe2d => GraphicsBackend::Safe2d,
        }
    }

    /// Return human-readable warnings for missing or degraded capabilities.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.kvm.exists {
            out.push("/dev/kvm not found: KVM hardware acceleration is unavailable".into());
        } else if !self.kvm.accessible {
            out.push(
                "/dev/kvm is not read/write accessible: add your user to the 'kvm' group".into(),
            );
        }
        let use_qemu = env::var("CRUCIBLE_ENGINE")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("qemu"));
        if use_qemu && self.qemu.is_none() {
            out.push("qemu-system-x86_64 not found in PATH".into());
        }
        if use_qemu && self.qemu_img.is_none() {
            out.push("qemu-img not found in PATH: qcow2 disk creation will fail".into());
        }
        if self.ovmf.is_none() && self.ovmf_secure_boot.is_none() {
            out.push("OVMF/EDK2 UEFI firmware for x86_64 not found".into());
        } else if self.ovmf_secure_boot.is_none() {
            out.push(
                "Secure Boot OVMF firmware not found: VMs will boot without Secure Boot".into(),
            );
        }
        if self.swtpm.is_none() {
            out.push("swtpm not found: TPM 2.0 emulation will be unavailable".into());
        }
        if self.virtiofsd.is_none() {
            out.push("virtiofsd not found: shared folders will be unavailable".into());
        }
        if self.passt.is_none() {
            out.push("passt not found: rootless user-mode networking will be unavailable".into());
        }
        out
    }
}

fn probe_kvm(path: &Path) -> KvmStatus {
    let exists = path.exists();
    let accessible = exists && OpenOptions::new().read(true).write(true).open(path).is_ok();
    KvmStatus {
        path: path.to_path_buf(),
        exists,
        accessible,
    }
}

fn is_flatpak() -> bool {
    Path::new("/.flatpak-info").exists() || env::var_os("FLATPAK_ID").is_some()
}

fn find_binary(name: &str, extra_paths: &[&str]) -> Option<PathBuf> {
    if is_flatpak() {
        for dir in ["/app/bin", "/app/libexec"] {
            let candidate = Path::new(dir).join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for extra in extra_paths {
        let candidate = PathBuf::from(extra);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn probe_binary_version(path: PathBuf) -> BinaryInfo {
    let version = Command::new(&path)
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.lines().next().map(|l| l.trim().to_owned()))
        .filter(|line| !line.is_empty());

    BinaryInfo { path, version }
}

fn probe_passt_vhost_user(passt_path: Option<&Path>) -> bool {
    let Some(passt) = passt_path else {
        return false;
    };
    Command::new(passt)
        .arg("--help")
        .output()
        .ok()
        .is_some_and(|out| {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            stdout.contains("--vhost-user") || stderr.contains("--vhost-user")
        })
}

fn probe_graphics(qemu_path: Option<&Path>) -> GraphicsCapabilities {
    let render_node_accessible = has_accessible_render_node();
    let use_qemu = env::var("CRUCIBLE_ENGINE")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("qemu"));

    if !use_qemu {
        // Native `crucible-vmm` probes `libvirglrenderer.so.1`, `/dev/dri/renderD*`,
        // and host Vulkan ICDs directly — zero QEMU subprocesses required.
        let virgl = render_node_accessible && has_virglrenderer_lib();
        let venus = virgl && has_vulkan_icd();
        let recommended = if venus {
            GraphicsBackend::Venus
        } else if virgl {
            GraphicsBackend::Virgl
        } else {
            GraphicsBackend::Safe2d
        };
        return GraphicsCapabilities {
            venus,
            drm_native_context: false,
            virgl,
            render_node_accessible,
            display_backends: vec!["crucible-native".into()],
            recommended,
        };
    }

    let Some(qemu) = qemu_path else {
        return GraphicsCapabilities::from_qemu_probe_with_render_node(
            None,
            None,
            render_node_accessible,
        );
    };

    let gl_help = Command::new(qemu)
        .args(["-device", "virtio-vga-gl,help"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&out.stderr));
            combined
        });

    let display_help = Command::new(qemu)
        .args(["-display", "help"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());

    GraphicsCapabilities::from_qemu_probe_with_render_node(
        gl_help.as_deref(),
        display_help.as_deref(),
        render_node_accessible,
    )
}

fn has_virglrenderer_lib() -> bool {
    if let Some(ld) = env::var_os("LD_LIBRARY_PATH") {
        for dir in env::split_paths(&ld) {
            if dir.join("libvirglrenderer.so.1").is_file() {
                return true;
            }
        }
    }
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/app/lib"),
        PathBuf::from("/usr/lib64"),
        PathBuf::from("/lib64"),
        PathBuf::from("/usr/lib/x86_64-linux-gnu"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/run/current-system/sw/lib"),
    ];
    if let Some(home) = env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".nix-profile/lib"));
    }
    dirs.into_iter()
        .any(|d| d.join("libvirglrenderer.so.1").is_file())
}

fn has_vulkan_icd() -> bool {
    if env::var_os("VK_ICD_FILENAMES").is_some() || env::var_os("VK_DRIVER_FILES").is_some() {
        return true;
    }
    let dirs = [
        "/usr/share/vulkan/icd.d",
        "/etc/vulkan/icd.d",
        "/run/opengl-driver/share/vulkan/icd.d",
        "/usr/lib/x86_64-linux-gnu/GL/vulkan/icd.d",
        "/usr/lib/x86_64-linux-gnu/GL/default/share/vulkan/icd.d",
    ];
    dirs.iter().any(|d| {
        fs::read_dir(d)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "json"))
    })
}

fn has_accessible_render_node() -> bool {
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("renderD"))
            && OpenOptions::new()
                .read(true)
                .write(true)
                .open(entry.path())
                .is_ok()
    })
}

fn parse_display_backends(output: &str) -> Vec<String> {
    let mut backends = Vec::new();
    let mut in_list = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Available display backend types:") {
            in_list = true;
            continue;
        }
        if !in_list {
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            backends.push(trimmed.to_owned());
        }
    }
    backends
}

/// Discover both standard and Secure Boot x86_64 OVMF firmware from standard
/// QEMU firmware JSON descriptors and well-known distro paths.
fn discover_ovmf_variants(
    qemu_path: Option<&Path>,
) -> (Option<OvmfFirmware>, Option<OvmfFirmware>) {
    let mut descriptor_dirs = Vec::new();

    if is_flatpak() {
        descriptor_dirs.push(PathBuf::from("/app/share/qemu/firmware"));
    }

    let qemu_share = qemu_path
        .and_then(|p| fs::canonicalize(p).ok())
        .and_then(|p| p.parent()?.parent().map(|root| root.join("share/qemu")));

    if let Some(ref share) = qemu_share {
        descriptor_dirs.push(share.join("firmware"));
    }

    if let Some(home) = env::var_os("HOME") {
        let nix_qemu = PathBuf::from(home).join(".nix-profile/share/qemu");
        descriptor_dirs.push(nix_qemu.join("firmware"));
    }

    descriptor_dirs.push(PathBuf::from("/etc/qemu/firmware"));
    descriptor_dirs.push(PathBuf::from("/usr/share/qemu/firmware"));

    let (mut standard, mut secure_boot) = discover_ovmf_pair_from_descriptor_dirs(&descriptor_dirs);

    if standard.is_none() && is_flatpak() {
        let code_path = PathBuf::from("/app/share/qemu/edk2-x86_64-code.fd");
        let vars_path = PathBuf::from("/app/share/qemu/edk2-i386-vars.fd");
        if code_path.is_file() && vars_path.is_file() {
            standard = Some(OvmfFirmware {
                code: code_path,
                vars_template: vars_path,
                secure_boot: false,
                enrolled_keys: false,
            });
        }
    }

    if secure_boot.is_none() && is_flatpak() {
        let code_path = PathBuf::from("/app/share/qemu/edk2-x86_64-secure-code.fd");
        let vars_path = PathBuf::from("/app/share/qemu/edk2-i386-vars.fd");
        if code_path.is_file() && vars_path.is_file() {
            secure_boot = Some(OvmfFirmware {
                code: code_path,
                vars_template: vars_path,
                secure_boot: true,
                enrolled_keys: false,
            });
        }
    }

    if standard.is_none() {
        for (code, vars) in WELL_KNOWN_OVMF_PAIRS {
            let code_path = PathBuf::from(code);
            let vars_path = PathBuf::from(vars);
            if code_path.is_file() && vars_path.is_file() {
                standard = Some(OvmfFirmware {
                    code: code_path,
                    vars_template: vars_path,
                    secure_boot: false,
                    enrolled_keys: false,
                });
                break;
            }
        }
    }

    if secure_boot.is_none() {
        for (code, vars) in WELL_KNOWN_OVMF_SECURE_BOOT_PAIRS {
            let code_path = PathBuf::from(code);
            let vars_path = PathBuf::from(vars);
            if code_path.is_file() && vars_path.is_file() {
                let enrolled = vars.contains(".secboot.") || vars.contains(".ms.");
                secure_boot = Some(OvmfFirmware {
                    code: code_path,
                    vars_template: vars_path,
                    secure_boot: true,
                    enrolled_keys: enrolled,
                });
                break;
            }
        }
    }

    if let Some(ref share) = qemu_share {
        if standard.is_none() {
            let code_path = share.join("edk2-x86_64-code.fd");
            let vars_path = share.join("edk2-i386-vars.fd");
            if code_path.is_file() && vars_path.is_file() {
                standard = Some(OvmfFirmware {
                    code: code_path,
                    vars_template: vars_path,
                    secure_boot: false,
                    enrolled_keys: false,
                });
            }
        }
        if secure_boot.is_none() {
            let code_path = share.join("edk2-x86_64-secure-code.fd");
            let vars_path = share.join("edk2-i386-vars.fd");
            if code_path.is_file() && vars_path.is_file() {
                secure_boot = Some(OvmfFirmware {
                    code: code_path,
                    vars_template: vars_path,
                    secure_boot: true,
                    enrolled_keys: false,
                });
            }
        }
    }

    if let Some(home) = env::var_os("HOME") {
        let nix_share = PathBuf::from(home).join(".nix-profile/share/qemu");
        if standard.is_none() {
            let code_path = nix_share.join("edk2-x86_64-code.fd");
            let vars_path = nix_share.join("edk2-i386-vars.fd");
            if code_path.is_file() && vars_path.is_file() {
                standard = Some(OvmfFirmware {
                    code: code_path,
                    vars_template: vars_path,
                    secure_boot: false,
                    enrolled_keys: false,
                });
            }
        }
        if secure_boot.is_none() {
            let code_path = nix_share.join("edk2-x86_64-secure-code.fd");
            let vars_path = nix_share.join("edk2-i386-vars.fd");
            if code_path.is_file() && vars_path.is_file() {
                secure_boot = Some(OvmfFirmware {
                    code: code_path,
                    vars_template: vars_path,
                    secure_boot: true,
                    enrolled_keys: false,
                });
            }
        }
    }

    (standard, secure_boot)
}

fn discover_ovmf_pair_from_descriptor_dirs(
    dirs: &[PathBuf],
) -> (Option<OvmfFirmware>, Option<OvmfFirmware>) {
    let mut standard: Option<OvmfFirmware> = None;
    let mut secure_enrolled: Option<OvmfFirmware> = None;
    let mut secure_setup: Option<OvmfFirmware> = None;

    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut json_files: Vec<PathBuf> = entries
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        json_files.sort();

        for file in json_files {
            let Ok(raw) = fs::read_to_string(&file) else {
                continue;
            };
            let Some(fw) = parse_firmware_descriptor(&raw) else {
                continue;
            };
            if !fw.code.is_file() || !fw.vars_template.is_file() {
                continue;
            }
            if !fw.secure_boot {
                if standard.is_none() {
                    standard = Some(fw);
                }
            } else if fw.enrolled_keys {
                if secure_enrolled.is_none() {
                    secure_enrolled = Some(fw);
                }
            } else if secure_setup.is_none() {
                secure_setup = Some(fw);
            }
        }
    }

    (standard, secure_enrolled.or(secure_setup))
}

fn probe_pipewire() -> bool {
    let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR") else {
        return false;
    };
    Path::new(&runtime_dir).join("pipewire-0").exists()
}

fn read_host_memory_mib() -> Option<u64> {
    let raw = fs::read_to_string("/proc/meminfo").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kib / 1024).max(512));
        }
    }
    None
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct FirmwareDescriptor {
    #[serde(rename = "interface-types", default)]
    interface_types: Vec<String>,
    #[serde(default)]
    mapping: Option<FirmwareMapping>,
    #[serde(default)]
    targets: Vec<FirmwareTarget>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct FirmwareMapping {
    device: String,
    executable: Option<FirmwareFile>,
    #[serde(rename = "nvram-template")]
    nvram_template: Option<FirmwareFile>,
}

#[derive(Debug, Deserialize)]
struct FirmwareFile {
    filename: PathBuf,
}

#[derive(Debug, Deserialize)]
struct FirmwareTarget {
    architecture: String,
    #[serde(default)]
    machines: Vec<String>,
}

fn parse_firmware_descriptor(raw: &str) -> Option<OvmfFirmware> {
    let desc: FirmwareDescriptor = serde_json::from_str(raw).ok()?;
    if !desc.interface_types.iter().any(|t| t == "uefi") {
        return None;
    }
    let matches_x86_q35 = desc.targets.iter().any(|t| {
        t.architecture == "x86_64"
            && (t.machines.is_empty() || t.machines.iter().any(|m| m.starts_with("pc-q35")))
    });
    if !matches_x86_q35 {
        return None;
    }

    let mapping = desc.mapping?;
    if mapping.device != "flash" {
        return None;
    }
    let code = mapping.executable?.filename;
    let vars_template = mapping.nvram_template?.filename;
    let enrolled_keys = desc.features.iter().any(|f| f == "enrolled-keys");
    let secure_boot = enrolled_keys
        || desc
            .features
            .iter()
            .any(|f| f == "requires-smm" || f == "secure-boot");

    Some(OvmfFirmware {
        code,
        vars_template,
        secure_boot,
        enrolled_keys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_probe_selects_venus_then_virgl_then_2d() {
        let display_out = "Available display backend types:\nnone\ngtk\nsdl\negl-headless\n\nSome display backends...";

        let venus_help = "virtio-vga-gl options:\n  blob=<bool>\n  venus=<bool>\n";
        let caps = GraphicsCapabilities::from_qemu_probe(Some(venus_help), Some(display_out));
        assert!(caps.venus);
        assert!(caps.virgl);
        assert_eq!(caps.recommended, GraphicsBackend::Venus);
        assert_eq!(caps.preferred_window_display(), Some("gtk"));

        let virgl_only = "virtio-vga-gl options:\n  blob=<bool>\n";
        let caps = GraphicsCapabilities::from_qemu_probe(Some(virgl_only), Some(display_out));
        assert!(!caps.venus);
        assert!(caps.virgl);
        assert_eq!(caps.recommended, GraphicsBackend::Virgl);

        let caps = GraphicsCapabilities::from_qemu_probe(None, Some(display_out));
        assert!(!caps.venus);
        assert!(!caps.virgl);
        assert_eq!(caps.recommended, GraphicsBackend::Safe2d);

        let headless_only = "Available display backend types:\nnone\n";
        let caps = GraphicsCapabilities::from_qemu_probe(Some(venus_help), Some(headless_only));
        assert_eq!(caps.recommended, GraphicsBackend::Safe2d);
        assert_eq!(caps.preferred_window_display(), None);
    }

    #[test]
    fn firmware_descriptor_prefers_non_secure_boot_x86_64_uefi() {
        let tmp = tempfile::tempdir().unwrap();
        let fw_dir = tmp.path().join("firmware");
        fs::create_dir_all(&fw_dir).unwrap();

        let sec_code = tmp.path().join("sec-code.fd");
        let sec_vars = tmp.path().join("sec-vars.fd");
        let std_code = tmp.path().join("std-code.fd");
        let std_vars = tmp.path().join("std-vars.fd");
        for p in [&sec_code, &sec_vars, &std_code, &std_vars] {
            fs::write(p, b"fw").unwrap();
        }

        let sec_json = format!(
            r#"{{
                "interface-types": ["uefi"],
                "mapping": {{
                    "device": "flash",
                    "executable": {{ "filename": "{}" }},
                    "nvram-template": {{ "filename": "{}" }}
                }},
                "targets": [{{ "architecture": "x86_64", "machines": ["pc-q35-*"] }}],
                "features": ["requires-smm", "enrolled-keys"]
            }}"#,
            sec_code.display(),
            sec_vars.display()
        );
        let std_json = format!(
            r#"{{
                "interface-types": ["uefi"],
                "mapping": {{
                    "device": "flash",
                    "executable": {{ "filename": "{}" }},
                    "nvram-template": {{ "filename": "{}" }}
                }},
                "targets": [{{ "architecture": "x86_64", "machines": ["pc-q35-*"] }}],
                "features": ["acpi-s3"]
            }}"#,
            std_code.display(),
            std_vars.display()
        );

        fs::write(fw_dir.join("50-edk2-x86_64-secure.json"), sec_json).unwrap();
        fs::write(fw_dir.join("60-edk2-x86_64.json"), std_json).unwrap();

        let (std_fw, sec_fw) = discover_ovmf_pair_from_descriptor_dirs(&[fw_dir]);
        let std_fw = std_fw.unwrap();
        assert_eq!(std_fw.code, std_code);
        assert_eq!(std_fw.vars_template, std_vars);
        assert!(!std_fw.secure_boot);

        let sec_fw = sec_fw.unwrap();
        assert_eq!(sec_fw.code, sec_code);
        assert_eq!(sec_fw.vars_template, sec_vars);
        assert!(sec_fw.secure_boot);
        assert!(sec_fw.enrolled_keys);
    }

    #[test]
    fn host_capabilities_serializes_cleanly_to_json() {
        let caps = HostCapabilities {
            kvm: KvmStatus {
                path: PathBuf::from("/dev/kvm"),
                exists: true,
                accessible: true,
            },
            qemu: Some(BinaryInfo {
                path: PathBuf::from("/usr/bin/qemu-system-x86_64"),
                version: Some("QEMU emulator version 10.0.0".into()),
            }),
            qemu_img: None,
            virtiofsd: None,
            passt: None,
            passt_vhost_user: false,
            swtpm: None,
            ovmf: None,
            ovmf_secure_boot: None,
            pipewire_available: false,
            resources: HostResources::default(),
            graphics: GraphicsCapabilities::from_qemu_probe(None, None),
        };

        assert!(!caps.is_ready_to_boot());
        assert_eq!(
            caps.resolve_graphics(GraphicsMode::Auto),
            GraphicsBackend::Safe2d
        );
        assert_eq!(
            caps.resolve_graphics(GraphicsMode::Venus),
            GraphicsBackend::Venus
        );
        assert!(!caps.warnings().is_empty());

        let json = serde_json::to_string(&caps).unwrap();
        let roundtrip: HostCapabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, caps);
    }
}
