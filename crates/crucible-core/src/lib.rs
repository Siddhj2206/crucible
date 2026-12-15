//! Core VM orchestration library for Crucible.
//!
//! Owns `vm.toml` storage, XDG runtime state paths, host capability probing,
//! QEMU / `virtiofsd` / `passt` process supervision, `qcow2` overlays, QMP,
//! and serial console / guest exec protocols.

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
