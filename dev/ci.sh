#!/bin/sh
# What CI runs, in a Fedora container. Also runs locally, from the repo root:
#
#   podman run --rm -v "$PWD:/src:Z" -w /src -e CARGO_TARGET_DIR=/tmp/target \
#       registry.fedoraproject.org/fedora:45 sh dev/ci.sh [check|deps]
#
# `check` (the default): commit subject, fmt, clippy, tests.
# `deps`: only the packages and toolchain; CI runs it first, so its caches
# can key on the toolchain, then runs `check` with SKIP_DEPS=1.
#
# Only runtime libraries are installed, no -devel packages: dev/setup.sh links
# against them, as on any developer's machine.
set -eu

what=${1:-check}

deps() {
    if command -v dnf >/dev/null 2>&1; then
        dnf install -y -q --setopt=install_weak_deps=False --setopt=keepcache=1 \
            gcc pkgconf-pkg-config git-core curl \
            libxkbcommon libwayland-client libwayland-egl \
            mesa-libEGL mesa-libGLES mesa-dri-drivers
    fi

    # The toolchain mise.toml names. CI caches ~/.rustup, so this is a no-op then.
    rust=$(sed -n 's/^rust = { version = "\([^"]*\)".*/\1/p' mise.toml)
    [ "$rust" = "latest" ] && rust=stable
    if ! command -v rustup >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/rustup" ]; then
        curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain none
    fi
    export PATH="$HOME/.cargo/bin:$PATH"
    rustup toolchain install --profile minimal -c rustfmt -c clippy "$rust"
    rustup default "$rust"
}

[ "${SKIP_DEPS:-0}" = 1 ] || deps
export PATH="$HOME/.cargo/bin:$PATH"
git config --global --add safe.directory "$PWD"
sh dev/setup.sh
export LIBRARY_PATH="$PWD/dev/lib" PKG_CONFIG_PATH="$PWD/dev/lib/pkgconfig"

CARGO_CMD=cargo
if command -v mbx >/dev/null 2>&1; then
    CARGO_CMD=mbx
fi

case $what in
deps) ;;
check)
    # The pushed commit's subject is `area: what changed`.
    git log -1 --format=%B >/tmp/commit-msg && sh dev/hooks/commit-msg /tmp/commit-msg
    cargo fmt --all --check
    "$CARGO_CMD" clippy --workspace --all-targets --locked -- -D warnings
    "$CARGO_CMD" test --workspace --all-targets --locked --no-fail-fast
    "$CARGO_CMD" test --workspace --doc --locked
    ;;
*)
    echo "usage: dev/ci.sh [check|deps]" >&2
    exit 2
    ;;
esac
