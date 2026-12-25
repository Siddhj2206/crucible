# Crucible VMM & Native Computer-Use Roadmap

> **Goal**: Replace QEMU with a modern, memory-safe, Rust-native KVM Virtual Machine Monitor (`crucible-vmm`) designed from the ground up for **instant Linux desktop VMs** (zero-copy Wayland/EGL 3D, UEFI Secure Boot, TPM 2.0, 0% idle CPU) and **first-class AI agent Computer-Use** (Skydive-style live perception, event-driven UI change detection, atomic action batches, and sub-50ms CoW rollback).

## Why replace QEMU?

QEMU is a 20-year-old C codebase carrying decades of legacy PC hardware (i440FX, floppy, ISA DMA, PS/2, VGA text mode, SeaBIOS) and a **Big Giant Lock (BQL)** where device emulation, display rendering, timers, and QMP contend on one main loop. That architecture causes:

- **Display/GPU stalls** under heavy guest workloads (compositor + browser + terminal — `#23`).
- **Process & IPC overhead**: marshaling DMA-BUF handles and input events over D-Bus + JSON QMP sockets instead of direct shared memory + `eventfd` rings.
- **Slow, blind agent loops**: agents must poll static screenshots, guess coordinates, send QMP events one by one, and sleep blindly.
- **Fragile CLI orchestration**: 100+ positional flags, comma escaping, and version-dependent quirks.

## Architectural Principles (Learned from crosvm, Cloud Hypervisor, and Firecracker)

> **Reuse & Attribution**: Where battle-tested permissively licensed components exist—especially from **crosvm** (BSD-3-Clause, The ChromiumOS Authors), **rutabaga_gfx**, and **Cloud Hypervisor** (Apache-2.0)—we adapt and build on them with explicit attribution rather than reinventing complex standards from scratch.

1. **Full desktop VMM, UEFI-first (no legacy BIOS)**: Not a stripped-down microVM. Primary boot target is **UEFI (OVMF + Secure Boot)** over PCIe ECAM + MSI-X + ACPI + TPM 2.0 CRB so any unmodified Linux desktop ISO boots out of the box. Direct 64-bit Linux `bzImage` boot is kept as an optional sub-200ms fast path for headless agent sandboxes.
2. **Zero BQL, 0% idle CPU**: Each vCPU runs in its own OS thread; VirtIO devices wake dedicated `epoll` workers directly from KVM via `ioeventfd` and inject interrupts via `irqfd`. No polling loops, no `thread::sleep`.
3. **Zero-copy display into Triton**: `virtio-gpu` (2D + Rutabaga/Venus Vulkan 3D) shares `memfd` / DMA-BUF buffers directly with Crucible's Triton GLES3 renderer over a dedicated UNIX socket + `SCM_RIGHTS` fence — no D-Bus hop.
4. **Native Computer-Use (Skydive semantics) built into the VMM**:
   - **Damage-driven perception**: The VMM intercepts `virtio-gpu` `RESOURCE_FLUSH` dirty rectangles, enabling instant `wait_for_change` and `wait_for_idle(quiet_ms)` without polling or diffing unchanged frames.
   - **Live stream + exact 1:1 input**: Stream delta frames to multimodal agents while injecting coordinate-normalized `virtio-input` batches (`click`, `drag`, `type`, `hotkey`, `wait_for_change`, `capture`) atomically.
   - **Hybrid vision + semantics**: Lightweight guest helper over `virtio-vsock` exposes AT-SPI accessibility trees, clipboard, and instant `exec` with zero network/SSH dependency.
   - **Instant CoW checkpoints**: Dirty-page tracking (`KVM_GET_DIRTY_LOG`) + disk overlays let agents snapshot before risky actions and rewind in milliseconds.
5. **Tightly isolated `unsafe` boundary**: `unsafe_code = "deny"` across the entire VMM except the two audited kernel-ABI modules (`kvm.rs` for `/dev/kvm` ioctls and `memory.rs` for guest `mmap`/`memfd`).
6. **Full advantage of modern Linux & x86_64 virtualization hardware**:
   - **CPU/KVM**: `host-passthrough` CPUID (AVX2/AVX-512/AES-NI/SHA), in-kernel `X2APIC` + `TSC_DEADLINE` + `KVM_CLOCK`, `ioeventfd` + `irqfd` + MSI-X direct delivery (zero userspace exit on VirtIO kick/completion).
   - **GPU/Display**: Vulkan Venus (`rutabaga_gfx`) + `virtio-gpu` blob resources (`VIRTIO_GPU_F_RESOURCE_BLOB`) + `DMA-BUF` zero-copy `SCM_RIGHTS` directly into Triton's Wayland/EGL surface.
   - **Storage & Memory**: `memfd`-backed RAM (`MAP_SHARED`, THP/hugepage-ready), `io_uring` async `virtio-blk`, `virtio-balloon` free-page reporting, and KVM dirty-ring/dirty-log CoW checkpoints.
   - **Security & Isolation**: UEFI OVMF + optional Secure Boot (`KVM_CAP_X86_SMM`), TPM 2.0 CRB (`swtpm`), rootless `passt --vhost-user` networking, `virtio-vsock` host↔guest RPC, and seccomp-bpf per-device sandboxing (adapted from `crosvm`).

---

## Phased Delivery Plan

### Phase 1 — Core KVM Engine, Direct Linux Boot & CUA Protocol Foundation *(In Progress)*
- [x] `crates/crucible-vmm` workspace crate with audited `/dev/kvm` ioctl wrapper (`kvm.rs`) and `memfd`-backed `GuestMemory` (`memory.rs`).
- [x] x86_64 vCPU lifecycle: `KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`, host CPUID passthrough, long-mode / 64-bit Linux boot protocol (`bzImage` + `boot_params` + E820 memory map + GDT + identity page tables).
- [x] Minimal hardware: 16550 UART serial console (`COM1`) with non-blocking host I/O + clean shutdown/halt handling.
- [x] VirtIO-MMIO v2 transport (`virtio::mmio`) with `ioeventfd` + `irqfd` readiness and first VirtIO devices (`virtio-rng` + `virtio-console`).
- [x] Native **Computer-Use Control Plane** (`cua.rs`): Skydive-inspired schema and engine primitives — `Framebuffer` with damage-rect tracking & generation counters, event-driven `wait_for_change` / `wait_for_idle`, normalized 1:1 coordinate mapping, and atomic `ActionBatch` (`move`, `click`, `double_click`, `drag`, `scroll`, `type_text`, `hotkey`, `wait_for_change`, `capture`).
- [x] End-to-end KVM integration tests: run raw x86_64 guest bytecode AND boot the host's real Linux kernel (`vmlinuz`) through early boot onto the serial console.

### Phase 2 — Modern VirtIO Storage, Networking, Vsock & Fast Micro-VMs
- [ ] `virtio-blk` backed by async preadv/pwritev (`io_uring` fast path) with raw + qcow2 read/write and CoW overlay support.
- [ ] `virtio-net` via `vhost-user-net` directly connected to rootless `passt --vhost-user` (zero-copy packet path, no root/TAP).
- [ ] `virtio-vsock` (`/dev/vhost-vsock`) for host↔guest agent RPC (`exec`, clipboard, AT-SPI semantic tree) without SSH or QGA.
- [ ] `virtio-fs` via `vhost-user-fs` (`virtiofsd`) for fast host↔guest shared folders.
- [ ] CLI integration: `crucible run --engine vmm` for instant Linux kernel + rootfs agent sandboxes (<300ms boot).

### Phase 3 — PCIe ECAM, ACPI, UEFI (OVMF Secure Boot) & TPM 2.0 (Boot Any Unmodified ISO)
- [x] PCIe ECAM configuration space (`0xB000_0000`) + Q35 modern host/LPC bridge + BAR sizing + VirtIO-PCI modern IDs.
- [x] Minimal ACPI table generator (RSDP, MADT, MCFG with checksums) + `fw_cfg` (PIO + DMA `etc/e820`) + CMOS RAM sizing + ACPI PM Timer/S5 poweroff.
- [x] Dual `pflash` mapping (`OVMF_CODE.fd` read-only + `OVMF_VARS.fd` writable below 4 GiB) booting real OVMF UEFI firmware from `0xFFFF_FFF0` through SEC → PEI → DXE on `/dev/kvm`.
- [ ] Full VirtIO-PCI modern capability registers + MSI-X (`KVM_SIGNAL_MSI` / `irqfd`) + SMM (`KVM_CAP_X86_SMM`) for Secure Boot.
- [ ] TPM 2.0 CRB MMIO device wired directly to `swtpm` Unix socket.
- [ ] `virtio-blk` / `virtio-scsi` CD-ROM boot from unmodified `.iso` images.

### Phase 4 — VirtIO-GPU (2D + 3D Venus/Rutabaga) & Zero-Copy Triton Display
- [ ] `virtio-gpu` 2D scanout backed by shared `memfd` directly mapped into Triton's Wayland/GLES3 viewport (0 copies, instant damage rects).
- [ ] `virtio-gpu` 3D (Rutabaga / Virgl / Vulkan Venus) with zero-copy DMA-BUF `SCM_RIGHTS` handoff straight into Triton EGL.
- [ ] `virtio-input` (keyboard + absolute tablet + multi-touch gestures `#21`) + `virtio-snd` (PipeWire).
- [ ] Live Skydive-style frame stream over `cua.sock` (damage-triggered frames + atomic input batches + `wait_for_change` / `wait_for_idle`).

### Phase 5 — Instant CoW Checkpoints, Live Migration & Full QEMU Retirement
- [ ] Dirty-page tracking (`KVM_GET_DIRTY_LOG`) + vCPU/device state serialization for sub-50ms VM checkpoints and agent rollback (`crucible snapshot` / `#13`).
- [ ] `virtio-balloon` dynamic host RAM reclaim + idle vCPU power efficiency.
- [ ] Make `crucible-vmm` the default engine for all Linux VMs in Crucible GUI & CLI; keep QEMU only as an optional fallback until feature-complete, then retire it.
