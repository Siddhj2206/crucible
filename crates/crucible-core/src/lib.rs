//! Core VM orchestration library for Crucible.
//!
//! Owns `vm.toml` storage, XDG runtime state paths, host capability probing,
//! QEMU / `virtiofsd` / `passt` process supervision, `qcow2` overlays, QMP,
//! and serial console / guest exec protocols.

pub mod config;
pub mod error;
pub mod paths;
pub mod probe;

pub use config::{
    CreationMode, DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, GraphicsMode, MIN_MEMORY_MIB, NetworkConfig,
    PortForward, PortProtocol, SharedFolder, VmConfig,
};
pub use error::{Error, Result};
pub use paths::{MAX_VM_NAME_LEN, RuntimePaths, StorageLayout, VmPaths, validate_vm_name};
pub use probe::{
    BinaryInfo, GraphicsBackend, GraphicsCapabilities, HostCapabilities, KvmStatus, OvmfFirmware,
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
