#!/usr/bin/env bash
# Build the standalone `cua-driver` binary for Linux inside Docker and stage it
# where the linux image build expects it: libs/images/linux/dist/<arch>/cua-driver
# (the slim tier bakes it into /usr/local/bin).
#
#   build-cua-driver-linux.sh [arm64|amd64 ...]     (default: host arch)
#
# CUA_DRIVER_BIN=/path/to/cua-driver  stages that binary instead of building (CI
# builds cua-driver once per arch and hands the same bytes to every job; it must
# be a Linux build for the requested arch).
#
# Builds in rust:1-bookworm (glibc 2.36, so the binary runs on Ubuntu 24.04's
# 2.39). The repo root is mounted read-only because libs/cua-driver/rust
# path-depends on libs/cua crates; cargo's registry and target dir live in named
# Docker volumes, not the host mount. Native arch builds directly; a foreign
# arch runs the rust image for that platform under binfmt (Rosetta or qemu),
# which is slow.
#
# Env overrides:
#   RUST_IMAGE                    default rust:1-bookworm
#   CUA_DRIVER_GIT_SHA            source revision embedded in the binary
#                                 (default: git HEAD of this checkout)
#   CUA_DRIVER_TARGET_VOLUME      cargo target volume prefix (default
#                                 cua-driver-linux-target); give each worktree
#                                 its own, since concurrent builds of different
#                                 sources in one target dir mix their artifacts
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../../.." && pwd)"
RUST_IMAGE="${RUST_IMAGE:-rust:1-bookworm}"
VOL="${CUA_DRIVER_TARGET_VOLUME:-cua-driver-linux-target}"
host_arch() { case "$(uname -m)" in arm64|aarch64) echo arm64 ;; *) echo amd64 ;; esac; }
[ $# -gt 0 ] || set -- "$(host_arch)"

for arch in "$@"; do
    case "$arch" in arm64|amd64) ;; *) echo "unknown arch $arch" >&2; exit 2 ;; esac
    out="$HERE/dist/$arch"
    mkdir -p "$out"
    if [ -n "${CUA_DRIVER_BIN:-}" ]; then
        [ -f "$CUA_DRIVER_BIN" ] || { echo "CUA_DRIVER_BIN=$CUA_DRIVER_BIN does not exist" >&2; exit 1; }
        install -m 0755 "$CUA_DRIVER_BIN" "$out/cua-driver"
        ls -l "$out/cua-driver"
        continue
    fi
    git_sha="${CUA_DRIVER_GIT_SHA:-$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null || true)}"
    echo "==> cua-driver for linux/$arch in $RUST_IMAGE"
    docker run --rm --platform "linux/$arch" \
        -v "$REPO_ROOT:/src:ro" -v "$out:/out" \
        -v "$VOL-$arch:/target" -v "cua-driver-linux-cargo-$arch:/usr/local/cargo/registry" \
        -e CUA_DRIVER_GIT_SHA="$git_sha" \
        -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
        -w /src/libs/cua-driver/rust "$RUST_IMAGE" bash -euc '
            apt-get update -qq
            apt-get install -y -qq --no-install-recommends pkg-config libx11-dev libxi-dev libxtst-dev libxext-dev libwayland-dev libxkbcommon-dev >/dev/null
            cargo build --locked --release -p cua-driver --features cua-driver/portal-input,cua-driver/portal-capture
            install -m 0755 /target/release/cua-driver /out/cua-driver'
    ls -l "$out/cua-driver"
done
