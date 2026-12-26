#!/usr/bin/env bash
#
# cua-driver-rs local/debug installer (macOS + Linux). Builds from the
# current source tree into a durable, separate local-product namespace.
#
# Private helper invoked by install-local.sh.
#
# Rust local installer (dev-only helper for libs/cua-driver/rust):
#   --release    build the release configuration (default: debug)
#   --autostart  register an auto-start daemon (macOS: LaunchAgent;
#                Linux: systemd user unit). Default off; the post-install
#                message prints the registration command for the platform.
#   --bin-dir <path>
#                install the visible symlink to <path> instead of
#                ~/.local/bin. Takes precedence over
#                CUA_DRIVER_LOCAL_INSTALL_DIR; must be absolute.
#
# Not for end-users — scripts/install.sh fetches a built release from
# GitHub. This script is for the developer loop (rapid edit/build/test
# on a Linux or macOS host).
#
# Linux layout produced (matches install.sh):
#
#   ${CUA_DRIVER_LOCAL_HOME:-$HOME/.cua-driver-local}/packages/
#       releases/<version>-local-<config>-<target>/cua-driver-local
#       current/cua-driver-local
#   ${CUA_DRIVER_LOCAL_INSTALL_DIR:-$HOME/.local/bin}/cua-driver-local
#
# macOS layout produced:
#   /Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local
#   $HOME/.local/bin/cua-driver-local -> .../CuaDriverLocal.app/Contents/MacOS/cua-driver-local
#
# The version string carries `-local-debug` / `-local-release` so it
# never collides with a real release dir and is trivial to GC.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# Rust workspace root: scripts/ is the cross-cutting installer dir at
# libs/cua-driver/scripts/; the Cargo workspace lives one level deeper
# under libs/cua-driver/rust/.
REPO_ROOT="$(cd "$SCRIPT_DIR/../rust" && pwd)"

# Embed local-build provenance in `get_config`. An explicit value remains
# authoritative for source snapshots copied to VMs without `.git`; otherwise
# derive HEAD from the checkout that is actually being built. Keep dirty local
# developer builds honest instead of claiming byte-for-byte provenance from
# the clean commit.
if [ -z "${CUA_DRIVER_SOURCE_SHA:-}" ]; then
    if ! command -v git >/dev/null 2>&1; then
        echo "error: git is required to determine CUA_DRIVER_SOURCE_SHA; set it explicitly for a source snapshot" >&2
        exit 1
    fi
    CUA_DRIVER_SOURCE_SHA="$(git -C "$REPO_ROOT" rev-parse --verify 'HEAD^{commit}' 2>/dev/null || true)"
    if ! printf '%s' "$CUA_DRIVER_SOURCE_SHA" | grep -Eq '^[0-9a-fA-F]{40}([0-9a-fA-F]{24})?$'; then
        echo "error: could not determine an exact Git commit for $REPO_ROOT; set CUA_DRIVER_SOURCE_SHA explicitly" >&2
        exit 1
    fi
    if [ -n "$(git -C "$REPO_ROOT" status --porcelain --untracked-files=normal 2>/dev/null)" ]; then
        CUA_DRIVER_SOURCE_SHA="${CUA_DRIVER_SOURCE_SHA}-dirty"
    fi
fi
export CUA_DRIVER_SOURCE_SHA

BOLD=$(tput bold 2>/dev/null || true)
NORMAL=$(tput sgr0 2>/dev/null || true)
RED=$(tput setaf 1 2>/dev/null || true)
GREEN=$(tput setaf 2 2>/dev/null || true)
BLUE=$(tput setaf 4 2>/dev/null || true)
YELLOW=$(tput setaf 3 2>/dev/null || true)

if [ "$(id -u)" -eq 0 ] || [ -n "${SUDO_USER:-}" ]; then
    echo "${RED}Error: do not run this script with sudo or as root.${NORMAL}"
    echo "It prompts for sudo on the specific operations that need it."
    exit 1
fi

# --- Parse arguments ----------------------------------------------------

BUILD_CONFIG="debug"
INSTALL_AUTOSTART=false
# Empty means "not passed" — the env var / default applies instead (see BIN_DIR below).
BIN_DIR_OVERRIDE=""
case "${CUA_DRIVER_REQUIRE_STABLE_SIGNING:-0}" in
    0|false|no|"") CUA_DRIVER_REQUIRE_STABLE_SIGNING=0 ;;
    1|true|yes) CUA_DRIVER_REQUIRE_STABLE_SIGNING=1 ;;
    *)
        echo "${RED}Error: CUA_DRIVER_REQUIRE_STABLE_SIGNING must be 0 or 1.${NORMAL}" >&2
        exit 2
        ;;
esac
export CUA_DRIVER_REQUIRE_STABLE_SIGNING

while [ "$#" -gt 0 ]; do
    case "$1" in
        --release)
            BUILD_CONFIG="release"
            ;;
        --autostart)
            INSTALL_AUTOSTART=true
            ;;
        --require-stable-signing)
            CUA_DRIVER_REQUIRE_STABLE_SIGNING=1
            export CUA_DRIVER_REQUIRE_STABLE_SIGNING
            ;;
        --bin-dir)
            if [ "$#" -lt 2 ]; then
                echo "${RED}Error: --bin-dir requires a value.${NORMAL}" >&2
                exit 2
            fi
            BIN_DIR_OVERRIDE="$2"
            shift
            ;;
        --bin-dir=*)
            BIN_DIR_OVERRIDE="${1#*=}"
            ;;
        --help|-h)
            echo "${BOLD}${BLUE}cua-driver-rs local installer${NORMAL}"
            echo "Usage: $0 [OPTIONS]"
            echo ""
            echo "Options:"
            echo "  --release     Build the release configuration (default: debug)."
            echo "  --autostart   Also register a logon-time daemon:"
            echo "                  macOS: LaunchAgent under ~/Library/LaunchAgents"
            echo "                  Linux: systemd --user unit"
            echo "                On macOS this also fixes TCC: a launchd-started daemon"
            echo "                is attributed to com.trycua.driver.local (not your terminal),"
            echo "                so you grant Accessibility + Screen Recording once and"
            echo "                every cua-driver-local call/mcp routes through it correctly."
            echo "  --bin-dir <path>"
            echo "                Install the visible cua-driver-local symlink to <path>"
            echo "                instead of ~/.local/bin. Must be an absolute path; takes"
            echo "                precedence over CUA_DRIVER_LOCAL_INSTALL_DIR."
            echo "  --require-stable-signing"
            echo "                On macOS, stop before replacing the installed app unless"
            echo "                a certificate-backed identity is available. Recommended"
            echo "                for behavior and E2E verification."
            echo "  --help        Show this help."
            echo ""
            echo "Examples:"
            echo "  $0                       # debug build, install junction layout"
            echo "  $0 --release             # release build"
            echo "  $0 --release --autostart # release + daemon at logon"
            exit 0
            ;;
        *)
            echo "${RED}Unknown option: $1${NORMAL}"
            echo "Use --help for usage."
            exit 1
            ;;
    esac
    shift
done

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
    Darwin) TARGET_TRIPLE="${ARCH}-apple-darwin" ;;
    Linux)  TARGET_TRIPLE="${ARCH}-unknown-linux-gnu" ;;
    *)      echo "${RED}Unsupported OS: $OS${NORMAL}"; exit 1 ;;
esac

HOME_DIR="${CUA_DRIVER_LOCAL_HOME:-$HOME/.cua-driver-local}"
BIN_DIR="${BIN_DIR_OVERRIDE:-${CUA_DRIVER_LOCAL_INSTALL_DIR:-$HOME/.local/bin}}"
# The symlink is created after this script cds into the Cargo workspace, so a
# relative path would silently land inside rust/ — and uninstall-local.sh
# rejects relative values outright, leaving it unremovable. Fail loudly instead.
case "$BIN_DIR" in
    /*) ;;
    *)
        echo "${RED}Error: bin dir must be an absolute path (got: $BIN_DIR).${NORMAL}" >&2
        echo "Set it via --bin-dir /abs/path or CUA_DRIVER_LOCAL_INSTALL_DIR=/abs/path." >&2
        exit 2
        ;;
esac
RELEASES_DIR="$HOME_DIR/packages/releases"
CURRENT_LINK="$HOME_DIR/packages/current"

VERSION_TAG="0.0.0-local-$BUILD_CONFIG"
VERSIONED_DIR="$RELEASES_DIR/$VERSION_TAG-$TARGET_TRIPLE"

echo "${BOLD}${BLUE}cua-driver-rs local installer${NORMAL}"
echo "  source:  ${BOLD}$REPO_ROOT${NORMAL}"
echo "  sha:     ${BOLD}$CUA_DRIVER_SOURCE_SHA${NORMAL}"
echo "  config:  ${BOLD}$BUILD_CONFIG${NORMAL}"
echo "  target:  ${BOLD}$TARGET_TRIPLE${NORMAL}"
echo "  bin:     ${BOLD}$BIN_DIR/cua-driver-local${NORMAL}"
echo "  current: ${BOLD}$CURRENT_LINK${NORMAL}"
echo ""

# --- Prerequisites ------------------------------------------------------

if ! command -v cargo >/dev/null 2>&1; then
    # Common rustup default install at $HOME/.cargo/bin/cargo — source the
    # rustup-shipped env script if present so cargo + rustc + the active
    # toolchain shims all land on PATH for the rest of this script. This
    # matters because rustup-init writes the PATH-prepending line into the
    # user's shell rc, which only takes effect in NEW interactive shells —
    # a fresh post-rustup invocation of `./install-local.sh` in the same
    # shell as the rustup install would otherwise fail here even though
    # cargo is on disk.
    if [ -f "$HOME/.cargo/env" ]; then
        # shellcheck disable=SC1091
        . "$HOME/.cargo/env"
    elif [ -x "$HOME/.cargo/bin/cargo" ]; then
        # Older rustup installs (or non-rustup Cargo installs) may lack
        # the env script — directly prepend the canonical bin dir.
        export PATH="$HOME/.cargo/bin:$PATH"
    fi
fi
if ! command -v cargo >/dev/null 2>&1; then
    echo "${RED}Error: cargo not found on PATH.${NORMAL}"
    echo "Install Rust via rustup: https://rustup.rs/"
    echo "After install, either open a new shell or run: . \$HOME/.cargo/env"
    exit 1
fi

# --- Build --------------------------------------------------------------

# Keep Cargo's output directory and the binary staged below on one path.
# Cargo resolves a relative CARGO_TARGET_DIR from the workspace we build in,
# so make that resolution explicit before invoking it.
BUILD_TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
case "$BUILD_TARGET_DIR" in
    /*) ;;
    *) BUILD_TARGET_DIR="$REPO_ROOT/$BUILD_TARGET_DIR" ;;
esac
export CARGO_TARGET_DIR="$BUILD_TARGET_DIR"

echo "${BOLD}Building cua-driver ($BUILD_CONFIG)...${NORMAL}"
cd "$REPO_ROOT"
if [ -n "${CUA_E2E_DESKTOP:-}" ]; then
    if [ "$BUILD_CONFIG" != release ] || { [ "$OS" = Darwin ] && [ "$CUA_DRIVER_REQUIRE_STABLE_SIGNING" != 1 ]; } ||
        [ "${GITHUB_ACTIONS:-}" != true ] || [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] ||
        [ "$CUA_DRIVER_SOURCE_SHA" != "${CUA_E2E_SOURCE_SHA:-}" ]; then
        echo "Desktop build transfer requires an exact hosted release install (stable signing on macOS)" >&2
        exit 1
    fi
    python3 "$REPO_ROOT/../../../scripts/ci/lib/desktop_e2e.py" restore driver
elif [ "$BUILD_CONFIG" = "release" ]; then
    cargo build --release -p cua-driver -p cursor-theme-cli
else
    cargo build -p cua-driver -p cursor-theme-cli
fi

BUILT_BINARY="$BUILD_TARGET_DIR/$BUILD_CONFIG/cua-driver"
BUILT_THEME_BINARY="$BUILD_TARGET_DIR/$BUILD_CONFIG/cua-cursor-theme"
BUILT_LAUNCH_HELPER_BINARY="$BUILD_TARGET_DIR/$BUILD_CONFIG/cua-launch-helper"
if [ ! -x "$BUILT_BINARY" ]; then
    echo "${RED}Error: build produced no binary at $BUILT_BINARY${NORMAL}"
    exit 1
fi
if [ ! -x "$BUILT_THEME_BINARY" ]; then
    echo "${RED}Error: build produced no cursor-theme compiler at $BUILT_THEME_BINARY${NORMAL}"
    exit 1
fi
if [ "$OS" = "Darwin" ] && [ ! -x "$BUILT_LAUNCH_HELPER_BINARY" ]; then
    echo "${RED}Error: build produced no launch helper at $BUILT_LAUNCH_HELPER_BINARY${NORMAL}"
    exit 1
fi
echo ""

# --- Stage into versioned release dir + repoint `current` --------------

echo "${BOLD}Staging into $VERSIONED_DIR${NORMAL}"
mkdir -p "$VERSIONED_DIR"

# Copy through a temp file in the same directory, then rename over the
# destination.
#
# A plain `cp` opens the destination with O_TRUNC and writes in place. When a
# previous cua-driver-local is still running out of that exact path — the
# common case, since the version tag is stable per config, so every rebuild
# targets the same file — Linux refuses the open with ETXTBSY and the install
# dies mid-stage:
#
#   cp: cannot create regular file '.../cua-driver-local': Text file busy
#
# The daemon stop further below cannot prevent this: it runs after the swap,
# and a manually launched `serve` is not always reachable by it anyway.
# rename(2) has no such restriction — the running process keeps executing the
# old inode until it exits, and the new bytes are published atomically, so a
# concurrent exec sees either the whole old binary or the whole new one.
stage_binary() {
    stage_src="$1"
    stage_dest="$2"
    stage_tmp="$stage_dest.stage.$$"
    rm -f "$stage_tmp"
    cp "$stage_src" "$stage_tmp"
    chmod +x "$stage_tmp"
    mv -f "$stage_tmp" "$stage_dest"
}
stage_binary "$BUILT_BINARY" "$VERSIONED_DIR/cua-driver-local"
stage_binary "$BUILT_THEME_BINARY" "$VERSIONED_DIR/cua-cursor-theme"
if [ "$OS" = "Darwin" ]; then
    stage_binary "$BUILT_LAUNCH_HELPER_BINARY" "$VERSIONED_DIR/cua-launch-helper"
fi

# Re-sign with a fresh ad-hoc signature.
#
# macOS 26+ Taskgated rejects the linker-emitted ad-hoc signature once
# the binary has been copied (the kernel's cached signature for the new
# inode doesn't match the embedded one strictly enough for the newer
# CODESIGNING namespace). Result is `SIGKILL (Code Signature Invalid)
# — Taskgated Invalid Signature` on first run, no stderr output, exit
# code 137 — extremely confusing without a diagnostic-report dig. The
# fix: re-sign in place. `codesign --force --sign -` emits a fresh
# ad-hoc signature keyed to the new on-disk bytes, which Taskgated
# accepts. Cheap (~50ms on a 40MB binary). macOS-only — no-op on Linux.
if [ "$OS" = "Darwin" ]; then
    if command -v codesign >/dev/null 2>&1; then
        codesign --force --sign - "$VERSIONED_DIR/cua-driver-local" 2>/dev/null \
            || echo "${YELLOW}warning: codesign --force --sign - failed; first run may fail with SIGKILL on macOS 26+${NORMAL}" >&2
        codesign --force --sign - "$VERSIONED_DIR/cua-cursor-theme" 2>/dev/null \
            || echo "${YELLOW}warning: cursor-theme sidecar signing failed${NORMAL}" >&2
        codesign --force --options runtime,library \
            --identifier com.trycua.driver.launch-helper \
            --sign - "$VERSIONED_DIR/cua-launch-helper" 2>/dev/null \
            || echo "${YELLOW}warning: launch-helper signing failed${NORMAL}" >&2
    fi
fi

# Skill pack — stage from the repo so the `current` symlink below
# transparently exposes it to agents. Mirrors what install.sh does
# from a release tarball.
SOURCE_SKILLS="$REPO_ROOT/Skills/cua-driver"
if [ -d "$SOURCE_SKILLS" ]; then
    STAGED_SKILLS="$VERSIONED_DIR/Skills/cua-driver"
    rm -rf "$STAGED_SKILLS"
    mkdir -p "$(dirname "$STAGED_SKILLS")"
    cp -R "$SOURCE_SKILLS" "$STAGED_SKILLS"
    echo "${GREEN}staged skill pack at $STAGED_SKILLS${NORMAL}"
fi

# The integer "version" of a GNOME helper metadata.json, or nothing.
helper_metadata_version() {
    sed -n 's/.*"version"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$1" 2>/dev/null | head -n 1 || true
}

# Keep an already-installed GNOME helper aligned with the source-built driver.
# Installing the helper is still opt-in. Once present, however, leaving old
# compositor artwork behind after install-local creates a misleading
# cross-platform mismatch.
if [ "$OS" = "Linux" ]; then
    SOURCE_WAYLAND_HELPER="$REPO_ROOT/../wayland-helper"
    if [ -d "$SOURCE_WAYLAND_HELPER/winrects@cua" ]; then
        STAGED_WAYLAND_HELPER="$VERSIONED_DIR/wayland-helper"
        mkdir -p "$STAGED_WAYLAND_HELPER"
        cp -R "$SOURCE_WAYLAND_HELPER/." "$STAGED_WAYLAND_HELPER/"

        INSTALLED_WAYLAND_HELPER="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions/winrects@cua"
        if [ -d "$INSTALLED_WAYLAND_HELPER" ]; then
            # The helper's API is additive and shared with other apps that
            # bundle it, so never replace a newer installed helper.
            BUNDLED_HELPER_VERSION=$(helper_metadata_version "$SOURCE_WAYLAND_HELPER/winrects@cua/metadata.json")
            INSTALLED_HELPER_VERSION=$(helper_metadata_version "$INSTALLED_WAYLAND_HELPER/metadata.json")
            if [ "${INSTALLED_HELPER_VERSION:-0}" -gt "${BUNDLED_HELPER_VERSION:-0}" ]; then
                echo "kept installed GNOME helper v$INSTALLED_HELPER_VERSION (newer than bundled v${BUNDLED_HELPER_VERSION:-?})"
            else
                cp "$SOURCE_WAYLAND_HELPER/winrects@cua/metadata.json" \
                    "$SOURCE_WAYLAND_HELPER/winrects@cua/extension.js" \
                    "$INSTALLED_WAYLAND_HELPER/"
                echo "${GREEN}updated installed GNOME helper; reload the GNOME session to activate it${NORMAL}"
            fi
        fi
    fi
fi

# Atomically point `current` at the new versioned release dir.
#
# Previous version used `ln -s … current.new` + `mv -Tf current.new current`
# with a BSD `mv -f` fallback. The BSD fallback path is broken: when the
# destination is a symlink-to-directory, BSD `mv` *follows* it and drops
# the temp symlink INSIDE the directory as `current/current.new`, leaving
# stale `current.new` orphans at both levels and the actual `current`
# symlink untouched. macOS doesn't ship GNU `mv` so the `-Tf` path never
# fires on this host.
#
# `ln -sfn` is the POSIX primitive that does what we wanted from the
# start: replace the existing symlink atomically, without dereferencing.
# Works the same on macOS BSD and Linux GNU coreutils. No temp file
# means no orphan to clean up on partial failure.
mkdir -p "$HOME_DIR/packages"
# Sweep any orphan temp from a previous (pre-fix) run before re-creating.
rm -f "$CURRENT_LINK.new"
ln -sfn "$VERSIONED_DIR" "$CURRENT_LINK"
echo "${GREEN}current -> $VERSIONED_DIR${NORMAL}"
echo ""

# --- macOS: stable local code-signing identity (so TCC grants survive rebuilds) ---
#
# Keep policy in a sourceable helper so strict/fallback behavior can be tested
# without building or installing the app.
# shellcheck source-path=SCRIPTDIR
# shellcheck source=_local-signing.sh
. "$SCRIPT_DIR/_local-signing.sh"

# --- macOS: wrap the binary in CuaDriverLocal.app for a stable TCC identity ---
#
# TCC keys Accessibility / Screen-Recording grants on the bundle
# identifier (com.trycua.driver.local), not the bare executable path. A loose
# binary gets grants attributed to its ad-hoc cdhash, which changes on
# every rebuild — so permissions silently reset and never appear cleanly
# under System Settings. Mirror the production path (install.sh) + the CD
# bundle-assembly step: drop the freshly built binary into the checked-in
# CuaDriverBundle skeleton, install the bundle to /Applications, and point
# the visible bin at the binary INSIDE the bundle. Linux/Windows have no
# .app concept and keep the bare-binary symlink below.
APP_DEST="/Applications/CuaDriverLocal.app"
if [ "$OS" = "Darwin" ]; then
    SKELETON="$REPO_ROOT/scripts/CuaDriverBundle"
    if [ ! -d "$SKELETON/Contents" ]; then
        echo "${RED}Error: bundle skeleton missing at $SKELETON${NORMAL}" >&2
        exit 1
    fi
    APP_STAGE="$VERSIONED_DIR/CuaDriverLocal.app"
    rm -rf "$APP_STAGE"
    mkdir -p "$APP_STAGE/Contents/MacOS" "$APP_STAGE/Contents/Helpers"
    cp -R "$SKELETON/Contents/." "$APP_STAGE/Contents/"
    cp "$VERSIONED_DIR/cua-driver-local" "$APP_STAGE/Contents/MacOS/cua-driver-local"
    cp "$VERSIONED_DIR/cua-cursor-theme" "$APP_STAGE/Contents/MacOS/cua-cursor-theme"
    cp "$VERSIONED_DIR/cua-launch-helper" "$APP_STAGE/Contents/Helpers/cua-launch-helper"
    chmod +x "$APP_STAGE/Contents/MacOS/cua-driver-local"
    chmod +x "$APP_STAGE/Contents/MacOS/cua-cursor-theme"
    chmod 0755 "$APP_STAGE/Contents/Helpers/cua-launch-helper"
    rm -f "$APP_STAGE/Contents/MacOS/.gitkeep"
    PREVIOUS_REQUIREMENT=""
    if [ -d "$APP_DEST" ] && command -v codesign >/dev/null 2>&1; then
        PREVIOUS_REQUIREMENT="$(designated_requirement "$APP_DEST")"
    fi
    # Stamp the local build version so the bundle reports something sane.
    if command -v plutil >/dev/null 2>&1; then
        plutil -replace CFBundleShortVersionString -string "$VERSION_TAG" \
            "$APP_STAGE/Contents/Info.plist" 2>/dev/null || true
        plutil -replace CFBundleVersion -string "$VERSION_TAG" \
            "$APP_STAGE/Contents/Info.plist" 2>/dev/null || true
        plutil -replace CFBundleExecutable -string "cua-driver-local" \
            "$APP_STAGE/Contents/Info.plist"
        plutil -replace CFBundleIdentifier -string "com.trycua.driver.local" \
            "$APP_STAGE/Contents/Info.plist"
        plutil -replace CFBundleName -string "Cua Driver Local" \
            "$APP_STAGE/Contents/Info.plist"
        plutil -replace CFBundleDisplayName -string "Cua Driver Local" \
            "$APP_STAGE/Contents/Info.plist"
    fi
    # Sign the staged bundle before touching the live installation. Required on
    # macOS 26+ where Taskgated rejects a copied binary's stale signature.
    # Prefer the STABLE self-signed identity so TCC grants survive rebuilds;
    # never downgrade an existing certificate-signed installation to ad-hoc,
    # because that would invalidate its working TCC grants.
    if command -v codesign >/dev/null 2>&1; then
        if ! sign_staged_local_app "$APP_STAGE" "$APP_DEST"; then
            exit 1
        fi
        if ! codesign --verify --deep --strict "$APP_STAGE" 2>/dev/null; then
            echo "${RED}Error: staged CuaDriverLocal.app failed signature verification; live installation was not changed.${NORMAL}" >&2
            exit 1
        fi
        STAGED_REQUIREMENT="$(designated_requirement "$APP_STAGE")"
        STAGED_SIGNING_CLASS="$(classify_designated_requirement "$STAGED_REQUIREMENT")"
    else
        echo "${RED}Error: codesign is required to install CuaDriverLocal.app safely.${NORMAL}" >&2
        exit 1
    fi

    # Install to /Applications (user-writable for admins; no sudo — same as
    # install.sh). Keep the prior bundle available until the copy completes so
    # an interrupted install cannot leave a corrupt live app.
    APP_BACKUP="${APP_DEST}.install-backup.$$"
    rm -rf "$APP_BACKUP"
    if [ -d "$APP_DEST" ]; then
        mv "$APP_DEST" "$APP_BACKUP"
    fi
    install_valid=false
    if ditto "$APP_STAGE" "$APP_DEST" \
       && codesign --verify --deep --strict "$APP_DEST" 2>/dev/null; then
        INSTALLED_REQUIREMENT="$(designated_requirement "$APP_DEST")"
        INSTALLED_SIGNING_CLASS="$(classify_designated_requirement "$INSTALLED_REQUIREMENT")"
        if [ "$INSTALLED_REQUIREMENT" = "$STAGED_REQUIREMENT" ] \
           && [ "$INSTALLED_SIGNING_CLASS" = "$STAGED_SIGNING_CLASS" ] \
           && [ "$INSTALLED_SIGNING_CLASS" != "unknown" ]; then
            install_valid=true
        fi
    fi
    if [ "$install_valid" = true ]; then
        rm -rf "$APP_BACKUP"
    else
        rm -rf "$APP_DEST"
        if [ -d "$APP_BACKUP" ]; then
            mv "$APP_BACKUP" "$APP_DEST"
        fi
        echo "${RED}Error: installed CuaDriverLocal.app did not preserve its verified signing identity; restored the previous bundle.${NORMAL}" >&2
        exit 1
    fi
    echo "${GREEN}installed $APP_DEST${NORMAL}"
    if [ "$INSTALLED_SIGNING_CLASS" = "certificate-backed" ]; then
        echo "${GREEN}verified installed designated requirement: certificate-backed (stable across rebuilds)${NORMAL}"
    else
        echo "${YELLOW}verified installed designated requirement: ad-hoc cdhash (changes on rebuild)${NORMAL}" >&2
    fi

    # --- Force LaunchServices registration of the freshly-copied bundle ----
    #
    # `ditto` drops the bundle on disk, but LaunchServices registers the new
    # com.trycua.driver.local identity ASYNCHRONOUSLY (seconds later). Until it
    # does, launching the bundle (what `permissions grant` / MCP do to start
    # the daemon) can fail with -1728. A synchronous `lsregister -f` closes
    # that race so both the reset and the first launch resolve the bundle id.
    LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister"
    if [ -x "$LSREGISTER" ]; then
        "$LSREGISTER" -f "$APP_DEST" >/dev/null 2>&1 || true
    fi

fi

# --- Visible-bin symlink ------------------------------------------------
#
# On macOS point at the binary INSIDE the installed bundle so the process
# that actually runs carries the com.trycua.driver.local identity (TCC keys
# grants on it). On Linux/Windows point at the versioned-store binary.
mkdir -p "$BIN_DIR"
if [ "$OS" = "Darwin" ]; then
    BIN_TARGET="$APP_DEST/Contents/MacOS/cua-driver-local"
else
    BIN_TARGET="$CURRENT_LINK/cua-driver-local"
fi
ln -sf "$BIN_TARGET" "$BIN_DIR/cua-driver-local"
echo "${GREEN}$BIN_DIR/cua-driver-local -> $BIN_TARGET${NORMAL}"
echo ""

INSTALLED_BIN="$BIN_DIR/cua-driver-local"

# --- Stop any pre-swap cua-driver daemons ------------------------------
#
# Mirror of install-local.ps1's daemon kill — the new binary is now
# under packages/current/, but any LaunchAgent / systemd user unit /
# manual `serve` shell is still running off the OLD binary. Stop them
# so the next invocation picks up this build. Best-effort, never
# fails the install. Survivors (rare on Unix — `pkill` reaches all
# user-owned procs without elevation) get a yellow hint.
#
# NOTE: do not use `pkill -x cua-driver-local`. `-x` compares against the
# kernel's truncated process name — 15 chars on Linux (`comm`) — and
# `cua-driver-local` is 16, so on Linux it silently matched nothing and
# every pre-swap daemon survived the install. Match argv[0] instead, and
# anchor it: an unanchored `-f` pattern also matches the launcher shells
# whose script *text* contains the daemon path, killing the surrounding
# session rather than the daemon.
if [ "$OS" = "Darwin" ]; then
    launchctl unload "$HOME/Library/LaunchAgents/com.trycua.cua-driver-local.plist" 2>/dev/null || true
elif [ "$OS" = "Linux" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl --user stop cua-driver-local.service >/dev/null 2>&1 || true
fi
for _daemon_bin in "$INSTALLED_BIN" "$BIN_TARGET"; do
    [ -n "$_daemon_bin" ] || continue
    pkill -f "^${_daemon_bin}([[:space:]]|\$)" >/dev/null 2>&1 || true
done
unset _daemon_bin

# A changed ad-hoc cdhash leaves the old csreq attached to this bundle's TCC
# rows. Once the new bundle is registered and old daemons are stopped, reset
# only its Accessibility and ScreenCapture rows so `permissions grant` can
# create entries for the new identity.
if [ "$OS" = "Darwin" ]; then
    if ! reset_local_tcc_after_ad_hoc_change \
        "$PREVIOUS_REQUIREMENT" "$INSTALLED_REQUIREMENT"; then
        exit 1
    fi
fi

# Agent skill pack symlinks: NOT auto-created. Run
# `cua-driver skills install --local` to symlink agent dirs to the
# staged copy at $VERSIONED_DIR/Skills/cua-driver above.
echo ""

# --- Autostart (optional) ----------------------------------------------

if [ "$INSTALL_AUTOSTART" = true ]; then
    if [ "$OS" = "Darwin" ]; then
        PLIST_PATH="$HOME/Library/LaunchAgents/com.trycua.cua-driver-local.plist"
        echo "${BOLD}Writing LaunchAgent → $PLIST_PATH${NORMAL}"
        mkdir -p "$(dirname "$PLIST_PATH")"
        # Interactive keeps launchd from applying its daemon CPU and I/O
        # limits to the driver, which slow list_windows under load.
        cat >"$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.trycua.cua-driver-local</string>
  <key>ProgramArguments</key>
  <array>
    <string>$INSTALLED_BIN</string>
    <string>serve</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>$HOME_DIR/serve.out.log</string>
  <key>StandardErrorPath</key><string>$HOME_DIR/serve.err.log</string>
</dict>
</plist>
EOF
        launchctl unload "$PLIST_PATH" 2>/dev/null || true
        launchctl load "$PLIST_PATH"
        echo "${GREEN}Loaded.${NORMAL} Manage with launchctl load / unload \"$PLIST_PATH\"."
    elif [ "$OS" = "Linux" ]; then
        UNIT_PATH="$HOME/.config/systemd/user/cua-driver-local.service"
        echo "${BOLD}Writing systemd user unit → $UNIT_PATH${NORMAL}"
        mkdir -p "$(dirname "$UNIT_PATH")"
        cat >"$UNIT_PATH" <<EOF
[Unit]
Description=cua-driver-local serve daemon
After=graphical-session.target

[Service]
ExecStart=$INSTALLED_BIN serve
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
EOF
        systemctl --user daemon-reload
        systemctl --user enable --now cua-driver-local.service
        echo "${GREEN}Enabled.${NORMAL} Manage with systemctl --user {start|stop|status} cua-driver-local."
    fi
    echo ""
fi

# --- Done ---------------------------------------------------------------

echo "${BOLD}${GREEN}Installed.${NORMAL}"
echo "  ${BOLD}$INSTALLED_BIN${NORMAL}"
echo ""

# Unified post-install hints come from a single shared text file so the
# 4 Rust installers (this script + install-local.ps1 + _install-rust.sh +
# install.ps1) never drift. The .txt holds the OS-agnostic bulk
# (Try-it / skill pack / MCP setup / docs link) with {{BINARY}}
# placeholders; OS-specific bits stay inline below.
HINTS_TXT="$SCRIPT_DIR/post-install-hints.txt"
if [ -f "$HINTS_TXT" ]; then
    sed "s|{{BINARY}}|$INSTALLED_BIN|g" "$HINTS_TXT"
else
    # Repo layout changed or running from an unexpected location — fall
    # back to one-line essentials so users still know what to do next.
    echo "Next steps: $INSTALLED_BIN --version  |  $INSTALLED_BIN mcp-config  |  $INSTALLED_BIN skills install"
    echo "Docs: https://github.com/trycua/cua/tree/main/libs/cua-driver/rust"
fi

# The local/release identity split deliberately stopped source installs from
# creating or repairing the published `cua-driver` name. Make the resulting
# migration state explicit when only the local product is present: otherwise
# an existing MCP client can keep launching a now-missing release path even
# though this install completed successfully. Do not create a compatibility
# symlink here; that would collapse the separate product identities again.
RELEASE_BIN="$BIN_DIR/cua-driver"
if [ ! -e "$RELEASE_BIN" ]; then
    echo ""
    echo "${YELLOW}Migration note: the published cua-driver CLI is not installed at $RELEASE_BIN.${NORMAL}" >&2
    echo "  Existing MCP clients configured for 'cua-driver' will not use this local build." >&2
    echo "  To configure Codex for the local build, run:" >&2
    echo "    $INSTALLED_BIN mcp-config --client codex" >&2
    echo "  To restore the published product instead, run:" >&2
    echo '    /bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"' >&2
fi

# OS-specific autostart hint (kept inline; per-shell natural location).
if [ "$INSTALL_AUTOSTART" != true ]; then
    echo ""
    if [ "$OS" = "Darwin" ]; then
        echo "Auto-start (recommended on macOS): re-run with --autostart to register a LaunchAgent."
        echo "  A launchd-started daemon is attributed to com.trycua.driver.local (not your terminal),"
        echo "  so permission prompts say \"Cua Driver Local\" and grants stick — grant Accessibility +"
        echo "  Screen Recording once and every cua-driver-local call/mcp routes through it correctly."
        echo "  (Without it, a prompt raised from a terminal attributes to the terminal instead.)"
    else
        echo "Auto-start (optional): re-run with --autostart to register a systemd user unit."
    fi
    echo ""
fi
