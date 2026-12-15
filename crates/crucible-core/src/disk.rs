//! `qcow2` disk management, ephemeral backing-file overlays, OVMF NVRAM setup,
//! and config-level ISO attach/eject helpers.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::VmConfig;
use crate::error::{Error, Result};
use crate::qemu::DiskFormat;

/// Fingerprint of a backing image stored alongside a `qcow2` overlay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingFingerprint {
    /// Canonicalized or absolute path to the backing image.
    pub path: PathBuf,
    /// Backing image format (`"raw"` or `"qcow2"`).
    pub format: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Modification time (seconds since Unix epoch).
    pub mtime_secs: u64,
    /// Modification time (sub-second nanoseconds).
    pub mtime_nanos: u32,
    /// Hex-encoded full-file SHA-256 content digest.
    pub content_hash: String,
}

impl BackingFingerprint {
    /// Compute the full streaming SHA-256 fingerprint of `backing_path` on disk.
    pub fn compute(backing_path: &Path) -> Result<Self> {
        let canonical =
            fs::canonicalize(backing_path).unwrap_or_else(|_| backing_path.to_path_buf());
        let meta = fs::metadata(&canonical).map_err(|e| Error::io(&canonical, e))?;
        let size_bytes = meta.len();

        let modified = meta
            .modified()
            .map_err(|e| Error::io(&canonical, e))?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();

        let content_hash = hash_file_streaming(&canonical)?;
        let format = DiskFormat::from_path(&canonical).as_qemu_str().to_owned();

        Ok(Self {
            path: canonical,
            format,
            size_bytes,
            mtime_secs: modified.as_secs(),
            mtime_nanos: modified.subsec_nanos(),
            content_hash,
        })
    }

    /// Save fingerprint metadata to `meta_path` as JSON.
    pub fn save(&self, meta_path: &Path) -> Result<()> {
        if let Some(parent) = meta_path.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| Error::Protocol {
            protocol: "ephemeral",
            message: e.to_string(),
        })?;
        fs::write(meta_path, json).map_err(|e| Error::io(meta_path, e))?;
        Ok(())
    }

    /// Load fingerprint metadata from `meta_path`.
    pub fn load(meta_path: &Path) -> Result<Option<Self>> {
        if !meta_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(meta_path).map_err(|e| Error::io(meta_path, e))?;
        let parsed: Self = serde_json::from_str(&raw).map_err(|e| Error::Protocol {
            protocol: "ephemeral",
            message: format!("invalid ephemeral metadata: {e}"),
        })?;
        Ok(Some(parsed))
    }
}

/// Create a sparse `qcow2` disk image of `size_gib` GiB (for "Install from ISO").
pub fn create_sparse_qcow2(qemu_img: &Path, disk_path: &Path, size_gib: u64) -> Result<()> {
    if size_gib == 0 {
        return Err(Error::Validation("disk size must be at least 1 GiB".into()));
    }
    if let Some(parent) = disk_path.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }

    run_qemu_img(
        qemu_img,
        &[
            "create",
            "-f",
            "qcow2",
            &disk_path.display().to_string(),
            &format!("{size_gib}G"),
        ],
    )
}

/// Create (or discard and recreate) a `qcow2` overlay backed by `backing_path`,
/// and persist its [`BackingFingerprint`] to `meta_path`.
pub fn recreate_ephemeral_overlay(
    qemu_img: &Path,
    backing_path: &Path,
    overlay_path: &Path,
    meta_path: &Path,
) -> Result<BackingFingerprint> {
    let fingerprint = BackingFingerprint::compute(backing_path)?;

    if overlay_path.exists() {
        fs::remove_file(overlay_path).map_err(|e| Error::io(overlay_path, e))?;
    }
    if let Some(parent) = overlay_path.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }

    run_qemu_img(
        qemu_img,
        &[
            "create",
            "-f",
            "qcow2",
            "-b",
            &fingerprint.path.display().to_string(),
            "-F",
            &fingerprint.format,
            &overlay_path.display().to_string(),
        ],
    )?;

    fingerprint.save(meta_path)?;
    Ok(fingerprint)
}

/// Verify that an existing overlay still matches `expected_backing` (both
/// canonical path and full content/mtime fingerprint).
///
/// Returns `Ok(true)` if the overlay is valid and fresh, `Ok(false)` if the
/// overlay or metadata does not exist yet, and `Err(Error::StaleOverlay)` if
/// the backing image path or content changed.
pub fn verify_ephemeral_overlay(
    expected_backing: &Path,
    overlay_path: &Path,
    meta_path: &Path,
) -> Result<bool> {
    if !overlay_path.exists() {
        return Ok(false);
    }
    let Some(saved) = BackingFingerprint::load(meta_path)? else {
        return Ok(false);
    };
    let canonical_expected =
        fs::canonicalize(expected_backing).unwrap_or_else(|_| expected_backing.to_path_buf());
    if saved.path != canonical_expected {
        return Err(Error::StaleOverlay {
            path: canonical_expected,
        });
    }
    let current = BackingFingerprint::compute(&canonical_expected)?;
    if current != saved {
        return Err(Error::StaleOverlay {
            path: canonical_expected,
        });
    }
    Ok(true)
}

/// Ensure a writable per-VM UEFI NVRAM file exists by copying the OVMF vars
/// template if `dest` is missing (or unconditionally when `overwrite` is true).
///
/// Explicitly makes the copied file owner-writable (`0o644`) because template
/// files in `/nix/store` or `/usr/share` are read-only (`0o444`).
pub fn prepare_ovmf_vars(template: &Path, dest: &Path, overwrite: bool) -> Result<()> {
    if dest.exists() && !overwrite {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    fs::copy(template, dest).map_err(|e| Error::io(dest, e))?;
    let mut perms = fs::metadata(dest)
        .map_err(|e| Error::io(dest, e))?
        .permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "copied OVMF template from /nix/store or /usr/share must be writable by QEMU"
    )]
    perms.set_readonly(false);
    fs::set_permissions(dest, perms).map_err(|e| Error::io(dest, e))?;
    Ok(())
}

/// Attach an ISO image path to `config` (config-level helper).
pub fn attach_iso(config: &mut VmConfig, iso_path: impl Into<PathBuf>) -> Result<()> {
    let path = iso_path.into();
    if !path.is_file() {
        return Err(Error::Validation(format!(
            "ISO file '{}' does not exist",
            path.display()
        )));
    }
    config.iso = Some(path);
    Ok(())
}

/// Eject the ISO image path from `config` (config-level helper).
pub fn eject_iso(config: &mut VmConfig) {
    config.iso = None;
}

fn run_qemu_img(qemu_img: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new(qemu_img)
        .args(args)
        .output()
        .map_err(|e| Error::CommandFailed {
            program: qemu_img.display().to_string(),
            message: e.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(Error::CommandFailed {
            program: qemu_img.display().to_string(),
            message: format!("exit {}: {stderr}", output.status),
        });
    }
    Ok(())
}

fn hash_file_streaming(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| Error::io(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CreationMode;
    use crate::probe::HostCapabilities;

    #[test]
    fn sparse_qcow2_and_ephemeral_overlay_detect_backing_changes_and_path_swaps() {
        let caps = HostCapabilities::probe();
        let Some(qemu_img) = caps.qemu_img else {
            return;
        };

        let tmp = tempfile::tempdir().unwrap();
        let sparse_disk = tmp.path().join("install.qcow2");
        create_sparse_qcow2(&qemu_img.path, &sparse_disk, 4).unwrap();
        assert!(sparse_disk.is_file());
        assert!(fs::metadata(&sparse_disk).unwrap().len() < 1024 * 1024);

        let backing_a = tmp.path().join("mercury-a.img");
        let backing_b = tmp.path().join("mercury-b.img");
        fs::write(&backing_a, vec![0xABu8; 64 * 1024]).unwrap();
        fs::write(&backing_b, vec![0xABu8; 64 * 1024]).unwrap();

        let overlay = tmp.path().join("overlay.qcow2");
        let meta = tmp.path().join("ephemeral.json");

        assert!(!verify_ephemeral_overlay(&backing_a, &overlay, &meta).unwrap());

        let fp1 = recreate_ephemeral_overlay(&qemu_img.path, &backing_a, &overlay, &meta).unwrap();
        assert!(overlay.is_file());
        assert!(verify_ephemeral_overlay(&backing_a, &overlay, &meta).unwrap());

        // Switching vm.toml to a different backing file path must be detected as stale.
        let err = verify_ephemeral_overlay(&backing_b, &overlay, &meta).unwrap_err();
        assert!(matches!(err, Error::StaleOverlay { .. }));

        // Rebuilding backing_a in-place (same size, different content) is detected as stale.
        fs::write(&backing_a, vec![0xCDu8; 64 * 1024]).unwrap();
        let err = verify_ephemeral_overlay(&backing_a, &overlay, &meta).unwrap_err();
        assert!(matches!(err, Error::StaleOverlay { .. }));

        let fp2 = recreate_ephemeral_overlay(&qemu_img.path, &backing_a, &overlay, &meta).unwrap();
        assert_ne!(fp1.content_hash, fp2.content_hash);
        assert!(verify_ephemeral_overlay(&backing_a, &overlay, &meta).unwrap());
    }

    #[test]
    fn attach_and_eject_iso_updates_config() {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("linux.iso");
        fs::write(&iso, b"iso").unwrap();

        let mut cfg = VmConfig::new("live", CreationMode::LiveIso);
        attach_iso(&mut cfg, &iso).unwrap();
        assert_eq!(cfg.iso.as_deref(), Some(iso.as_path()));

        eject_iso(&mut cfg);
        assert!(cfg.iso.is_none());

        assert!(attach_iso(&mut cfg, tmp.path().join("missing.iso")).is_err());
    }
}
