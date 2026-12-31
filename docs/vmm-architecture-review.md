# Crucible VMM — Architectural Review & Redo Handoff

> **Status:** Handoff document for starting the VMM internal redo in a fresh session.
> **Consultation Source:** GPT-6.3 Astra (medium), full read-only review of `crates/crucible-vmm/`, `crates/crucible-core/`, and `packaging/flatpak/`.
> **Branch / Base Commit:** `feat/crucible-vmm` (HEAD `8a21da3` + verified uncommitted working-tree changes below).

---

## Verified Baseline Before Starting the Redo

All of the following were verified end-to-end on real **Fedora 45 Workstation Live** (`/var/home/sid/.cache/crucible-test/Fedora-Workstation-Live-45-1.4.x86_64.iso`) under **Vulkan Venus 3D** with `./target/release/crucible`:

- **Zero QEMU / QMP / QGA / D-Bus:** `qemu.rs`, `qmp.rs`, `tokio`, `zbus`, `base64` removed; `crucible doctor --json` reports `recommended: "venus"`, `display_backends: ["crucible-native"]`, no `qemu`/`qemu_img` fields.
- **Flatpak-first graphics & helpers:** `packaging/flatpak/io.github.siddhj2206.crucible.yml` bundles `virglrenderer 1.3.0` (`-Dvenus=true`), `passt`, `swtpm`, `virtiofsd`, and OVMF.
- **Idle CPU:** **`7.5%`** total VMM instantaneous CPU at settled GNOME Welcome desktop (down from `234%`), with **every `virtio-slot-*` host thread at `0.0%`** (fixed `VirtioScsiCdrom` `eventq` spin loop in `crates/crucible-vmm/src/virtio/scsi.rs` and `VirtioSnd` timerfd TX pacing in `snd.rs`).
- **Graphics & Visuals:** Clean `1280×800` scanout (32px bottom padding bug fixed), accurate colors on both live GUI DMA-BUF viewport and CLI `crucible screenshot` (`virgl.rs` BGRA→RGBA swizzle), GUI auto-attaches to `display.sock`, legible dark-scrim badges, `Contain` card thumbnails.
- **Networking & Logs:** `passt` (`vhost-user-net`) connected cleanly in GNOME, `vhost-vsock` fixed, `vmm.log` is 0 bytes, `*.sock.repair` cleaned up on stop.
- **Checks:** `mise run check` (`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, workspace + doc tests) and `cargo build --release -p crucible` pass cleanly.

### Current Uncommitted Working Tree (commit as Phase 0 baseline before starting Phase 1)

```text
M AGENTS.md
 M Cargo.lock
 M Cargo.toml
 M README.md
 M crates/crucible-core/Cargo.toml
 M crates/crucible-core/src/config.rs
 M crates/crucible-core/src/disk.rs
 M crates/crucible-core/src/display.rs
 M crates/crucible-core/src/error.rs
 M crates/crucible-core/src/guest.rs
 M crates/crucible-core/src/lib.rs
 M crates/crucible-core/src/ops.rs
 M crates/crucible-core/src/paths.rs
 M crates/crucible-core/src/probe.rs
 D crates/crucible-core/src/qemu.rs
 D crates/crucible-core/src/qmp.rs
 M crates/crucible-core/src/supervisor.rs
 M crates/crucible-vmm/src/checkpoint.rs
 M crates/crucible-vmm/src/cua.rs
 M crates/crucible-vmm/src/memory.rs
 M crates/crucible-vmm/src/virtio/gpu.rs
 M crates/crucible-vmm/src/virtio/pci.rs
 M crates/crucible-vmm/src/virtio/scsi.rs
 M crates/crucible-vmm/src/virtio/snd.rs
 M crates/crucible-vmm/src/virtio/vhost_pci.rs
 M crates/crucible-vmm/src/virtio/virgl.rs
 M crates/crucible/src/cli.rs
 M crates/crucible/src/gui/mod.rs
 M crates/crucible/src/gui/state.rs
 M crates/crucible/src/gui/view/dialogs.rs
 M crates/crucible/src/gui/view/library.rs
 M crates/crucible/src/gui/viewport.rs
 M crates/crucible/src/gui/watcher.rs
 M crates/crucible/tests/cli_smoke.rs
 M packaging/flatpak/io.github.siddhj2206.crucible.desktop
 M packaging/flatpak/io.github.siddhj2206.crucible.metainfo.xml
 M packaging/flatpak/io.github.siddhj2206.crucible.yml
?? crates/crucible-core/src/helpers.rs
```

### Real Visual QA Command Reference (Keep Passing After Every Phase)

- Cached Fedora Workstation Live ISO: `/var/home/sid/.cache/crucible-test/Fedora-Workstation-Live-45-1.4.x86_64.iso` (leave cached)
- Build: `mise run check && mise exec -- cargo build --release -p crucible`
- Boot test: `./target/release/crucible create fedora-qa --iso /var/home/sid/.cache/crucible-test/Fedora-Workstation-Live-45-1.4.x86_64.iso --live && ./target/release/crucible run fedora-qa --detach`
- Verify:
  1. `crucible screenshot fedora-qa -o desktop.png` — inspect image: `1280×800`, blue Fedora logo & button, wired network icon connected.
  2. `top -H -b -n 3 -d 2 -p <vmm_pid>` at settled idle desktop — all `virtio-slot-*` threads `0.0%`, total VMM idle `< 10%`.
  3. `vmm.log` empty / zero errors; clean teardown via `crucible stop fedora-qa && crucible rm fedora-qa --force` leaving zero stray processes or `*.sock.repair` files.

---

# Crucible VMM architectural review

## 1. Bottom-line verdict

**Keep Crucible’s native VMM. Undertake a substantial partial rewrite of its device infrastructure, memory management, and lifecycle architecture.**

I would neither throw the entire implementation away nor continue incrementally adding devices to the current foundation.

Getting Fedora Workstation through OVMF, into GNOME Wayland, running Vulkan through Venus, and displaying frames through DMA-BUF is a significant technical accomplishment. Crucible has already demonstrated the viability of its most ambitious architectural decisions.

However, the current implementation has crossed the point where successful boots are sufficient evidence of correctness. Several fundamental abstractions are missing, and the resulting problems span almost every device.

My assessment:

| Subsystem | Assessment | Recommendation |
|---|---|---|
| KVM execution | Good foundation | Keep and harden |
| Guest memory | Good underlying library, inadequate access model | Restructure |
| CPU and platform | Functional, incomplete | Refactor |
| Virtqueue implementation | Unsafe assumptions throughout | Replace |
| VirtIO PCI transport | Excessive duplicated responsibility | Rewrite |
| vhost integration | Functional happy path | Rewrite lifecycle and interrupt handling |
| VirtIO GPU | Valuable implementation with substantial correctness debt | Restructure |
| virglrenderer integration | Valuable working prototype | Isolate and evaluate replacement |
| Display protocol | Good fundamental design | Evolve |
| Block storage | Adequate prototype | Replace request processing |
| SCSI optical drive | Reasonable scope | Harden |
| Audio | Temporary implementation | Replace backend |
| Input | Good foundation | Retain and harden |
| Checkpoint and rewind | Fundamentally incomplete | Redesign |
| Supervisor | Good foundation | Extend |
| Flatpak packaging | Promising deployment strategy | Retain and tighten isolation |

**I would retain roughly half to two-thirds of the current implementation**, including its working platform knowledge, boot compatibility, device-specific behavior, display architecture, supervisor, and agent integration. That is an engineering estimate, not a measured code-retention target.

The biggest mistake now would be spending six months rebuilding the parts that already work while postponing the infrastructure problems that actually threaten reliability.

---

## 2. What Crucible already gets right

There are several decisions worth preserving.

- One OS thread per vCPU.
- KVM in-kernel interrupt controller and PIT2.
- Modern VirtIO PCI devices without a legacy VGA stack.
- `ioeventfd` and `irqfd` acceleration.
- Shared, memfd-backed guest RAM.
- Event-driven device workers.
- Dedicated EGL/virglrenderer execution thread.
- DMA-BUF transport through Unix sockets and `SCM_RIGHTS`.
- Separate display and automation interfaces.
- Rootless networking through passt.
- External filesystem and TPM helpers.
- Process supervision using pidfds and inotify.
- Direct control over the complete desktop VM experience.

The project is also already using a meaningful portion of rust-vmm.

See [crucible-vmm/Cargo.toml](/var/home/sid/Projects/crucible/crates/crucible-vmm/Cargo.toml).

It uses `kvm-ioctls`, `kvm-bindings`, `vm-memory`, `vhost`, and `vmm-sys-util`.

The central architectural problem is that Crucible uses these libraries for lower-level operations while independently implementing many of the complicated correctness-sensitive abstractions above them.

That is where I would redirect development effort.

---

# 3. Ranked findings

## P0 — Release blockers

These are the issues I would address before presenting Crucible as suitable for reliable, general-purpose execution of untrusted operating systems or dependable VM rewind.

### P0.1 — The VirtIO descriptor implementation must be replaced

**Location:** [virtio/mod.rs:74–128](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/mod.rs:74)

This is probably the highest-value rewrite in the repository.

The current `VirtQueue::pop_avail()` implementation manually walks guest-controlled descriptor tables.

It lacks several essential guarantees.

- Descriptor indices are not checked against the active table size.
- Guest-controlled address arithmetic is not consistently checked.
- Indirect descriptor handling is governed by address equality instead of explicit traversal state.
- The traversal counter can be reset repeatedly.
- Cyclic or malformed chains can be accepted as truncated requests.
- Indirect descriptors are interpreted without enforcing feature negotiation.
- Available-ring advancement is not validated against queue capacity.
- Used-ring publication lacks an explicit portable ordering model.
- Notification suppression is incomplete.

There is a concrete nontermination problem in the indirect-descriptor traversal. Its assumption that it can recognize indirect traversal by comparing table addresses does not hold for arbitrary guest-provided addresses.

The consequences include device worker hangs, shutdown hangs, incorrect memory accesses within guest RAM, and denial of service.

The situation becomes more serious because the individual devices largely trust the resulting chains.

For example:

- [virtio/gpu.rs:1489–1503](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:1489)
- [virtio/snd.rs:545–556](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/snd.rs:545)

Both allocate buffers using guest-supplied descriptor lengths before establishing a reasonable request-wide allocation bound.

The GPU also reserves guest-controlled iovec capacity before validating the complete entry payload at [virtio/gpu.rs:570–592](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:570).

Sound control requests have another independent unbounded allocation at [virtio/snd.rs:356–363](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/snd.rs:356).

**Recommendation**

Adopt rust-vmm’s [`virtio-queue`](https://docs.rs/virtio-queue/latest/virtio_queue/) and `virtio-bindings`.

I checked the published `virtio-queue` 0.18.0 package. It depends on `vm-memory` 0.18.0, matching Crucible’s existing dependency generation.

Build a small Crucible-specific validated request layer above it.

Every request should have:

- A bounded readable length.
- A bounded writable length.
- A maximum descriptor count.
- Validated access directions.
- Checked guest-memory ranges.
- Device-specific structural validation.
- Explicit completion or failure semantics.
- Allocation and processing budgets.

Using `virtio-queue` alone will not address every device-specific issue. It will remove a large amount of foundational responsibility that Crucible currently owns unnecessarily.

### P0.2 — Secure Boot’s protected memory is accessible through device DMA

**Locations:**

- [kvm.rs:459–515](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/kvm.rs:459)
- [memory.rs:158–165](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/memory.rs:158)
- [memory.rs:258–288](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/memory.rs:258)
- [virtio/vhost_pci.rs:329–367](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/vhost_pci.rs:329)
- [firmware.rs:559–592](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/firmware.rs:559)
- [virtio/gpu.rs:570–592](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:570)

The SMM controller changes KVM’s normal CPU-visible memory map to protect TSEG.

The underlying guest-memory mapping remains accessible through `GuestMemory`, and device implementations receive that mapping.

The vhost configuration similarly enumerates the underlying RAM regions.

This creates a mismatch between CPU-visible memory protection and device-visible memory protection.

Crucible’s pflash SMM gating is useful, but it cannot independently establish the integrity of SMM firmware execution when the protected memory itself remains available to device DMA.

I would treat this as a Secure Boot release blocker.

There is a second issue in `SmmController::update_tseg()`. Failed KVM memory-region transitions can be logged and ignored, potentially allowing execution to continue with a memory layout different from the intended protection state.

**Recommendation**

Introduce separate memory views.

| View | Permitted access |
|---|---|
| Physical RAM backing | Internal memory manager only |
| Normal CPU address space | RAM excluding protected regions |
| SMM CPU address space | RAM including SMRAM |
| Device DMA address space | Explicitly permitted RAM regions |
| GPU shared aperture | Validated dynamic resource mappings |
| Snapshot access | Controlled access across all relevant regions |

All devices, including firmware DMA and external backends, must use the appropriate access policy.

For external processes, consider separate backing objects for protected memory. Merely excluding a region from an advertised memory table does not prevent a compromised helper holding the entire backing file from accessing it.

A failure to establish required memory protection must stop VM initialization or execution.

### P0.3 — Current checkpoints cannot reliably rewind a desktop VM

**Locations:**

- [machine.rs:405–518](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:405)
- [checkpoint.rs:186–260](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/checkpoint.rs:186)
- [checkpoint.rs:308–418](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/checkpoint.rs:308)
- [checkpoint.rs:421–489](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/checkpoint.rs:421)

The checkpoint engine captures valuable state:

- Guest RAM.
- vCPU registers.
- Selected MSRs.
- LAPIC state.
- PIC and IOAPIC state.
- PIT and KVM clock.
- Writable disk snapshots.

But a desktop VM also contains:

- Virtqueue indices.
- Device configuration and negotiated features.
- MSI-X tables, pending interrupts, and routing.
- In-flight disk operations.
- Network backend state.
- Filesystem backend state.
- GPU contexts and resources.
- GPU fences and blob mappings.
- Audio buffers and stream state.
- Input queues.
- Firmware variables and ACPI state.
- TPM state.
- External connections.

These are missing from the checkpoint model.

The pause barrier parks vCPU threads. Device workers and external backends are not collectively frozen by that barrier.

Consequently, memory and disk state can change during capture and restoration. After rewind, device workers can retain queue indices and resource state belonging to the future execution timeline.

The current dirty-tracking strategy also misses writes that bypass `GuestMemory::write_slice()`, including direct mappings and external DMA. SMM address-space dirty tracking is incomplete at [checkpoint.rs:610–679](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/checkpoint.rs:610).

There is also a subtle KVM correctness requirement. Certain exits, including port I/O and MMIO, leave operations incomplete until userspace re-enters `KVM_RUN`. The current loop can park for capture before this completion occurs at [machine.rs:1391–1419](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:1391).

The [KVM API documentation](https://docs.kernel.org/virt/kvm/api.html) explicitly requires completing those operations before migration or equivalent state capture.

Finally, rewind is destructive and insufficiently transactional.

[checkpoint.rs:434–483](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/checkpoint.rs:434) restores disks before completing memory and device restoration. Some RAM restoration failures are silently skipped. An error returned through the generic pause helper can allow the VM to resume after a partially applied restore.

**Recommendation**

Immediately distinguish three separate features:

| Feature | Feasibility |
|---|---|
| Offline disk snapshots and branches | High |
| Live rewind for a restricted deterministic VM profile | High, after redesign |
| Transparent live rewind of an accelerated GNOME desktop | Major independent engineering project |

The last feature is particularly difficult because Vulkan host resources and external backend state cannot be reconstructed from guest RAM alone.

Do not make full accelerated desktop rewind a prerequisite for shipping the rest of Crucible.

### P0.4 — GPU mapping lifetime failures can invalidate KVM’s memory ownership assumptions

**Locations:**

- [virtio/gpu.rs:416–426](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:416)
- [virtio/gpu.rs:1301–1344](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:1301)
- [kvm.rs:331–390](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/kvm.rs:331)
- [virtio/pci.rs:856–869](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/pci.rs:856)

The mapping path obtains a host pointer from virglrenderer and registers it as a KVM userspace memory region.

That is a legitimate mechanism for Venus.

The dangerous part is that unmapping currently works through approximately this sequence:

1. Remove the mapping record from the GPU resource.
2. Attempt to unregister the KVM slot.
3. Ignore any unregister failure.
4. Release the virglrenderer mapping.

If unregistering the KVM slot fails, the code can release memory that KVM still considers registered.

This violates the safety assumption documented around the unsafe mapping call.

Other concerns include:

- Page-rounding renderer-provided sizes without independently establishing backing allocation bounds.
- Insufficient validation of the relocated shared-memory BAR against the complete platform map.
- Updating the BAR tracker without relocating existing mappings.
- No centralized accounting of the host’s available KVM memory slots.

**Recommendation**

Introduce a dedicated memory-region manager with owned mapping leases.

A GPU mapping must retain:

- Its resource owner.
- Its backing memory.
- Its registered GPA range.
- Its KVM slot.
- Its mapping generation.
- Its access permissions.

Removing a mapping must be a fallible operation with explicit recovery semantics.

If KVM cannot unregister a memory region, retain the backing allocation and transition the VM into a failed state. Never proceed with ordinary resource destruction.

---

## P1 — Major architectural correctness and reliability issues

### P1.1 — VirtIO PCI and vhost PCI have diverged into two transports

**Locations:**

- [virtio/pci.rs:669–797](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/pci.rs:669)
- [virtio/vhost_pci.rs:677–849](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/vhost_pci.rs:677)

These files implement overlapping versions of:

- Feature selection.
- Status registers.
- Queue configuration.
- BAR management.
- MSI-X handling.
- Interrupt routing.
- Device activation.
- Reset.

They already disagree on important semantics.

The regular transport accepts queue configuration with minimal validation and starts registering workers when the queue becomes ready, independently of a complete device activation state machine.

Guest-written features and status values receive insufficient validation. Queue configuration can remain mutable after activation.

The vhost transport has its own related problems.

This duplication will become increasingly expensive as Crucible adds devices, snapshotting, reset handling, and capability negotiation.

**Recommendation**

One modern VirtIO PCI transport.

Two backend execution models.

```rust
enum Backend {
    Local(Box<dyn VirtioBackend>),
    Vhost(Box<dyn VhostBackend>),
}
```

Transport owns guest-visible configuration, queue validation, feature negotiation, interrupts, and reset semantics.

Backends own device-specific execution.

The transport should enforce a real lifecycle.

```text
Reset
  ↓
Acknowledged
  ↓
Driver present
  ↓
Features accepted
  ↓
Queues configured
  ↓
Driver ready
  ↓
Running
```

Reset, failure, suspension, and reconfiguration need explicit transitions from appropriate states.

### P1.2 — vhost interrupt delivery is incomplete

**Locations:**

- [virtio/vhost_pci.rs:501–525](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/vhost_pci.rs:501)
- [virtio/vhost_pci.rs:814–847](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/vhost_pci.rs:814)
- [virtio/pci.rs:231–265](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/pci.rs:231)

The regular PCI transport contains meaningful MSI-X masking and pending-bit handling.

The vhost implementation binds backend call eventfds directly to KVM irqfds when possible, but it does not enforce equivalent masking and pending-delivery semantics.

More importantly, `allocate_call_fd()` falls back to an ordinary eventfd when an MSI route cannot be established. I did not find a corresponding consumer that converts that eventfd into the required guest interrupt.

That can leave a functioning backend with a guest that never receives completion interrupts.

The regular transport’s legacy PCI interrupt fallback also pulses an IRQ. PCI INTx is level-triggered and should remain asserted until the relevant interrupt condition is acknowledged.

**Recommendation**

Build a shared interrupt controller abstraction containing:

- MSI-X vector configuration.
- Function and vector masking.
- Pending-bit array management.
- Atomic route updates.
- irqfd binding lifetimes.
- Correct INTx assertion and deassertion.
- Explicit fallback handling.

Direct irqfd acceleration should be enabled only while its delivery semantics remain valid.

### P1.3 — Partial vhost activation and reset are insufficiently transactional

**Location:** [virtio/vhost_pci.rs:320–568](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/vhost_pci.rs:320)

The activation path configures multiple resources in sequence.

Some queues may already be enabled when a later operation fails.

However, `deactivate()` only attempts backend shutdown when `self.activated` is true. That flag is set after the entire activation has succeeded.

This means partial activation can escape the cleanup path.

Other issues include:

- Only checking the starting addresses of ring structures.
- Backend features being broadly exposed without a complete frontend feature policy.
- Configuration failures primarily reported through stderr.
- BAR changes deactivating devices without a comprehensive reactivation policy.
- Incomplete backend disconnect and recovery handling.

The vsock transport exposes three queues while only the first two are assigned to the kernel backend at [virtio/vhost_pci.rs:206–235](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/vhost_pci.rs:206). The event queue requires frontend behavior, particularly for transport resets.

**Recommendation**

Retain the existing rust-vmm `vhost` dependency.

Replace the surrounding lifecycle with staged activation guards, queue-specific ownership, negotiated feature allowlists, and deterministic rollback.

Make backend disconnects observable VM events.

### P1.4 — The concurrency model has hidden serialization points

**Locations:**

- [machine.rs:351–376](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:351)
- [machine.rs:1596–1639](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:1596)
- [virtio/pci.rs:484–535](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/pci.rs:484)
- [virtio/pci.rs:937–974](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/pci.rs:937)

There is no single classic big VMM lock around every vCPU operation.

That is good.

However, the PCI bus mutex remains a significant shared synchronization point. MMIO accesses acquire it and can subsequently acquire device locks.

Device workers hold their device mutex while processing entire queues.

This means a slow storage operation, renderer request, backend configuration call, or reset can delay unrelated PCI accesses.

There are also synchronous renderer round trips through Rust channels and synchronous TPM operations from the MMIO path.

See [tpm.rs:452–476](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/tpm.rs:452).

A slow or wedged helper can therefore interfere with vCPU responsiveness and shutdown.

**Recommendation**

Separate these responsibilities:

1. Address decoding.
2. Guest-visible register state.
3. Queue execution.
4. Backend ownership.
5. Lifecycle coordination.

Keep register access extremely short.

Make device workers own mutable execution state. Communicate through bounded command queues and eventfds.

Avoid holding a shared bus lock across storage I/O, GPU execution, helper communication, or thread joins.

I would retain a dedicated vCPU thread per processor and dedicated workers for expensive devices. I would not introduce a large general-purpose asynchronous runtime solely to eliminate threads.

### P1.5 — vCPU shutdown and pause need stronger guarantees

**Locations:**

- [machine.rs:55–86](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:55)
- [machine.rs:585–630](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:585)
- [machine.rs:1298–1322](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:1298)
- [machine.rs:1358–1382](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:1358)

There are several concerns.

**Signal-handler soundness**

The kick handler accesses a raw pointer to `VcpuFd` and invokes a method requiring mutable access while execution may already hold a mutable reference to that object.

The fact that the underlying operation writes one byte does not establish Rust aliasing soundness. This deserves a narrowly scoped, independently audited implementation.

**Pause semantics**

`pause()` sets flags and sends kicks. It returns without waiting for the vCPUs to acknowledge the pause.

`is_paused()` reports user intent.

That distinction matters for both UI behavior and automation.

**Thread failure propagation**

The main loop joins vCPU threads sequentially. Some failure paths propagate errors using `?` without first notifying every other vCPU to stop.

If one thread exits unexpectedly while another remains blocked inside KVM, sequential joining can prevent timely shutdown.

**Reset ownership**

The reset loop currently lives partly in [cli.rs:1626–1703](/var/home/sid/Projects/crucible/crates/crucible/src/cli.rs:1626).

I would move this into a dedicated VM runtime controller that owns instance generations, startup, reset, stop, and helper coordination.

### P1.6 — GPU completion and display presentation are separate synchronization problems

**Locations:**

- [virtio/gpu.rs:1188–1209](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:1188)
- [virtio/gpu.rs:1347–1372](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:1347)
- [virtio/gpu.rs:1505–1535](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:1505)
- [display_proto.rs:727–747](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/display_proto.rs:727)

The existing asynchronous fence implementation is a worthwhile achievement.

However, the current architecture conflates several different events:

1. The guest submits work.
2. virglrenderer accepts work.
3. The host GPU completes work.
4. A scanout becomes safe to consume.
5. The GUI imports or samples the scanout.
6. The compositor presents the frame.
7. The producer can safely reuse the backing storage.

The display protocol carries DMA-BUF metadata and damage, but lacks a comprehensive producer-consumer synchronization and release contract.

Implicit DMA-BUF synchronization may work on the tested driver combination. That needs to be established across the supported backend matrix.

There is also an explicit correctness issue when fence creation fails. The code falls through to ordinary immediate completion.

A failed fence creation should not silently turn asynchronous rendering into a successfully completed request.

The older virgl fence path also uses a narrower fence identifier at [virtio/virgl.rs:1295–1306](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/virgl.rs:1295). It needs an explicit mapping between guest fence identities and backend fence identities.

### P1.7 — DMA-BUF metadata and screenshot readback need redesign

**Locations:**

- [virtio/virgl.rs:790–835](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/virgl.rs:790)
- [virtio/virgl.rs:1432–1519](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/virgl.rs:1432)
- [virtio/gpu.rs:436–493](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:436)
- [virtio/gpu.rs:862–896](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/gpu.rs:862)
- [core/display.rs:423–440](/var/home/sid/Projects/crucible/crates/crucible-core/src/display.rs:423)

The renderer export query supports multiple file descriptors, strides, and offsets.

Crucible retains the first descriptor and closes the others. The receiving side constructs a single-plane object.

This is fine for explicitly validated single-plane formats, but insufficient as a general DMA-BUF transport.

The screenshot fallback performs CPU `mmap` access to exported DMA-BUF memory and interprets it as ordinary linear pixels.

That assumption does not hold for arbitrary tiled or compressed DRM modifiers.

The path also lacks explicit CPU-access synchronization using `DMA_BUF_IOCTL_SYNC`. The [Linux DMA-BUF documentation](https://docs.kernel.org/driver-api/dma-buf.html) describes the required CPU coherency protocol.

Additional problems include incomplete crop-origin handling and the blob scanout path retaining stale scanout state during certain transitions.

**Recommendation**

Define a versioned display buffer representation containing:

```rust
struct Scanout {
    id: BufferId,
    generation: u64,
    allocation_size: Size,
    visible_rect: Rect,
    format: DrmFourcc,
    modifier: DrmModifier,
    planes: Vec<DmaBufPlane>,
    acquire_fence: Option<OwnedFd>,
    orientation: Orientation,
}
```

For screenshots, prefer a renderer-side GPU copy into a known linear staging buffer with a completion fence.

Only use direct CPU mapping for verified CPU-readable layouts with the required synchronization.

Every screenshot should either return the requested frame generation accurately or report failure.

---

## P2 — Performance, compatibility, and polish

### P2.1 — The x86 platform should become a coherent machine model

**Locations:**

- [kvm.rs:54–99](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/kvm.rs:54)
- [machine.rs:706–790](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:706)
- [pci.rs:405–452](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/pci.rs:405)
- [acpi.rs:203–407](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/acpi.rs:203)
- [firmware.rs:221–273](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/firmware.rs:221)

The minimal Q35-compatible platform is a reasonable strategy. Retain it.

The long-term problem is that platform knowledge is distributed across largely independent implementations of CPUID, firmware configuration, PCI, ACPI, KVM memory registration, and interrupt routing.

For instance, CPUID construction adjusts logical processor counts and APIC identities, but topology shift widths and related topology/cache leaves are not comprehensively synthesized.

The PCI configuration implementation also allows broad writes outside a few explicitly protected registers.

I would introduce an immutable `MachineLayout` containing:

- CPU topology.
- Memory regions.
- Reserved regions.
- ECAM and PCI apertures.
- Interrupt assignments.
- Firmware locations.
- TSEG configuration.
- Device identities.

Derive ACPI tables, firmware configuration, PCI assignments, and KVM regions from that common description.

Use `acpi_tables` or another maintained AML-generation library where practical, subject to reviewing its compatibility with the existing firmware bundle.

Keep the minimal COM1, CMOS, PM timer, and KVM PIT2. Expanding legacy hardware emulation would create substantial maintenance burden with little benefit for Crucible’s target systems.

### P2.2 — Block storage needs better request processing before it needs io_uring

**Locations:**

- [virtio/blk.rs:233–459](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/blk.rs:233)
- [virtio/blk.rs:66–126](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/blk.rs:66)
- [virtio/scsi.rs:256–302](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/scsi.rs:256)

The block device currently uses synchronous positional I/O with repeated mutex acquisition and intermediate buffers.

It is acceptable for booting and initial testing.

The more urgent issues are:

- Incomplete validation of header and status descriptor permissions.
- Insufficient enforcement of advertised segment limits.
- Error handling that can turn short reads into successful zero-filled reads.
- Ignored synchronization failures during snapshot operations.
- Nontransactional fallback snapshot restoration.
- No complete accounting of in-flight requests during pause and rewind.

The SCSI implementation is sensibly bounded in places, including its maximum read size. I would keep it as a narrowly scoped read-only optical target.

For block storage, introduce a validated request object and independent backend interface.

```rust
trait BlockBackend {
    fn submit(&mut self, request: BlockRequest) -> Result<()>;
    fn drain(&mut self) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}
```

Start with a reliable synchronous worker backend.

Add asynchronous I/O after establishing measurements. Evaluate `io-uring` inside the actual Flatpak sandbox and retain a portable fallback.

Raw sparse disks and filesystem reflinks remain excellent choices for the project.

### P2.3 — `pw-cat` is a prototype audio backend

**Locations:**

- [virtio/snd.rs:195–253](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/snd.rs:195)
- [virtio/snd.rs:559–599](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/snd.rs:559)

The current implementation:

- Spawns `pw-cat`.
- Sends PCM through a nonblocking pipe.
- Ignores partial writes and excess audio.
- Uses timerfd-based guest completion pacing.

The timerfd pacing is a good solution to the initial refill-spin problem.

However, the guest clock and the actual host audio consumption clock are independent. Under load, this can produce dropped audio, unstable latency, drift, or silent operation.

I verified that the installed Freedesktop 26.08 runtime contains `pw-cat`, so the immediate issue is backend quality.

**Recommendation**

Use native PipeWire through the Rust `pipewire` bindings.

Architecture:

```text
Guest PCM queue
       ↓
Bounded audio ring
       ↓
PipeWire process callback
       ↓
Consumed-frame accounting
       ↓
Guest queue completion
```

Keep allocation, blocking operations, and guest-memory traversal outside the real-time callback.

Expose underrun, overrun, queue depth, and actual latency metrics.

### P2.4 — Input arbitration is worth keeping, but event loss needs deliberate semantics

**Locations:**

- [virtio/input.rs:112–126](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/input.rs:112)
- [virtio/input.rs:270–302](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/input.rs:270)
- [virtio/input.rs:731–755](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/input.rs:731)

The separation of human and agent input is particularly valuable for Crucible.

The pending event queue currently evicts the oldest individual event under pressure.

That can discard key releases, button releases, or synchronization events and leave the guest in a stuck input state.

There is also a race between inspecting the front event and removing it under a separate lock acquisition.

Use complete input reports as the queue unit.

- Coalesce pointer movement.
- Preserve key and button transitions.
- Preserve synchronization boundaries.
- Reconcile held input state after overflow.
- Release outstanding input on disconnect and reset.

### P2.5 — CUA frame semantics require stronger consistency

**Locations:**

- [cua.rs:172–195](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/cua.rs:172)
- [cua.rs:257–314](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/cua.rs:257)
- [cua_server.rs:464–495](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/cua_server.rs:464)
- [cua_server.rs:548–596](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/cua_server.rs:548)

`FrameSurface` is a good starting abstraction.

However, the 3D screenshot path performs readback and then separately obtains the current generation. A concurrent display update can cause the returned generation to describe different pixels.

A failed 3D readback can also fall through to previously stored CPU pixels.

For an agent API, returning a plausible but stale screenshot is particularly damaging.

I would distinguish:

- Submitted frame generation.
- Completed frame generation.
- Presented frame generation.
- Captured frame generation.

Also bound concurrent CUA clients, propagate cancellation through waits and batches, and ensure a client cannot indefinitely delay VM reset or shutdown.

### P2.6 — The supervisor is good, but capability reporting is optimistic

**Locations:**

- [supervisor.rs:242–350](/var/home/sid/Projects/crucible/crates/crucible-core/src/supervisor.rs:242)
- [supervisor.rs:460–486](/var/home/sid/Projects/crucible/crates/crucible-core/src/supervisor.rs:460)
- [supervisor.rs:522–554](/var/home/sid/Projects/crucible/crates/crucible-core/src/supervisor.rs:522)
- [probe.rs:448–450](/var/home/sid/Projects/crucible/crates/crucible-core/src/probe.rs:448)

The process identity, startup guard, pidfd, and event-driven waiting infrastructure should be retained.

The current capability probe infers Venus support from renderer-library and Vulkan ICD availability.

Those conditions are insufficient.

The [Mesa Venus documentation](https://docs.mesa3d.org/drivers/venus.html) explicitly notes driver-dependent behavior and additional host requirements.

Crucible already performs more meaningful renderer capability checks during VMM initialization. The supervisor should receive the actual result.

Replace socket-path readiness as the final startup criterion with a structured handshake reporting:

- VM instance generation.
- Actual graphics backend.
- Renderer capsets.
- Blob and mapping capabilities.
- DMA-BUF export capabilities.
- Active networking and filesystem devices.
- TPM initialization state.
- Actual firmware configuration.
- Any degraded features.

Monitor helper exits throughout the VM lifetime.

### P2.7 — Flatpak is a good distribution boundary and an insufficient internal isolation boundary

**Locations:**

- [Flatpak manifest:9–15](/var/home/sid/Projects/crucible/packaging/flatpak/io.github.siddhj2206.crucible.yml:9)
- [Flatpak manifest:66–80](/var/home/sid/Projects/crucible/packaging/flatpak/io.github.siddhj2206.crucible.yml:66)
- [helpers.rs:61–74](/var/home/sid/Projects/crucible/crates/crucible-core/src/helpers.rs:61)
- [passt-flatpak-sandbox.patch](/var/home/sid/Projects/crucible/packaging/flatpak/passt-flatpak-sandbox.patch)

I inspected the installed Crucible Flatpak deployment as well as the manifest.

The installed deployment contains:

- `libvirglrenderer.so.1`
- `virgl_render_server`
- `passt`
- `virtiofsd`
- `swtpm`
- OVMF firmware and variable templates

This validates the basic packaging direction.

The concern is that the application currently receives broad device access, home-directory access, and networking. `virtiofsd` is launched with `--sandbox none`, and the passt patch bypasses portions of its normal isolation setup.

Every helper therefore deserves individual consideration as part of the VM’s trusted computing base.

I would keep Flatpak and establish additional process-level restrictions using available Linux mechanisms, including descriptor-based resource passing, restricted filesystem access, seccomp where compatible, and Landlock where supported.

The GPU renderer deserves particular attention because it processes complex guest-controlled graphics commands through native C libraries and host drivers.

---

# 4. Recommended target architecture

## 4.1 Choose the right foundation

| Technology | Recommendation | Reason |
|---|---|---|
| rust-vmm | **Adopt more aggressively** | Excellent fit for a custom Rust VMM |
| crosvm | **Borrow architectural patterns** | Strong device isolation, GPU and lifecycle reference |
| Cloud Hypervisor | Borrow selected patterns | Useful PCI, memory, vhost and lifecycle design |
| Firecracker | Borrow selected patterns | Minimalism, security, validation, testing |
| libkrun | Avoid as primary replacement | Different workload and integration priorities |
| rutabaga_gfx | Evaluate seriously | Potential reduction in custom graphics FFI |
| virglrenderer | **Retain** | Existing demonstrated Venus path |
| Custom complete VirtIO implementation | Retire | High ongoing maintenance cost |
| Custom x86 platform | Retain narrowly | Crucible-specific firmware and desktop requirements |

I would not fork an entire existing VMM.

That introduces another upstream integration burden, potentially compromises the existing desktop-specific architecture, and makes it harder to preserve Crucible’s lightweight native integration.

The strongest approach is a deliberately small, desktop-oriented VMM assembled from maintained components.

## 4.2 Proposed crate structure

I would evolve toward the following layout.

```text
crates/
├── crucible/
│   ├── cli/
│   └── gui/
│
├── crucible-core/
│   ├── configuration
│   ├── storage
│   ├── supervisor
│   └── capabilities
│
├── crucible-protocol/
│   ├── control
│   ├── display
│   ├── cua
│   └── capabilities
│
├── crucible-vmm/
│   ├── runtime
│   ├── lifecycle
│   ├── vcpu
│   ├── memory
│   ├── interrupts
│   ├── platform/
│   │   └── x86_64/
│   └── snapshot
│
├── crucible-devices/
│   ├── bus
│   ├── pci
│   ├── virtio/
│   │   ├── transport
│   │   ├── queue
│   │   ├── interrupt
│   │   └── backend
│   ├── block
│   ├── scsi
│   ├── input
│   ├── sound
│   ├── rng
│   └── vhost
│
├── crucible-gpu/
│   ├── device
│   ├── resources
│   ├── fences
│   ├── scanout
│   ├── renderer
│   └── readback
│
├── crucible-renderer/
│   └── isolated renderer process
│
└── crucible-guestd/
```

These are responsibility boundaries. Initially, most can be modules inside the existing `crucible-vmm` crate.

Avoid spending weeks moving files before solving the underlying ownership and correctness problems.

## 4.3 Runtime and threading

My target process architecture:

```text
Crucible GUI / CLI
        │
        │ Control, display, CUA sockets
        ▼
VM supervisor
        │
        ├── passt
        ├── virtiofsd
        ├── swtpm
        │
        └── VMM process
             │
             ├── Lifecycle coordinator
             ├── vCPU threads
             ├── Device event loop
             ├── Block I/O worker
             ├── Audio worker
             ├── GPU device worker
             ├── Display / CUA services
             │
             └── Renderer process
                  ├── virglrenderer
                  ├── EGL / Vulkan
                  └── GPU fence handling
```

The lifecycle coordinator is responsible for all global transitions.

```text
Created → Starting → Running
                       │
                       ├── Pausing → Paused → Resuming
                       ├── Quiescing → Snapshotting
                       ├── Restoring
                       ├── Resetting
                       ├── Stopping → Stopped
                       └── Failed
```

The following invariants matter more than the specific implementation style:

- Only one global transition executes at a time.
- Every worker has an explicit stop mechanism.
- Every worker reports failure.
- No worker waits indefinitely on another worker during teardown.
- Every in-flight operation belongs to a VM instance generation.
- Every activated device can be drained or explicitly declares that it cannot.
- VM failure cannot silently resume partially restored state.

## 4.4 Device interface

The existing `VirtioDevice` trait at [virtio/mod.rs:143–183](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/virtio/mod.rs:143) is too small for the responsibilities the project now requires.

I would evolve it toward something resembling:

```rust
trait VirtioDevice: Send {
    fn device_type(&self) -> DeviceType;

    fn features(&self) -> FeatureSet;

    fn validate_features(
        &self,
        negotiated: FeatureSet,
    ) -> Result<()>;

    fn activate(
        &mut self,
        resources: DeviceResources,
    ) -> Result<()>;

    fn quiesce(&mut self) -> Result<()>;

    fn resume(&mut self) -> Result<()>;

    fn reset(&mut self) -> Result<()>;

    fn snapshot_support(&self) -> SnapshotSupport;
}
```

`DeviceResources` should contain validated queues, restricted DMA access, interrupt endpoints, and relevant device capabilities.

Ordinary devices should not receive unrestricted access to the VM file descriptor, raw guest-memory mappings, or unrelated platform internals.

## 4.5 Graphics architecture

**Keep Venus and virglrenderer as the strategic graphics path.**

This is the most differentiated part of Crucible and already demonstrates functionality that would take considerable effort to reproduce.

I would change the ownership boundaries around it.

### Evaluate `rutabaga_gfx`

I inspected the published [`rutabaga_gfx` 0.1.90 package](https://docs.rs/crate/rutabaga_gfx/0.1.90/features) and its virglrenderer implementation.

It contains relevant support for:

- Virglrenderer integration.
- Venus capsets and initialization flags.
- Blob resource creation and mapping.
- Context fences.
- Render-server integration.
- Resource metadata queries.
- DMA-BUF-related export paths.

It is a credible candidate.

I would give it a tightly scoped compatibility evaluation against the actual bundled virglrenderer and Freedesktop runtime.

The evaluation must demonstrate:

1. Existing GNOME Wayland boot.
2. Working Venus Vulkan applications.
3. Existing Virgl2 applications.
4. Correct host-visible resource mapping.
5. DMA-BUF export and Triton import.
6. Context fence retirement.
7. Cursor updates.
8. Live resize.
9. Correct screenshots.
10. Repeated reset and teardown.

If it reaches parity, adopt it.

If the integration requires extensive custom patches, retain the working renderer adapter and replace handwritten ABI declarations with generated bindings tied to the bundled virglrenderer headers.

Either decision is defensible.

The essential requirement is a small, auditable renderer boundary whose lifetime and threading contracts are explicit.

### Isolated renderer process

The renderer should eventually run outside the VMM process.

There is an important complication. KVM’s memory slots refer to virtual addresses in the VMM process. A pointer returned by a separate renderer process cannot simply be registered with KVM.

A proper isolated architecture needs transferable backing objects that the VMM can map into its own address space, or a compatible render-server arrangement.

I would preserve the existing working in-process path while proving that model.

### Presentation and pacing

Keep the existing event-driven DMA-BUF architecture.

Upgrade it with:

- Buffer identities and generations.
- Explicit presentation metadata.
- Negotiated format and modifier support.
- Bounded outstanding buffers.
- Acquire and release synchronization where supported.
- Damage coalescing.
- Independent cursor updates.
- Display disconnect recovery.
- Frame pacing driven by Wayland frame callbacks.

The GUI should sample the latest safe frame at the compositor’s cadence.

An occluded or minimized VM should stop unnecessary host-side imports and redraws while continuing guest-required GPU completion processing.

### Resize

The existing EDID and configuration-interrupt mechanism is a good primary path.

Add a coordinated resize policy:

- Coalesce continuous window resize events.
- Track requested and actual guest dimensions.
- Preserve the previous valid scanout until a replacement is ready.
- Handle stale resize responses.
- Use the guest agent for desktop-specific resolution changes where appropriate.

---

# 5. Checkpoint architecture

I would make checkpoint capability a first-class property of each device and VM configuration.

```rust
enum SnapshotSupport {
    Full,
    Reconstructible,
    ExternalState,
    Unsupported,
}
```

Before starting a checkpoint, the runtime should know whether the complete configuration can be captured consistently.

## Recommended initial profiles

| Capability | OS-dev profile | Accelerated desktop profile |
|---|---|---|
| Disk snapshot | Yes | Yes |
| RAM snapshot | Yes, after redesign | Experimental |
| CPU rewind | Yes | Requires complete device support |
| 2D display restoration | Yes | Optional |
| Venus context restoration | Disabled | Future work |
| Networking | Disconnected or explicitly resettable | External |
| Shared folders | Restricted | External |
| TPM | Disabled or explicitly coordinated | External |
| Fast deterministic rewind | Primary goal | Deferred |

The OS-dev profile can become an excellent environment for bootc development, automated testing, guest-agent experimentation, and rapid iteration.

A correct checkpoint sequence should be:

1. Block new control and device submissions.
2. Park vCPUs after completing pending KVM exits.
3. Quiesce local device workers.
4. Stop external DMA where supported.
5. Drain outstanding storage operations.
6. Capture queue, interrupt, device, and platform state.
7. Capture CPU, clock, and memory state.
8. Commit disk and memory generations.
9. Resume in reverse order.

Restore must validate all required resources before mutation, prepare replacement state, and commit atomically where possible.

Any unrecoverable partial restoration should leave the VM stopped.

**A reliable 100 ms rewind is much more valuable than a 20 ms rewind that occasionally corrupts a guest.**

---

# 6. Idle CPU and performance

The reported 7.5% idle CPU is encouraging for the current stage, but it is not sufficient information to identify the remaining bottleneck.

I would resist further speculative optimization until the VMM has basic performance instrumentation.

There are concrete opportunities already visible.

### Remove unnecessary shared atomic traffic

[machine.rs:1408–1412](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:1408) increments a shared atomic counter on every vCPU execution iteration.

For ordinary VM execution, the exit budget is effectively unlimited.

Use per-vCPU counters and aggregate on demand.

### Measure wakeups by source

Expose counters for:

- KVM exits by reason and port.
- MMIO exits by device.
- Virtqueue kicks and completions.
- MSI-X injections.
- GPU submissions and fence retirements.
- GPU flushes.
- DMA-BUF exports and imports.
- GUI redraws.
- Audio wakeups.
- Helper process CPU.
- Guest halt time.

### Define measurable workloads

| Workload | What to measure |
|---|---|
| Direct kernel idle | Baseline KVM/platform overhead |
| GNOME idle, 2D | Guest desktop and display overhead |
| GNOME idle, Venus | Renderer and fence overhead |
| GNOME idle, minimized | Avoidable host presentation work |
| Window dragging | Frame pacing and input latency |
| Video playback | Audio synchronization and frame delivery |
| Disk-heavy installation | Storage throughput and responsiveness |
| Repeated resize | Allocation churn and renderer stability |
| Reboot cycles | Resource ownership and leaks |

I would establish performance targets after collecting comparable measurements on a fixed host.

The aspiration should be near-zero **avoidable host VMM overhead**. An active GNOME guest has its own legitimate CPU consumption.

---

# 7. Actionable engineering roadmap

I would organize the work into independently shippable phases.

The estimates below assume one experienced systems engineer working primarily on the VMM. They are planning estimates with substantial uncertainty around graphics and sandbox integration.

| Phase | Estimated effort | Exit criterion |
|---|---:|---|
| 0. Baseline and diagnostics | 1 week | Repeatable functional and performance measurements |
| 1. Memory and queue safety | 2–4 weeks | Validated DMA and bounded queue processing |
| 2. Transport and interrupts | 3–5 weeks | Unified VirtIO PCI transport and reliable vhost lifecycle |
| 3. Runtime lifecycle | 2–4 weeks | Deterministic pause, shutdown, failure and reset |
| 4. Graphics hardening | 4–8 weeks | Reliable Venus, synchronized display, correct screenshots |
| 5. Storage and audio | 3–5 weeks | Durable block semantics and native PipeWire playback |
| 6. Restricted rewind | 4–8 weeks | Consistent OS-dev checkpoints under active workloads |
| 7. Isolation and release hardening | Ongoing | Tested process boundaries and release qualification |

## Phase 0 — Freeze the working baseline

Preserve the current successful Fedora/Venus configuration as the reference implementation.

Build repeatable tests covering:

- OVMF boot.
- Secure Boot firmware boot.
- Fedora GNOME startup.
- Network connectivity.
- Vulkan application execution.
- Display attachment.
- Screenshot correctness.
- Input injection.
- Audio playback.
- Shutdown and reboot.

The existing KVM integration tests around [machine.rs:1678–2140](/var/home/sid/Projects/crucible/crates/crucible-vmm/src/machine.rs:1678) provide useful starting material.

Ensure hardware-dependent tests report skipped coverage visibly.

## Phase 1 — Fix correctness boundaries

- Introduce validated device DMA access.
- Protect TSEG across all memory consumers.
- Replace the manual virtqueue implementation.
- Enforce request and allocation budgets.
- Establish fallible GPU mapping ownership.
- Add malformed-input and property-based tests.

**Milestone:** Every existing device consumes validated requests and protected memory remains inaccessible through device interfaces.

## Phase 2 — Consolidate PCI and vhost

- Implement a common VirtIO PCI state machine.
- Consolidate MSI-X handling.
- Validate queue activation.
- Add transactional backend activation.
- Handle backend failure and disconnects.
- Implement complete reset behavior.

**Milestone:** Repeated activation, reset, masking, and backend failure tests pass without lost interrupts or leaked registrations.

## Phase 3 — Establish lifecycle ownership

- Introduce the runtime coordinator.
- Make pause synchronous and observable.
- Propagate worker errors.
- Eliminate unnecessary lock nesting.
- Move reset orchestration out of CLI code.
- Introduce VM instance generations.
- Implement cancellation and bounded teardown.

**Milestone:** Repeated boot, pause, resume, reset, and shutdown cycles leave no orphaned helpers, stale mappings, or blocked threads.

## Phase 4 — Mature the graphics stack

- Complete the `rutabaga_gfx` evaluation.
- Harden renderer bindings and resource ownership.
- Add synchronized presentation.
- Correct screenshot readback.
- Improve format and modifier negotiation.
- Establish frame pacing.
- Prototype renderer isolation.

**Milestone:** A sustained accelerated GNOME session survives resize, display reattachment, Vulkan workloads, screenshot capture, and repeated renderer teardown.

## Phase 5 — Improve desktop quality

- Native PipeWire playback.
- Validated block requests.
- Durable flush behavior.
- Storage benchmarking.
- Input overflow recovery.
- Capability handshake and degraded-mode reporting.

**Milestone:** Normal desktop use no longer exposes prototype-level audio, storage, or input failures.

## Phase 6 — Deliver dependable OS-dev rewind

Start with a deliberately restricted profile.

Add device snapshot support incrementally, and only enable rewind for configurations whose entire state model has been implemented.

**Milestone:** Repeated rewind under guest disk writes, timers, interrupts, and input activity preserves deterministic expected state.

---

# 8. What I would explicitly avoid

I would avoid:

- A ground-up rewrite of the whole VMM.
- Replacing the working firmware platform without evidence of a fundamental limitation.
- Maintaining two independent VirtIO PCI implementations.
- Writing more custom virtqueue parsing code.
- Introducing asynchronous I/O everywhere before correcting ownership.
- Pursuing packed virtqueues before split queues are dependable.
- Building a custom Vulkan renderer.
- Treating DMA-BUF export as proof of complete zero-copy synchronization.
- Promising transparent live Vulkan desktop rewind in the near term.
- Assuming Flatpak alone provides adequate isolation between guest-facing components and the rest of the application.
- Using successful guest boot as the primary correctness test.

---

# 9. Final assessment

Crucible has a viable path to becoming a genuinely excellent Linux desktop VM manager.

The current code proves that the desktop virtualization stack can work without QEMU, libvirt, SPICE, VNC, or legacy graphics hardware.

The difficult remaining work is largely systems engineering:

- Memory ownership.
- Device lifecycle.
- Protocol correctness.
- Failure handling.
- Resource isolation.
- Synchronization.
- Repeatable testing.

Those are solvable problems.

My strongest recommendation is to **preserve the working desktop experience while systematically replacing the infrastructure underneath it**.

Start with `virtio-queue`, restricted DMA memory views, and a unified PCI transport. Those three changes will improve almost every subsequent area of development.

I would authorize a substantial internal rewrite immediately and keep Fedora GNOME with Venus booting throughout the transition.

---

**Review scope:** This was a read-only review of the working tree based on commit `8a21da3`, including the existing uncommitted changes. I also inspected the installed Flatpak deployment and relevant upstream library sources. I did not modify files, rebuild the project, boot a guest, or independently reproduce the reported CPU measurements. Runtime-dependent findings and library compatibility recommendations therefore still require validation on the target hardware.