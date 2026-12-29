# Crucible

A fast, lightweight, Wayland-native Linux VM app and agent-first CLI written in Rust.

Crucible sits cleanly between GNOME Boxes and virt-manager: a native KVM/VirtIO VMM (no QEMU, no libvirt, no background daemon), max-performance defaults (`kvm`, OVMF UEFI, `memfd`, `virtio-gpu` with Venus → Virgl → 2D probing, `virtiofsd`, `passt`, PipeWire `virtio-snd`, `virtio-balloon`), and a Wayland UI built on `triton-engine`, `triton-kit`, and `triton-design`.

## Workspace

- `crates/crucible-vmm` — native Rust KVM/VirtIO VMM (`virtio-gpu` with Venus/Virgl/2D, `virtio-blk`, `virtio-scsi`, `virtio-input`, `virtio-snd`, `vhost-user-net`/`passt`, `vhost-vsock`, OVMF UEFI + ACPI + `swtpm`).
- `crates/crucible-core` — `vm.toml` config, XDG storage/state layout, host capability probing, native VMM/`virtiofsd`/`passt`/`swtpm` supervision, sparse raw/reflink disks, and serial/display transport.
- `crates/crucible` — single binary providing both the GUI manager and agent-first CLI (`run`, `stop`, `status`, `console`, `screenshot`, `exec`).

## Development

```sh
mise run setup   # link host libxkbcommon (no -devel packages) + install commit-msg hook
mise run dev     # build (release) and launch crucible (forward CLI args with `--`)
mise run check   # fmt, clippy (-D warnings), workspace + doc tests
```

To iterate against a local `../triton` checkout, create a gitignored `.cargo/config.toml`:

```toml
[patch."https://github.com/projectsolstice/triton.git"]
triton-design = { path = "../triton/crates/triton-design" }
triton-engine = { path = "../triton/crates/triton-engine" }
triton-kit = { path = "../triton/crates/triton-kit" }
```

## Roadmap

Tracked in [GitHub Issues](https://github.com/Siddhj2206/crucible/issues) and [Milestones](https://github.com/Siddhj2206/crucible/milestones) (starting from [#1](https://github.com/Siddhj2206/crucible/issues/1)).
