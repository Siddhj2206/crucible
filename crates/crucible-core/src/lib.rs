//! Core VM orchestration library for Crucible.
//!
//! Owns `vm.toml` storage, XDG runtime state paths, host capability probing,
//! native `crucible-vmm` / `virtiofsd` / `passt` / `swtpm` process supervision,
//! raw CoW overlays, zero-copy `display.sock` sessions, and serial console /
//! guest exec protocols.

pub mod config;
pub mod console;
pub mod disk;
pub mod display;
pub mod error;
pub mod guest;
pub mod guestd;
pub mod helpers;
pub mod ops;
pub mod paths;
pub mod probe;
pub mod supervisor;

pub use config::{
    CreationMode, DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, FeatureMode, GraphicsMode, MIN_MEMORY_MIB,
    NetworkConfig, OsProfile, PortForward, PortProtocol, SharedFolder, VmConfig, detect_os_profile,
};
pub use console::{
    BoundedLineBuffer, DEFAULT_MAX_LINE_BYTES, follow_serial, follow_serial_chunks,
    is_serial_ready, read_serial_log,
};
pub use disk::{
    BackingFingerprint, attach_iso, create_sparse_raw, eject_iso, is_qcow2_file, prepare_ovmf_vars,
    recreate_raw_overlay, verify_ephemeral_overlay,
};
pub use display::{
    DisplayCommand, DisplayDmaBuf, DisplayDmaBufPlane, DisplayEvent, DisplaySession, RgbaFrame,
};
pub use error::{Error, Result};
pub use guest::{
    GuestExecOutput, GuestExecStatus, ScreenshotInfo, VmSession, VmStatus,
    build_ssh_remote_command, exec_in_guest, exec_via_ssh, query_vm_session, query_vm_status,
    validate_ssh_user,
};
pub use guestd::{
    CRUCIBLE_GUESTD_PORT, GuestdClient, GuestdRequest, GuestdResponse, derive_vsock_cid,
};
pub use helpers::{LaunchOptions, build_passt_args, build_swtpm_args, build_virtiofsd_args};
pub use ops::{create_vm, delete_vm, mount_shared_folder, set_vm_iso};
pub use paths::{MAX_VM_NAME_LEN, RuntimePaths, StorageLayout, VmPaths, validate_vm_name};
pub use probe::{
    BinaryInfo, GraphicsBackend, GraphicsCapabilities, HostCapabilities, HostResources, KvmStatus,
    OvmfFirmware,
};
pub use supervisor::{
    ProcessIdentity, RuntimeState, VmLifecycleLock, VmSupervisor, VmmHandshake,
    cleanup_runtime_files, cleanup_stale_runtime, configure_detached_session, is_pid_alive,
    is_vm_running, redirect_stdio_to_devnull, stop_running_vm, vmm_control_command,
};

/// Default XDG application identifier used for `~/.local/share/crucible` and
/// `~/.local/state/crucible`.
pub const APP_ID: &str = "crucible";

#[cfg(test)]
mod tests {
    use super::APP_ID;

    #[test]
    fn app_id_is_stable() {
        assert_eq!(APP_ID, "crucible");
    }
}
