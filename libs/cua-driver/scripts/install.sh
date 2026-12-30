#!/bin/bash
# cua-driver installer — download and install the Rust implementation.
# Downloads the latest release from GitHub Releases and wires it into the user's PATH.
#
# Usage (from README + release body):
#   /bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"
#
# Flags:
#   --bin-dir <path>     install the cua-driver wrapper to <path> instead of
#                        ~/.local/bin (e.g. /usr/local/bin — that target needs sudo)
#   --no-modify-path     skip auto-appending an `export PATH=...` line to your
#                        shell rc when ~/.local/bin is missing from PATH
#   --channel <name>     persist and install the latest stable or nightly release
#   --require-signature  fail unless the release archive's Sigstore bundle
#                        verifies with cosign (every archive is always checked
#                        against the release's SHA256SUMS)
#   --no-connect         do not connect Claude Code, Codex and Cursor, and skip
#                        the permission guide
#   --no-skills          do not refresh an agent skill pack that is already
#                        installed (one is never installed by an upgrade)
#   --no-permissions     do not open the macOS permission guide
#   --no-test            do not run `cua-driver test` at the end
#
# Env overrides:
#   CUA_DRIVER_RS_VERSION=0.6.8    pin a specific Rust release tag
#   CUA_DRIVER_RS_INSTALL_DIR=PATH same as --bin-dir
#   CUA_DRIVER_NO_MODIFY_PATH=1    same as --no-modify-path
#   CUA_DRIVER_NO_CONNECT=1        same as --no-connect
#   CUA_DRIVER_NO_SKILLS=1         same as --no-skills
#   CUA_DRIVER_NO_PERMISSIONS=1    same as --no-permissions
#   CUA_DRIVER_NO_TEST=1           same as --no-test
#   CUA_DRIVER_RS_HOME=PATH        package and release-channel state home
#   CUA_DRIVER_RS_REQUIRE_SIGNATURE=1  same as --require-signature
#
# Uninstall:
#   /bin/bash -c "$(curl -fsSL https://cua.ai/driver/uninstall.sh)"
set -euo pipefail

# Use the helper next to this script in a checkout or fetch it for a piped install.
RUST_INSTALLER_URL="https://cua.ai/driver/_install-rust.sh"

if [[ -n "${CUA_DRIVER_NO_MODIFY_PATH:-}" && -z "${CUA_DRIVER_RS_NO_MODIFY_PATH:-}" ]]; then
    export CUA_DRIVER_RS_NO_MODIFY_PATH="$CUA_DRIVER_NO_MODIFY_PATH"
fi

# Prefer the on-disk copy when this script is running from a checked-out
# tree (dev / CI). Falls back to curling the canonical URL for the
# `curl ... | bash` install path, where $BASH_SOURCE is unset / -.
LOCAL_RUST_INSTALLER=""
if [[ -n "${BASH_SOURCE[0]:-}" && "${BASH_SOURCE[0]}" != "-" && -f "${BASH_SOURCE[0]}" ]]; then
    SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
    # Helper lives next to this script under libs/cua-driver/scripts/.
    CANDIDATE="$SCRIPT_DIR/_install-rust.sh"
    if [[ -f "$CANDIDATE" ]]; then
        LOCAL_RUST_INSTALLER="$CANDIDATE"
    fi
fi

if [[ -n "$LOCAL_RUST_INSTALLER" ]]; then
    exec /bin/bash "$LOCAL_RUST_INSTALLER" "$@"
else
    if ! command -v curl >/dev/null 2>&1; then
        printf 'error: curl not found on PATH; cannot fetch %s\n' "$RUST_INSTALLER_URL" >&2
        exit 1
    fi
    # `exec` so the Rust installer replaces this process.
    RUST_INSTALLER_SCRIPT="$(curl -fsSL "$RUST_INSTALLER_URL")" || {
        printf 'error: failed to download Rust installer from %s\n' "$RUST_INSTALLER_URL" >&2
        exit 1
    }
    exec /bin/bash -c "$RUST_INSTALLER_SCRIPT" cua-driver-rs-install "$@"
fi
