//! Crucible's native Rust KVM Virtual Machine Monitor (`crucible-vmm`).
//!
//! Designed from first principles (drawing architectural lessons from `crosvm`,
//! Cloud Hypervisor, and Firecracker) to replace QEMU with a zero-BQL, VirtIO-first,
//! UEFI-capable Linux VMM with native Skydive-inspired Computer-Use primitives.

pub mod acpi;
pub mod boot;
pub mod checkpoint;
pub mod cua;
pub mod cua_server;
pub mod display_proto;
pub mod error;
pub mod firmware;
pub mod kvm;
pub mod layout;
pub mod machine;
pub mod memory;
pub mod pci;
pub mod pflash;
pub mod serial;
pub mod smbios;
pub mod tpm;
pub mod virtio;

pub use checkpoint::{CheckpointInfo, RewindReport, SnapshotSupport};
pub use cua::{
    ActionBatch, BatchReport, CuaAction, DamageRect, FrameMeta, FrameSurface, InputActuator,
    MouseButton, PointerCoord, execute_batch,
};
pub use cua_server::{CuaRequest, CuaResponse, CuaServer, ReleaseInputSource};
pub use error::{Result, VmmError};
pub use kvm::GuestOsFamily;
pub use machine::{
    BootSource, DiskSpec, RunBudget, SharedFsSpec, StopReason, VmLifecycleState, VmRunSummary,
    VmSpec, VmmControlHandle, VmmMachine, VmmRuntime, VmmRuntimeHandle,
};
