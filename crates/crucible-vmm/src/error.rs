use thiserror::Error;

/// Errors produced by Crucible's native KVM Virtual Machine Monitor.
#[derive(Debug, Error)]
pub enum VmmError {
    #[error("failed to open /dev/kvm: {0}")]
    KvmOpen(#[source] std::io::Error),

    #[error("unsupported KVM API version {0} (expected 12)")]
    UnsupportedKvmApi(i32),

    #[error("KVM ioctl {op} failed: {source}")]
    KvmIoctl {
        op: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("guest memory error: {0}")]
    Memory(String),

    #[error("invalid Linux kernel image: {0}")]
    InvalidKernel(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("vCPU entry failed (hardware_entry_failure_reason = {reason:#x}, cpu = {cpu})")]
    VcpuFailEntry { reason: u64, cpu: u32 },

    #[error("KVM internal error (suberror = {suberror:#x})")]
    VcpuInternalError { suberror: u32 },

    #[error("unsupported VM configuration: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, VmmError>;
