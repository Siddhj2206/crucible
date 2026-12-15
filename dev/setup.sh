#!/bin/sh
# Get a checkout ready to build, on any distro, mutable or image-based:
#
#   mise run setup        (or: sh dev/setup.sh)
#
# Crucible needs no -devel packages. triton-engine dlopens Wayland and EGL, and
# links only libxkbcommon, which every Wayland desktop already has at runtime.
# This finds that runtime library and puts a link-only name for it in dev/lib
# (gitignored), which mise.toml hands the linker, and a pkg-config entry for
# xkbcommon in dev/lib/pkgconfig, which smithay-client-toolkit's build asks for.
# It also installs the commit-msg hook.
#
# Needs: a C toolchain (the Rust linker driver and glibc's start files) and
# pkg-config.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
lib="$repo/dev/lib"
missing=0

say() { printf '%s\n' "$*"; }
warn() { printf 'setup: %s\n' "$*" >&2; }

hint() {
    pkgs_dnf=$1 pkgs_apt=$2 pkgs_pacman=$3
    if [ -e /run/ostree-booted ]; then
        say "    image-based system: use a toolbox/distrobox, or layer it:"
        say "      rpm-ostree install $pkgs_dnf"
    elif command -v dnf >/dev/null 2>&1; then
        say "    sudo dnf install $pkgs_dnf"
    elif command -v apt-get >/dev/null 2>&1; then
        say "    sudo apt install $pkgs_apt"
    elif command -v pacman >/dev/null 2>&1; then
        say "    sudo pacman -S $pkgs_pacman"
    fi
}

find_lib() {
    found=$(/sbin/ldconfig -p 2>/dev/null | awk -v n="$1" '$1 == n && /x86-64|AArch64|64bit/ { print $NF; exit }')
    if [ -z "$found" ]; then
        found=$(/sbin/ldconfig -p 2>/dev/null | awk -v n="$1" '$1 == n { print $NF; exit }')
    fi
    if [ -z "$found" ]; then
        for dir in /usr/lib64 /lib64 /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu /usr/lib; do
            [ -e "$dir/$1" ] && found="$dir/$1" && break
        done
    fi
    printf '%s' "$found"
}

# ── link-only library names ──────────────────────────────────────────────────
mkdir -p "$lib"
target=$(find_lib "libxkbcommon.so.0")
if [ -z "$target" ]; then
    warn "no libxkbcommon.so.0 on this system"
    hint libxkbcommon libxkbcommon0 libxkbcommon
    missing=1
else
    ln -sfn "$target" "$lib/libxkbcommon.so"
fi

# smithay-client-toolkit's build script asks pkg-config for xkbcommon; it only
# needs the link flags, which point at the name above.
mkdir -p "$lib/pkgconfig"
cat >"$lib/pkgconfig/xkbcommon.pc" <<PC
# Written by dev/setup.sh: links the host's libxkbcommon through dev/lib.
Name: xkbcommon
Description: link-only entry for the host's libxkbcommon
Version: 1.0.0
Libs: -L$lib -lxkbcommon
Cflags:
PC

if ! command -v pkg-config >/dev/null 2>&1; then
    warn "no pkg-config: the Wayland toolkit's build asks it for xkbcommon"
    hint pkgconf-pkg-config pkg-config pkgconf
    missing=1
fi

# ── C toolchain ──────────────────────────────────────────────────────────────
if ! command -v cc >/dev/null 2>&1; then
    warn "no C compiler (cc): Rust links through it"
    hint gcc build-essential base-devel
    missing=1
elif [ "$missing" = 0 ]; then
    probe=$(mktemp -d)
    printf 'int main(void) { return 0; }\n' >"$probe/probe.c"
    if ! cc "$probe/probe.c" -o "$probe/probe" -L"$lib" -lxkbcommon 2>"$probe/err"; then
        warn "cc cannot link against dev/lib:"
        sed 's/^/    /' "$probe/err" >&2
        hint gcc build-essential base-devel
        missing=1
    fi
    rm -rf "$probe"
fi

# ── git hook ─────────────────────────────────────────────────────────────────
if [ -d "$repo/.git" ] || [ -f "$repo/.git" ]; then
    git -C "$repo" config core.hooksPath dev/hooks ||
        warn "could not install the commit-msg hook (git config core.hooksPath dev/hooks)"
fi

# ── runtime virtualization tools (warnings only) ─────────────────────────────
for bin in qemu-system-x86_64 qemu-img virtiofsd passt; do
    command -v "$bin" >/dev/null 2>&1 ||
        say "note: $bin not found in PATH (needed at runtime to launch VMs)"
done

if [ "$missing" = 1 ]; then
    warn "not ready; install the above and run it again"
    exit 1
fi
say "ready: \`mise run check\` builds and tests"
