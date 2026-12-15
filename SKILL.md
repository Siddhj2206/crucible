---
name: crucible
description: Drive local Linux KVM VMs directly via the `crucible` CLI (boot disk images/ISOs, inspect status, tail serial console, take PNG screenshots, execute guest commands).
---

# Crucible CLI

Use `crucible` directly from the shell — no MCP server or background daemon required. Always pass `--json` when parsing output programmatically (diagnostics/tracing go to `stderr`).

## Quick start

```bash
# Check host KVM, QEMU, OVMF, passt, virtiofsd, and 3D graphics readiness
crucible doctor --json

# Create a VM from a BuildStream/OS disk image (boots via qcow2 overlay)
crucible create mercury --disk /path/to/disk.img --port 2222:22 --json

# Boot headless in the background (returns once QEMU passes QMP readiness)
crucible run mercury --ephemeral --headless --detach --json

# Or boot any .img/.qcow2/.iso file directly without creating a named VM first
crucible run /path/to/disk.img --ephemeral --headless --detach --json
```

Note: `crucible run` supervises QEMU and helper processes in the foreground by default, or in a detached background session with `--detach` (`-d`). Either way, helpers and runtime files are torn down cleanly when the VM stops.

## Runtime inspection & control

```bash
# Honest live state (state, pid, display_size, guest_agent, serial_ready)
crucible status mercury --json

# Read the last 100 lines of boot/serial output, or stream live (NDJSON with --json)
crucible console mercury --tail 100
crucible console mercury --follow --json

# Capture a PNG screenshot with exact pixel dimensions (via QMP screendump)
crucible screenshot mercury -o /tmp/mercury.png --json

# Execute a command inside the guest (uses qemu-guest-agent first; falls back to SSH over passt
# when networking is online and a TCP port forward to guest port 22 is configured)
crucible exec mercury -- uname -a
crucible exec mercury --user root --json -- systemctl is-system-running

# Graceful ACPI shutdown (waits for guest exit before escalating), or immediate force-stop
crucible stop mercury --json
crucible stop mercury --force --json
```

## Management

```bash
crucible list --json
crucible create fedora --iso ~/Downloads/fedora.iso --size-gib 32 --json
crucible create live-test --live --iso ~/Downloads/fedora.iso --json
crucible rm fedora --force --json
```

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | General runtime / I/O / protocol error |
| `2` | Invalid arguments, malformed `vm.toml`, or config validation error |
| `3` | VM not found or missing required host capability |
| `4` | VM state conflict (already running, not running, or stale backing overlay) |

For `crucible exec`, the guest process exit code (`0`–`255`) is returned directly; signal termination maps to `1`.

## Storage layout

- Persistent VM configs and disks: `~/.local/share/crucible/vms/<name>/` (`vm.toml`, `disk.qcow2`, `overlay.qcow2`, `overlay.meta.json`, `ovmf_vars.fd`)
- Runtime sockets, locks, and disposable overlays: `~/.local/state/crucible/<name>/` (`vm.lock`, `qmp.sock`, `serial.sock`, `serial.log`, `qga.sock`, `passt.sock`, `known_hosts`, `qemu.pid`, `state.json`, `ephemeral-overlay.qcow2`, `ephemeral.json`)
