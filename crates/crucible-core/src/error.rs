//! Error types for `crucible-core`.

use std::path::PathBuf;

/// Result alias for `crucible-core` operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by `crucible-core`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A VM name failed validation (invalid characters, empty, or too long).
    #[error("invalid VM name '{name}': {reason}")]
    InvalidVmName {
        /// The rejected VM name.
        name: String,
        /// Human-readable reason for rejection.
        reason: &'static str,
    },

    /// A `vm.toml` configuration failed semantic validation.
    #[error("invalid VM configuration: {0}")]
    Validation(String),

    /// Filesystem I/O failure tied to a specific path.
    #[error("I/O error at '{}': {source}", path.display())]
    Io {
        /// The path involved in the failed operation.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to parse a `vm.toml` file.
    #[error("failed to parse TOML at '{}': {source}", path.display())]
    TomlParse {
        /// Path of the TOML file (or `<memory>` for in-memory parsing).
        path: PathBuf,
        /// Underlying TOML parser error.
        #[source]
        source: toml::de::Error,
    },

    /// Failed to serialize a `vm.toml` document.
    #[error("failed to serialize TOML: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    /// Requested VM does not exist in storage.
    #[error("VM '{0}' not found")]
    VmNotFound(String),

    /// A VM with this name already exists.
    #[error("VM '{0}' already exists")]
    VmAlreadyExists(String),

    /// Could not resolve XDG base directories because `HOME` is unset.
    #[error("cannot resolve XDG directories: HOME environment variable is not set")]
    MissingHomeDir,

    /// A required host binary or virtualization capability is missing.
    #[error("missing host capability: {0}")]
    MissingCapability(String),

    /// An external command (`qemu-img`, `qemu-system-x86_64`, `virtiofsd`, `passt`) failed.
    #[error("command '{program}' failed: {message}")]
    CommandFailed {
        /// Program name or path.
        program: String,
        /// Exit status and stderr summary.
        message: String,
    },

    /// A VM is already running or not running when expected.
    #[error("VM '{name}' state error: {message}")]
    VmState {
        /// VM name.
        name: String,
        /// Description of the unexpected state.
        message: String,
    },

    /// Backing image changed beneath an existing ephemeral overlay.
    #[error("backing image '{}' changed since overlay was created; recreate overlay before boot", path.display())]
    StaleOverlay {
        /// Path to the changed backing image.
        path: PathBuf,
    },

    /// QMP or QEMU Guest Agent protocol error.
    #[error("protocol error ({protocol}): {message}")]
    Protocol {
        /// Protocol name (`qmp`, `qga`, `ppm`, `ssh`).
        protocol: &'static str,
        /// Error detail.
        message: String,
    },

    /// Timed out waiting for a socket, process, or guest response.
    #[error("timed out waiting for {0}")]
    Timeout(String),
}

impl Error {
    /// Wrap an [`std::io::Error`] with the associated path.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
