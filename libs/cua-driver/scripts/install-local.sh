#!/usr/bin/env bash
# cua-driver local/debug installer — Rust backend only.
#
# This script is for developers working on the checked-out tree. It builds
# cua-driver from libs/cua-driver/rust and installs it as `cua-driver-local`,
# separate from any released `cua-driver` installation.
#
# Flags (forwarded verbatim to the Rust helper):
#   --release              build the release configuration (default: debug)
#   --autostart            register an auto-start daemon (macOS: LaunchAgent;
#                          Linux: systemd user unit). Default off.
#   --require-stable-signing
#                          on macOS, refuse to install an ad-hoc-signed app
#   --bin-dir <path>       override the symlink destination (default ~/.local/bin)
#
# Not for end-users — see install.sh for the curl-pipe-bash one-liner that
# fetches the signed release tarball.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

HELPER="$SCRIPT_DIR/_install-local-rust.sh"
if [[ ! -f "$HELPER" ]]; then
    printf 'error: installer helper not found at %s\n' "$HELPER" >&2
    exit 1
fi

exec /bin/bash "$HELPER" "$@"
