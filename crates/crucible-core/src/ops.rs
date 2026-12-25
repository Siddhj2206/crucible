//! High-level VM lifecycle operations shared between the Crucible CLI and GUI.
//!
//! Centralizing creation, deletion, ISO hot-swap, and QGA shared-folder mount
//! here keeps CLI and GUI behavior identical and prevents drift.

use std::fs;
use std::path::PathBuf;

use crate::config::{CreationMode, VmConfig};
use crate::disk::{attach_iso, create_sparse_qcow2, create_sparse_raw, eject_iso};
use crate::error::{Error, Result};
use crate::guest::exec_in_guest;
use crate::paths::{StorageLayout, VmPaths};
use crate::probe::HostCapabilities;
use crate::qmp::QmpClient;
use crate::supervisor::{VmLifecycleLock, is_vm_running, stop_running_vm};

/// Atomically create a VM directory, optional sparse `disk.qcow2` (for
/// [`CreationMode::InstallFromIso`]), and `vm.toml` for `cfg`.
///
/// Refuses to overwrite any existing VM directory or orphaned disk, and cleans
/// up only the directory created by this call if setup fails.
pub fn create_vm(
    layout: &StorageLayout,
    mut cfg: VmConfig,
    disk_gib: u64,
) -> Result<(VmConfig, VmPaths)> {
    let vm_paths = layout.vm_paths(&cfg.name)?;
    fs::create_dir_all(layout.vms_dir()).map_err(|e| Error::io(layout.vms_dir(), e))?;

    // Atomically reserve the VM directory so concurrent creation or an orphaned
    // disk directory can never be overwritten.
    match fs::create_dir(vm_paths.dir()) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::VmAlreadyExists(cfg.name.clone()));
        }
        Err(err) => return Err(Error::io(vm_paths.dir(), err)),
    }

    let setup_res = (|| -> Result<()> {
        match cfg.mode {
            CreationMode::InstallFromIso => {
                let use_qemu = std::env::var("CRUCIBLE_ENGINE")
                    .ok()
                    .is_some_and(|v| v.eq_ignore_ascii_case("qemu"))
                    || !cfg.extra_qemu_args.is_empty();
                let disk_path = if use_qemu {
                    vm_paths.disk_file()
                } else {
                    vm_paths.raw_disk_file()
                };
                if disk_path.exists() {
                    return Err(Error::VmAlreadyExists(cfg.name.clone()));
                }
                cfg.disk = Some(disk_path.clone());
                cfg.validate_for_creation()?;
                if use_qemu {
                    let caps = HostCapabilities::probe();
                    let qemu_img = caps
                        .qemu_img
                        .as_ref()
                        .ok_or_else(|| Error::MissingCapability("qemu-img not found".into()))?;
                    create_sparse_qcow2(&qemu_img.path, &disk_path, disk_gib)?;
                } else {
                    create_sparse_raw(&disk_path, disk_gib)?;
                }
            }
            CreationMode::BootDiskImage | CreationMode::LiveIso => {
                cfg.validate_for_creation()?;
            }
        }

        cfg.save(&vm_paths.config_file())?;
        Ok(())
    })();

    if setup_res.is_err() {
        // Only remove the directory we atomically created in this call.
        let _ = fs::remove_dir_all(vm_paths.dir());
    }
    setup_res?;

    Ok((cfg, vm_paths))
}

/// Remove a VM's persistent data and runtime state.
///
/// When the VM is running, returns [`Error::VmState`] unless `force` is `true`,
/// in which case the VM is force-stopped before acquiring the lifecycle lock
/// and deleting its directories.
pub fn delete_vm(layout: &StorageLayout, name: &str, force: bool) -> Result<()> {
    let vm_paths = layout.vm_paths(name)?;
    let rt_paths = layout.runtime_paths(name)?;

    if is_vm_running(&rt_paths) {
        if !force {
            return Err(Error::VmState {
                name: name.to_owned(),
                message: "VM is running; pass --force to stop and remove it".into(),
            });
        }
        stop_running_vm(&rt_paths, true)?;
    }

    // Acquire lifecycle lock when state dir exists so removal cannot race with a launch.
    let _lock = if rt_paths.dir().exists() {
        Some(VmLifecycleLock::try_acquire(name, &rt_paths)?)
    } else {
        None
    };

    if vm_paths.dir().exists() {
        fs::remove_dir_all(vm_paths.dir()).map_err(|e| Error::io(vm_paths.dir(), e))?;
    }
    drop(_lock);
    if rt_paths.dir().exists() {
        fs::remove_dir_all(rt_paths.dir()).map_err(|e| Error::io(rt_paths.dir(), e))?;
    }
    Ok(())
}

/// Insert or eject an ISO image for `name`.
///
/// When the VM is running, performs the live QMP media hot-swap (`cd0`) first
/// so a QMP failure never leaves `vm.toml` out of sync with the running guest.
pub fn set_vm_iso(layout: &StorageLayout, name: &str, iso: Option<PathBuf>) -> Result<VmConfig> {
    let vm_paths = layout.vm_paths(name)?;
    let rt_paths = layout.runtime_paths(name)?;
    let mut cfg = VmConfig::load(&vm_paths.config_file())?;

    if let Some(ref path) = iso {
        attach_iso(&mut cfg, path.clone())?;
    } else {
        eject_iso(&mut cfg);
    }

    if is_vm_running(&rt_paths) {
        let mut qmp = QmpClient::connect(&rt_paths.qmp_socket())?;
        if let Some(ref path) = iso {
            qmp.insert_media("cd0", path)?;
        } else {
            qmp.eject_media("cd0")?;
        }
    }

    cfg.save(&vm_paths.config_file())?;
    Ok(cfg)
}

/// Mount a `virtiofs` shared folder inside a running guest via `qemu-guest-agent`.
pub fn mount_shared_folder(
    layout: &StorageLayout,
    name: &str,
    tag: &str,
    readonly: bool,
) -> Result<()> {
    let vm_paths = layout.vm_paths(name)?;
    let rt_paths = layout.runtime_paths(name)?;
    let cfg = VmConfig::load(&vm_paths.config_file())?;
    let mountpoint = format!("/mnt/{tag}");
    let opts = if readonly { "-o ro " } else { "" };
    let script =
        format!("mkdir -p '{mountpoint}' && mount -t virtiofs {opts}'{tag}' '{mountpoint}'");
    let cmd = vec!["sh".to_owned(), "-c".to_owned(), script];
    let out = exec_in_guest(&cfg, &rt_paths, &cmd, None)?;
    if out.exit_code != 0 {
        return Err(Error::CommandFailed {
            program: "mount".into(),
            message: if out.stderr.trim().is_empty() {
                format!("exit code {}", out.exit_code)
            } else {
                out.stderr.trim().to_owned()
            },
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_vm_refuses_to_overwrite_existing_dir_or_orphan_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));

        // Pre-populate an orphaned disk without vm.toml.
        let orphan_dir = layout.vm_paths("orphan").unwrap();
        fs::create_dir_all(orphan_dir.dir()).unwrap();
        fs::write(orphan_dir.disk_file(), b"important-data").unwrap();

        let mut cfg = VmConfig::new("orphan", CreationMode::BootDiskImage);
        cfg.disk = Some(PathBuf::from("/tmp/base.img"));
        let err = create_vm(&layout, cfg, 32).unwrap_err();
        assert!(matches!(err, Error::VmAlreadyExists(_)));
        assert_eq!(
            fs::read(orphan_dir.disk_file()).unwrap(),
            b"important-data",
            "existing orphan disk must never be overwritten or deleted"
        );
    }

    #[test]
    fn create_and_delete_vm_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));

        let mut cfg = VmConfig::new("demo", CreationMode::BootDiskImage);
        cfg.disk = Some(PathBuf::from("/tmp/base.img"));
        let (saved, paths) = create_vm(&layout, cfg, 0).unwrap();
        assert_eq!(saved.name, "demo");
        assert!(paths.config_file().is_file());

        delete_vm(&layout, "demo", false).unwrap();
        assert!(!paths.dir().exists());
    }
}
