//! XDG-compliant persistent and runtime storage layout for Crucible VMs.
//!
//! Persistent VM data lives under `$XDG_DATA_HOME/crucible/vms/<name>/`
//! (`~/.local/share/crucible/vms/<name>/` by default).
//!
//! Runtime sockets, PID files, and ephemeral metadata live under
//! `$XDG_STATE_HOME/crucible/<name>/` (`~/.local/state/crucible/<name>/` by
//! default) so both the CLI and GUI stay in sync without a background daemon.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::APP_ID;
use crate::error::{Error, Result};

/// Maximum length of a VM name (kept conservative so Unix socket paths stay
/// well under Linux's 108-byte `sun_path` limit).
pub const MAX_VM_NAME_LEN: usize = 64;

/// Validate a VM name for safe use as a directory and socket path component.
pub fn validate_vm_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidVmName {
            name: name.to_owned(),
            reason: "name must not be empty",
        });
    }
    if name.len() > MAX_VM_NAME_LEN {
        return Err(Error::InvalidVmName {
            name: name.to_owned(),
            reason: "name must be at most 64 characters",
        });
    }
    let mut chars = name.chars();
    if let Some(first) = chars.next()
        && !first.is_ascii_alphanumeric()
    {
        return Err(Error::InvalidVmName {
            name: name.to_owned(),
            reason: "name must start with an ASCII letter or digit",
        });
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::InvalidVmName {
            name: name.to_owned(),
            reason: "name may contain only ASCII letters, digits, '-' and '_'",
        });
    }
    Ok(())
}

/// Root XDG directories used by Crucible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageLayout {
    /// Persistent data directory (`$XDG_DATA_HOME/crucible`).
    pub data_dir: PathBuf,
    /// Runtime state directory (`$XDG_STATE_HOME/crucible`).
    pub state_dir: PathBuf,
}

impl StorageLayout {
    /// Resolve the XDG layout from the current process environment.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| env::var_os(key).map(PathBuf::from))
    }

    /// Resolve the XDG layout using a custom environment lookup function.
    ///
    /// Follows the XDG Base Directory Specification: relative or empty
    /// `XDG_DATA_HOME` / `XDG_STATE_HOME` values are ignored in favor of the
    /// `~/.local/share` and `~/.local/state` defaults.
    pub fn from_lookup<F>(mut lookup: F) -> Result<Self>
    where
        F: FnMut(&str) -> Option<PathBuf>,
    {
        let data_base = match lookup("XDG_DATA_HOME").filter(|p| p.is_absolute()) {
            Some(dir) => dir,
            None => {
                let home = lookup("HOME")
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or(Error::MissingHomeDir)?;
                home.join(".local").join("share")
            }
        };

        // Inside Flatpak, `XDG_STATE_HOME` is automatically set to a long path
        // (`~/.var/app/<app-id>/.local/state`, ~64 bytes), which easily pushes
        // per-VM Unix sockets (`virtiofs-<tag>.sock`, `passt.sock.repair`) past
        // Linux's 108-byte `sun_path` limit. Prefer `$XDG_RUNTIME_DIR/app/<app-id>`
        // (guaranteed shared across sandbox instances and ~26 bytes shorter) unless
        // the caller explicitly overrode `XDG_STATE_HOME` to a custom directory.
        let flatpak_id = lookup("FLATPAK_ID").filter(|p| !p.as_os_str().is_empty());
        let xdg_state_home = lookup("XDG_STATE_HOME").filter(|p| p.is_absolute());
        let xdg_runtime_dir = lookup("XDG_RUNTIME_DIR").filter(|p| p.is_absolute());

        let is_flatpak_default_state = flatpak_id
            .as_ref()
            .zip(xdg_state_home.as_ref())
            .is_some_and(|(id, state)| {
                let id_str = id.to_string_lossy();
                let state_str = state.to_string_lossy();
                state_str.contains(&format!("/.var/app/{id_str}/"))
            });

        let state_dir = if let (Some(app_id), Some(runtime_dir)) = (&flatpak_id, &xdg_runtime_dir)
            && (xdg_state_home.is_none() || is_flatpak_default_state)
        {
            runtime_dir.join("app").join(app_id)
        } else {
            // Prefer an explicit `XDG_STATE_HOME` override; otherwise use
            // `$XDG_RUNTIME_DIR` (e.g. `/run/user/$UID`, `user_tmp_t` under
            // SELinux so `passt_t` can bind `passt.sock`) and fall back to
            // `~/.local/state` when `$XDG_RUNTIME_DIR` is unavailable.
            let state_base = match xdg_state_home.or(xdg_runtime_dir) {
                Some(dir) => dir,
                None => {
                    let home = lookup("HOME")
                        .filter(|p| !p.as_os_str().is_empty())
                        .ok_or(Error::MissingHomeDir)?;
                    home.join(".local").join("state")
                }
            };
            state_base.join(APP_ID)
        };

        Ok(Self::with_roots(data_base.join(APP_ID), state_dir))
    }

    /// Construct a layout from explicit Crucible data and state root directories.
    pub fn with_roots(data_dir: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            state_dir: state_dir.into(),
        }
    }

    /// Directory containing all persistent VM directories (`<data_dir>/vms`).
    pub fn vms_dir(&self) -> PathBuf {
        self.data_dir.join("vms")
    }

    /// Return persistent paths for a named VM.
    pub fn vm_paths(&self, name: &str) -> Result<VmPaths> {
        validate_vm_name(name)?;
        Ok(VmPaths {
            dir: self.vms_dir().join(name),
        })
    }

    /// Return runtime state paths for a named VM.
    pub fn runtime_paths(&self, name: &str) -> Result<RuntimePaths> {
        validate_vm_name(name)?;
        Ok(RuntimePaths {
            dir: self.state_dir.join(name),
        })
    }

    /// Ensure the persistent VM directory exists and return its paths.
    pub fn ensure_vm_dir(&self, name: &str) -> Result<VmPaths> {
        let paths = self.vm_paths(name)?;
        fs::create_dir_all(&paths.dir).map_err(|e| Error::io(&paths.dir, e))?;
        Ok(paths)
    }

    /// Ensure the runtime state directory exists and return its paths.
    pub fn ensure_runtime_dir(&self, name: &str) -> Result<RuntimePaths> {
        let paths = self.runtime_paths(name)?;
        fs::create_dir_all(&paths.dir).map_err(|e| Error::io(&paths.dir, e))?;
        Ok(paths)
    }

    /// List sorted names of all persisted VMs that have a `vm.toml`.
    pub fn list_vm_names(&self) -> Result<Vec<String>> {
        let vms_dir = self.vms_dir();
        if !vms_dir.exists() {
            return Ok(Vec::new());
        }

        let mut names = Vec::new();
        for entry in fs::read_dir(&vms_dir).map_err(|e| Error::io(&vms_dir, e))? {
            let entry = entry.map_err(|e| Error::io(&vms_dir, e))?;
            let path = entry.path();
            if !path.is_dir() || !path.join("vm.toml").is_file() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str()
                && validate_vm_name(name).is_ok()
            {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }
}

/// Persistent file paths for a single VM under `<data_dir>/vms/<name>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmPaths {
    dir: PathBuf,
}

impl VmPaths {
    /// Root directory for this VM's persistent data.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path to `vm.toml`.
    pub fn config_file(&self) -> PathBuf {
        self.dir.join("vm.toml")
    }

    /// Default path to the VM's primary sparse raw disk image (`disk.img`).
    pub fn raw_disk_file(&self) -> PathBuf {
        self.dir.join("disk.img")
    }

    /// Path to the VM's persistent raw CoW overlay disk (`overlay.img`).
    pub fn raw_overlay_file(&self) -> PathBuf {
        self.dir.join("overlay.img")
    }

    /// Metadata file for the persistent `boot-disk-image` overlay.
    pub fn overlay_meta_file(&self) -> PathBuf {
        self.dir.join("overlay.meta.json")
    }

    /// Path to the per-VM writable UEFI NVRAM variables file.
    pub fn ovmf_vars_file(&self) -> PathBuf {
        self.dir.join("ovmf_vars.fd")
    }

    /// Persistent `swtpm` TPM 2.0 state directory (`<vm_dir>/tpm`).
    pub fn tpm_dir(&self) -> PathBuf {
        self.dir.join("tpm")
    }
}

/// Runtime state paths for a single VM under `<state_dir>/<name>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    dir: PathBuf,
}

impl RuntimePaths {
    /// Root directory for this VM's runtime state.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Crucible native VMM display socket (`display.sock`, `SOCK_SEQPACKET` + `SCM_RIGHTS`).
    pub fn display_socket(&self) -> PathBuf {
        self.dir.join("display.sock")
    }

    /// Crucible native VMM control socket (`vmm.sock`).
    pub fn vmm_socket(&self) -> PathBuf {
        self.dir.join("vmm.sock")
    }

    /// Crucible native Skydive Computer-Use socket (`cua.sock`).
    pub fn cua_socket(&self) -> PathBuf {
        self.dir.join("cua.sock")
    }

    /// Runtime CoW disk checkpoint snapshot directory (`checkpoints/`).
    pub fn checkpoints_dir(&self) -> PathBuf {
        self.dir.join("checkpoints")
    }

    /// Serial console Unix socket (`serial.sock`).
    pub fn serial_socket(&self) -> PathBuf {
        self.dir.join("serial.sock")
    }

    /// `passt` networking Unix socket (`passt.sock`).
    pub fn passt_socket(&self) -> PathBuf {
        self.dir.join("passt.sock")
    }

    /// `swtpm` TPM 2.0 emulator Unix control socket (`swtpm.sock`).
    pub fn swtpm_socket(&self) -> PathBuf {
        self.dir.join("swtpm.sock")
    }

    /// Disposable `swtpm` TPM 2.0 state directory for ephemeral/live boots.
    pub fn ephemeral_tpm_dir(&self) -> PathBuf {
        self.dir.join("tpm")
    }

    /// `virtiofsd` vhost-user socket for a shared folder tag.
    pub fn virtiofs_socket(&self, tag: &str) -> PathBuf {
        self.dir.join(format!("virtiofs-{tag}.sock"))
    }

    /// PID file for the native `crucible-vmm` process (`vmm.pid`).
    pub fn vmm_pid_file(&self) -> PathBuf {
        self.dir.join("vmm.pid")
    }

    /// Disposable raw CoW overlay for `--ephemeral` or direct-image runs (`ephemeral-overlay.img`).
    pub fn ephemeral_raw_overlay_file(&self) -> PathBuf {
        self.dir.join("ephemeral-overlay.img")
    }

    /// Metadata file for disposable ephemeral backing-file tracking.
    pub fn ephemeral_meta_file(&self) -> PathBuf {
        self.dir.join("ephemeral.json")
    }

    /// Exclusive per-VM lifecycle lock file (`vm.lock`).
    pub fn lock_file(&self) -> PathBuf {
        self.dir.join("vm.lock")
    }

    /// Per-VM SSH `known_hosts` file for `passt` SSH fallback.
    pub fn known_hosts_file(&self) -> PathBuf {
        self.dir.join("known_hosts")
    }

    /// Runtime process state manifest (`state.json`) tracking helper PIDs.
    pub fn state_file(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    /// Persistent serial console ring/log file (`serial.log`) for `--tail`.
    pub fn serial_log_file(&self) -> PathBuf {
        self.dir.join("serial.log")
    }

    /// Runtime OVMF NVRAM copy for throwaway/live-ISO boots.
    pub fn runtime_ovmf_vars_file(&self) -> PathBuf {
        self.dir.join("ovmf_vars.fd")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn xdg_defaults_resolve_under_home() {
        let env: HashMap<&str, PathBuf> = [("HOME", PathBuf::from("/home/tester"))]
            .into_iter()
            .collect();
        let layout = StorageLayout::from_lookup(|k| env.get(k).cloned()).unwrap();

        assert_eq!(
            layout.data_dir,
            PathBuf::from("/home/tester/.local/share/crucible")
        );
        assert_eq!(
            layout.state_dir,
            PathBuf::from("/home/tester/.local/state/crucible")
        );
    }

    #[test]
    fn xdg_overrides_take_precedence_when_absolute() {
        let env: HashMap<&str, PathBuf> = [
            ("HOME", PathBuf::from("/home/tester")),
            ("XDG_DATA_HOME", PathBuf::from("/srv/data")),
            ("XDG_STATE_HOME", PathBuf::from("/run/user/1000/state")),
        ]
        .into_iter()
        .collect();
        let layout = StorageLayout::from_lookup(|k| env.get(k).cloned()).unwrap();

        assert_eq!(layout.data_dir, PathBuf::from("/srv/data/crucible"));
        assert_eq!(
            layout.state_dir,
            PathBuf::from("/run/user/1000/state/crucible")
        );
    }

    #[test]
    fn xdg_runtime_dir_used_when_state_home_unset() {
        let env: HashMap<&str, PathBuf> = [
            ("HOME", PathBuf::from("/home/tester")),
            ("XDG_RUNTIME_DIR", PathBuf::from("/run/user/1000")),
        ]
        .into_iter()
        .collect();
        let layout = StorageLayout::from_lookup(|k| env.get(k).cloned()).unwrap();

        assert_eq!(
            layout.data_dir,
            PathBuf::from("/home/tester/.local/share/crucible")
        );
        assert_eq!(layout.state_dir, PathBuf::from("/run/user/1000/crucible"));
    }

    #[test]
    fn relative_xdg_env_vars_fall_back_to_home() {
        let env: HashMap<&str, PathBuf> = [
            ("HOME", PathBuf::from("/home/tester")),
            ("XDG_DATA_HOME", PathBuf::from("relative/data")),
            ("XDG_STATE_HOME", PathBuf::from("")),
        ]
        .into_iter()
        .collect();
        let layout = StorageLayout::from_lookup(|k| env.get(k).cloned()).unwrap();

        assert_eq!(
            layout.data_dir,
            PathBuf::from("/home/tester/.local/share/crucible")
        );
        assert_eq!(
            layout.state_dir,
            PathBuf::from("/home/tester/.local/state/crucible")
        );
    }

    #[test]
    fn missing_home_without_xdg_errors() {
        let err = StorageLayout::from_lookup(|_| None).unwrap_err();
        assert!(matches!(err, Error::MissingHomeDir));
    }

    #[test]
    fn vm_and_runtime_paths_match_spec() {
        let layout = StorageLayout::with_roots("/data/crucible", "/state/crucible");
        let vm = layout.vm_paths("mercury-dev").unwrap();
        let rt = layout.runtime_paths("mercury-dev").unwrap();

        assert_eq!(vm.dir(), Path::new("/data/crucible/vms/mercury-dev"));
        assert_eq!(
            vm.config_file(),
            PathBuf::from("/data/crucible/vms/mercury-dev/vm.toml")
        );
        assert_eq!(
            vm.raw_disk_file(),
            PathBuf::from("/data/crucible/vms/mercury-dev/disk.img")
        );
        assert_eq!(
            vm.ovmf_vars_file(),
            PathBuf::from("/data/crucible/vms/mercury-dev/ovmf_vars.fd")
        );

        assert_eq!(rt.dir(), Path::new("/state/crucible/mercury-dev"));
        assert_eq!(
            rt.vmm_socket(),
            PathBuf::from("/state/crucible/mercury-dev/vmm.sock")
        );
        assert_eq!(
            rt.serial_socket(),
            PathBuf::from("/state/crucible/mercury-dev/serial.sock")
        );
        assert_eq!(
            rt.display_socket(),
            PathBuf::from("/state/crucible/mercury-dev/display.sock")
        );
        assert_eq!(
            rt.virtiofs_socket("workspace"),
            PathBuf::from("/state/crucible/mercury-dev/virtiofs-workspace.sock")
        );
    }

    #[test]
    fn vm_name_validation_rejects_unsafe_names() {
        for valid in ["mercury", "fedora-42", "dev_01", "A1"] {
            assert!(validate_vm_name(valid).is_ok(), "should accept {valid}");
        }
        for invalid in [
            "",
            ".hidden",
            "-leading-dash",
            "../escape",
            "has space",
            "a/b",
            &"x".repeat(MAX_VM_NAME_LEN + 1),
        ] {
            assert!(
                validate_vm_name(invalid).is_err(),
                "should reject {invalid}"
            );
        }
    }

    #[test]
    fn list_vm_names_finds_only_dirs_with_vm_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));

        assert!(layout.list_vm_names().unwrap().is_empty());

        let a = layout.ensure_vm_dir("zeta").unwrap();
        fs::write(a.config_file(), "").unwrap();

        let b = layout.ensure_vm_dir("alpha").unwrap();
        fs::write(b.config_file(), "").unwrap();

        // Directory without vm.toml is ignored.
        let _orphan = layout.ensure_vm_dir("incomplete").unwrap();

        assert_eq!(layout.list_vm_names().unwrap(), vec!["alpha", "zeta"]);
    }
}
