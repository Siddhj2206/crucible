# Crucible

A fast, lightweight, Wayland-native Linux VM manager and agent-first CLI written in Rust (native KVM/VirtIO VMM, no QEMU, no libvirt). Roadmap and live work items live in **GitHub Issues** (starting from `#1`).

## Stack boundaries

- **Crucible (this repo)** — native VMM (`crucible-vmm`), VM orchestration (`crucible-core`), guest agent (`crucible-guestd`), agent-first CLI, and Wayland GUI (`crucible`).
  - Persistent VM data: `~/.local/share/crucible/vms/<name>/` (`vm.toml`, raw sparse `.img` disks).
  - Runtime sockets & PID files: `~/.local/state/crucible/<name>/` (`vmm.sock`, `cua.sock`, `display.sock`, `serial.sock`).
- **`triton` (`../triton`)** — shared Wayland + GLES3 UI stack (`triton-engine`, `triton-kit`, `triton-design`) and HIG (`../triton/docs/hig/`). Crucible depends on these crates directly via git; when iterating locally across both repos, add a gitignored `.cargo/config.toml` with `[patch."https://github.com/projectsolstice/triton.git"]` pointing at `../triton/crates/*`.
- **`mercury` (`../mercury`)** — immutable bootc base OS and BuildStream disk images (primary OS-dev test target for Crucible).

## Workflow & rules

- Run `mise run setup` once per checkout (links host `libxkbcommon` without `-devel` packages and installs the `commit-msg` hook).
- `mise run check` (fmt, clippy with `-D warnings`, workspace + doc tests) must pass before a commit.
- Commit subjects are `area: what changed` with a lowercase area (`core:`, `cli:`, `gui:`, `docs:`, `ci:`, `chore:`).
- Work on feature branches targeting `main`. Link `Closes #<n>` in PRs; do not duplicate live issue checklists in markdown.
- **No libvirt, no SPICE/VNC, no legacy hardware emulation** (see `#1` for explicit non-goals; minimal COM1 UART, CMOS/RTC, and KVM in-kernel PIT2 are permitted solely as x86_64 OVMF/Linux early-boot platform minimums — never legacy VGA/IDE/PS2/floppy/BIOS).
- **Idle CPU principle**: never use `std::thread::sleep` for polling; wait on events/sockets/pidfds.

## Design system (Triton HIG)

When working on Crucible's GUI, follow Triton's HIG in `../triton/docs/hig/`:
- `foundations.md` — tokens, materials, typography, motion, Calm vs. Expressive dial.
- `patterns.md` — user-intent → `triton-kit` decision tables and known kit/engine gaps.
- `layers.md` — what belongs in `triton-design`, `triton-engine`, `triton-kit`, or app code.
