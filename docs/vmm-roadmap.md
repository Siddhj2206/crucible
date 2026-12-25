# Crucible VMM Architecture & Roadmap

> **Mandate**: Build a fast, modern, lightweight, Wayland-native Linux desktop VMM (`crucible-vmm`) to replace QEMU — **not** a microVM, and **not** a legacy-hardware emulator.
>
> **Near-term North Star**: Boot an unmodified **Fedora Workstation Live ISO** with **UEFI Secure Boot + TPM 2.0 + 3D Vulkan Venus acceleration**, install cleanly onto a virtual disk inside Crucible's Triton GUI, and reboot into the installed system.
>
> **Future Target**: Unmodified **Windows 11 ISOs** as a clean additive milestone.
>
> **Core Differentiator**: Native, first-class **Computer-Use (CUA)** for AI agents (Skydive semantics: event-driven `DamageRect` perception, 1:1 coordinate actuation, human+agent co-pilot takeover, `virtio-vsock` guest RPC, sub-50ms CoW checkpoints).

---

## 1. Strategic Principle: *"Own the Chassis & UX Plane, Reuse the Heavy Engines"*

We avoid both traps: forking all of `crosvm` (~400k LoC of ChromeOS/minijail glue) and hand-rolling kernel ABIs, 3D wire protocols, or read-write `qcow2` allocators.

| Layer | Strategy | Component & Attribution |
| :--- | :--- | :--- |
| **KVM ABI & Bindings** | Reuse (`rust-vmm`) | `kvm-ioctls`, `kvm-bindings` (Apache-2.0 / BSD-3-Clause) |
| **Guest Memory & Queues** | Reuse (`rust-vmm`) | `vm-memory`, `vmm-sys-util`, `virtio-queue` |
| **3D GPU (Venus / Virgl)** | Reuse (`crosvm`) | `rutabaga_gfx` (BSD-3-Clause, ChromiumOS `crosvm`) |
| **Net / FS / Vsock** | Reuse (`vhost`) | `vhost` (`vhost-user-frontend` → `passt --vhost-user`, `virtiofsd`) + `/dev/vhost-vsock` |
| **TPM 2.0** | Hybrid | Supervised `swtpm` + custom ~300-LoC `tpm-crb` MMIO (`0xFED4_0000`) & `ACPI TPM2` |
| **Machine, PCIe, ACPI, UEFI Flash/SMM** | Own & Build | `crucible-vmm`: generic `PciEndpoint`, Q35 PCIe ECAM, ACPI `DSDT`/`FADT`/`MADT`/`MCFG`, CFI `pflash01`, SMM TSEG |
| **Storage, Input, Sound** | Own & Build | `io_uring` `virtio-blk` (sparse raw + `FICLONE` reflinks + RO `qcow2`), RO `virtio-scsi` CD-ROM, `virtio-input` mux, `virtio-snd` (PipeWire) |
| **Display & CUA Engine** | Own & Build | Native `display.sock` (`SCM_RIGHTS` DMA-BUF / shared `memfd` → Triton GLES3) + `cua.sock` (`ScanoutBroker`, `VirtioInputMux`, `CheckpointEngine`) |

---

## 2. Target Architecture

### Process Model
Per-VM daemon worker (`crucible vmm-worker --vm <name>`, supervised via `flock` + `pidfd`) paired with out-of-process `PR_SET_PDEATHSIG` helpers (`passt`, `virtiofsd`, `swtpm`):
- **`display.sock`** (`SOCK_SEQPACKET` + `SCM_RIGHTS` DMA-BUF / `memfd`, evdev input, EDID resize) → Triton GUI
- **`cua.sock`** (damage events, GPU-blitted `memfd` capture ring, `ActionBatch`, `checkpoint`/`rewind`) → AI agents / CLI
- **`vmm.sock`** (lifecycle, hotplug, snapshots) → CLI / supervisor

Benefits: seamless headless ↔ GUI attach/detach, concurrent human + agent co-pilot with automatic stuck-key cleanup on takeover, and per-thread `seccomp-bpf` fault isolation.

### Guest Physical Memory Map (`memfd` + `MADV_HUGEPAGE`)
- `0x0000_0000 .. 0x8000_0000` (0 – 2 GiB): **Low Guest RAM** (top 32 MiB carvable as **TSEG SMRAM** when SMM/Secure Boot is enabled)
- `0x8000_0000 .. 0xE000_0000` (2 – 3.5 GiB): **32-bit PCI MMIO Window** (1.5 GiB, declared in ACPI `DSDT` `_CRS`)
- `0xE000_0000 .. 0xF000_0000` (256 MiB): **PCIe ECAM** (`MCFG`)
- `0xFEC0_0000` IOAPIC | `0xFED4_0000` **TPM 2.0 CRB** | `0xFEE0_0000` LAPIC
- `0xFF00_0000 .. 0x1_0000_0000`: **CFI `pflash01`** (`OVMF_VARS.fd` + `OVMF_CODE.fd`)
- `0x1_0000_0000 .. +high_ram`: **High Guest RAM**
- `ROUND_UP(4 GiB + high_ram, 4 GiB) .. +16 GiB`: **64-bit Prefetchable PCIe MMIO Window** (hosts `virtio-gpu` 4–8 GiB `RESOURCE_BLOB` BAR2)

### Zero-BQL, 0.0% Idle CPU Execution
- 1 OS thread per vCPU, no global BQL.
- `SIGRTMIN` + `kvm_run.immediate_exit = 1` for microsecond pause/snapshot/shutdown (never hangs on `HLT`).
- `KVM_IOEVENTFD` on VirtIO notify BARs + `KVM_SET_GSI_ROUTING` + `KVM_IRQFD` for MSI-X delivery directly into the in-kernel LAPIC.
- Idle vCPUs sleep in KVM `HLT`; device workers sleep in `epoll` / `io_uring_enter`.

### Future Windows 11 Architectural Commitments (Zero Rewrite Later)
- Generic `trait PciEndpoint` (not VirtIO-only) so `io_uring`-backed **NVMe 1.4** and **USB 3.0 xHCI** drop in cleanly for unmodified Windows 11 `boot.wim`.
- `GuestOsFamily` (`LinuxKvm` vs `WindowsHyperV`) reserving Hyper-V CPUID/MSR leaves (`0x4000_0000+`).
- Real CFI `pflash01` + SMM + `tpm-crb` + SMBIOS 3.0 (shared with Fedora).
- `fw_cfg` `etc/ramfb` (~80 LoC) linear UEFI GOP framebuffer so Windows `BasicDisplay.sys` never black-screens before WDDM loads — with zero legacy VGA emulation.

---

## 3. Phased Milestones

### Milestone 0 — Core Engine Reset (`rust-vmm`, SMP, `ioeventfd`/`irqfd`)
- Replace hand-rolled `kvm.rs` with `kvm-ioctls` + `kvm-bindings`.
- Move `PCI_MMIO_HOLE_START` to `0x8000_0000` (2 GiB), add `MADV_HUGEPAGE`, and integrate `vm-memory` / `vmm-sys-util`.
- Refactor `PciBus` around `trait PciEndpoint` with `KVM_IOEVENTFD` + `KVM_SET_GSI_ROUTING` + `KVM_IRQFD` MSI-X routing.
- Replace single-vCPU loop with multi-threaded `VmmRuntime` (1 thread/vCPU, SMP AP bringup, `SIGRTMIN` pause/shutdown barrier, thin `TestHarness` for existing KVM tests).
- **Exit**: Multi-vCPU Linux + OVMF UEFI boot with 0.0% idle CPU and zero vCPU MMIO exits on VirtIO notify fast path.

### Milestone 1 — Full UEFI Platform, ACPI `_CRS`, CFI `pflash01` & Storage
- Implement `CfiPflash01` (`OVMF_VARS.fd` persistent UEFI NVRAM), real UTC `CmosRtc`, `FADT` `RESET_REG` (`0xCF9`), ACPI `PWRB`, `SMBIOS 3.0`, and full `DSDT` (`PNP0A08` PCI0 `_CRS` 32/64-bit windows + `_PRT`).
- Upgrade `virtio-blk` to `virtio-queue` + async `io_uring` (`DISCARD`/`WRITE_ZEROES` + `FICLONE` reflinks + RO `qcow2` backing).
- Implement read-only `virtio-scsi` CD-ROM + `fw_cfg` `bootorder`.
- **Exit**: Stock Fedora Workstation Live ISO boots through UEFI → GRUB → `dracut` → GDM (2D), and UEFI `BootOrder` persists across resets.

### Milestone 2 — Native Triton Display Socket, Input, `passt` Net & Daemon
- Spawn `crucible vmm-worker` from `crucible-core::VmSupervisor` alongside `passt --vhost-user` and `virtiofsd`.
- Wire `vhost-user` PCI frontends (`virtio-net`, `virtio-fs`) + `/dev/vhost-vsock`.
- Implement `virtio-input` (Keyboard + Tablet + Relative Mouse), `virtio-gpu` EDID dynamic resize + cursor plane, and shared-`memfd` `display.sock` into Triton `ViewportManager`.
- **Exit**: Fedora Workstation Live ISO installs to virtual disk inside Triton GUI and reboots cleanly into the installed OS.

### Milestone 3 — 3D Acceleration (`rutabaga_gfx` Venus/Virgl + DMA-BUF) & Audio
- Integrate `rutabaga_gfx` + 64-bit BAR2 `RESOURCE_BLOB` dynamic KVM slots + zero-copy `DMA-BUF` `SCM_RIGHTS` & `sync_file` fences into Triton GLES3.
- Implement `virtio-snd` wired to host PipeWire.
- **Exit**: Hardware-accelerated GNOME Wayland (Venus/Virgl) at 60–120 FPS + working PipeWire audio + ~0% idle host CPU.

### Milestone 4 — TPM 2.0 CRB & UEFI Secure Boot (`SMM`) — *Linux North Star Complete*
- Implement `tpm-crb` MMIO (`0xFED4_0000`) + `ACPI TPM2` → `swtpm`.
- Implement `KVM_CAP_X86_SMM` + Q35 MCH `TSEG` + `0xB2` broadcast SMI + SMM-gated `CfiPflash01` using `OVMF_CODE.secboot.fd`.
- **Exit**: Unmodified Fedora Workstation Live ISO boots with `SecureBoot enabled` + `/dev/tpmrm0`, installs with LUKS + TPM2, and replaces QEMU as Crucible's default Linux engine.

### Milestone 5 — First-Class Skydive CUA, `crucible-guestd` & Sub-50ms CoW Checkpoints
- Expose `cua.sock` (`ScanoutBroker`, GPU-blitted `memfd` capture ring, `VirtioInputMux` human/agent arbitration, `ActionBatch`).
- Ship static `crucible-guestd` over `virtio-vsock` (AT-SPI2 tree, Unicode text/clipboard, `exec`).
- Implement KVM dirty-ring + CoW memory/disk epoch `checkpoint` / `rewind` (<50 ms).

### Milestone 6 — Windows 11 Track
- KVM Hyper-V enlightenments (`GuestOsFamily::Windows`) + `ACPI WAET` + `fw_cfg` `etc/ramfb`.
- `io_uring`-backed NVMe 1.4 (`PciEndpoint`) + USB 3.0 xHCI + one-click `virtio-win` driver ISO.
