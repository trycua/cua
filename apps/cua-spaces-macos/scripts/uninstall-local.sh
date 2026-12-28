#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Removes Cua Spaces Local (CUA-1776), the build scripts/install-local.sh
# installs, and only that. The released Cua Spaces, ~/.cua, ~/.local/bin/cua,
# ~/.lume and their launchd jobs and Keychain items have other names and are
# never reached.
#
#   scripts/uninstall-local.sh [--yes] [--keep-permissions] [--with-lume-local]
#                              [--delete-volume-data] [--prefix DIR]
#
#   --yes, -y            do not ask first
#   --keep-permissions   keep the permissions macOS granted the app (Screen
#                        Recording, Accessibility and the rest); without it
#                        they are reset, before the app goes
#   --with-lume-local    also remove lume-local (without it, it asks, and with
#                        --yes it stays); its VMs in ~/.lume-local go with it
#   --delete-volume-data also delete Cua Volume Local's files for good: every
#                        file and its version history on this Mac, and the
#                        changes not uploaded yet. Without it they stay
#   --prefix DIR         where install-local.sh put the app and `cua-local`
#                        (default $HOME); the state is always removed from $HOME
#
# It removes, after asking:
#   - this Mac's entry in the relay, in each environment Local is signed in to
#     (best effort: the machine would otherwise stay listed as offline), before
#     the sign-in goes
#   - Local's MCP server (`cua-local`) and skills (`*-local`) in Claude Code and
#     the other coding agents (`cua-local agents remove`, best effort), before
#     the CLI and ~/.cua-local, which records what Local wrote, go; the released
#     app's entries and `cua-driver` stay
#   - the Local helper login item (unregistered) and the Local host runner job
#   - the permissions macOS granted the Local bundle id (`tccutil reset All`,
#     run while the app is still installed: it cannot resolve an app that is
#     gone), unless --keep-permissions
#   - ~/Applications/Cua Spaces Local.app
#   - ~/.local/bin/cua-local
#   - ~/.cua-local (the Local sign-in, host and Spaces state) except the files
#     of Cua Volume Local in it (below), and ~/Library/Application Support/com.trycua.spaces.local
#   - what macOS keeps for the Local bundle id under ~/Library: its preferences,
#     caches, web view data, cookies and saved window state
#   - the same for the old Local bundle id (com.trycua.spaces.local, before the
#     rename to com.trycua.spaces.macos.local): an app with that id at the Local
#     path and its ~/Library files
#   - the Local Keychain items (ai.cua.session.local, ai.cua.session.local.staging)
#   - optionally lume-local (libs/lume/scripts/uninstall-local.sh)
# It keeps Cua Volume Local's files, unless --delete-volume-data is given: they
# are in ~/.cua-local/volume (and ~/.cua-local/envs/prod/volume when Local was
# opted in to production), with their version history and the changes not
# uploaded yet. ~/Cua Volume Local only shows them while Local runs: the
# daemon is stopped first, which saves what is pending and unmounts that
# folder. Installing Local again shows the same files. With --keep-permissions
# it also keeps the permissions macOS granted the app.
# It refuses, changing nothing, when the app at the Local path is not a
# Cua Spaces Local bundle.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/../../.." && pwd)"

# shellcheck source=_local-common.sh
# shellcheck source-path=SCRIPTDIR
. "$SCRIPT_DIR/_local-common.sh"

die() { err "$*"; exit 1; }

YES=0
PREFIX=""
WITH_LUME_LOCAL=0
KEEP_PERMISSIONS=0
DELETE_VOLUME=0

usage() { sed -n '/^# Removes Cua Spaces Local/,/^# Cua Spaces Local bundle\./p' "$0" | sed 's/^# \{0,1\}//'; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --yes|-y) YES=1 ;;
        --with-lume-local) WITH_LUME_LOCAL=1 ;;
        --keep-permissions) KEEP_PERMISSIONS=1 ;;
        --delete-volume-data) DELETE_VOLUME=1 ;;
        --prefix)
            [ "$#" -ge 2 ] || die "--prefix needs a directory"
            PREFIX="$2"
            shift
            ;;
        --prefix=*) PREFIX="${1#*=}" ;;
        --help|-h) usage; exit 0 ;;
        *) err "unknown option: $1 (see --help)"; exit 2 ;;
    esac
    shift
done

[ "$(uname -s)" = Darwin ] || die "Cua Spaces Local is a macOS app: run this on a Mac."
[ -n "${HOME:-}" ] && [ "$HOME" != / ] || die "HOME is not set to a user home."

if [ -z "$PREFIX" ]; then
    PREFIX="$HOME"
fi
case "$PREFIX" in
    /*) ;;
    *) die "--prefix must be an absolute path (got: $PREFIX)" ;;
esac
PREFIX="${PREFIX%/}"
# Resolved like install-local.sh does (`..`, symlinks), so what is removed is
# what was installed and never anything of the released Cua Spaces.
APP_PARENT="$(canonicalize_path "$PREFIX/Applications")" || die "cannot resolve $PREFIX/Applications (a symlink loop?)"
BIN_DIR="$(canonicalize_path "$PREFIX/.local/bin")" || die "cannot resolve $PREFIX/.local/bin (a symlink loop?)"
APP_DEST="$APP_PARENT/$LOCAL_APP_DIR_NAME"
CLI_LINK="$BIN_DIR/$LOCAL_CLI_NAME"
LOCAL_HOME="$HOME/$LOCAL_HOME_DIR_NAME"
LOCAL_APP_SUPPORT="$HOME/Library/Application Support/$LOCAL_APP_SUPPORT_DIR_NAME"
HOST_JOB_PLIST="$HOME/Library/LaunchAgents/$LOCAL_HOST_LABEL.plist"
LUME_UNINSTALL="$REPO_ROOT/libs/lume/scripts/uninstall-local.sh"
LOCAL_VOLUME_MOUNT="$HOME/$LOCAL_VOLUME_NAME"
GUI_DOMAIN="gui/$(id -u)"

# Every path this script removes has a Local name; these are the checks that
# keep a bad prefix or HOME from aiming it elsewhere.
[ "$(basename "$APP_DEST")" = "$LOCAL_APP_DIR_NAME" ] || die "internal error: app path $APP_DEST"
[ "$(basename "$CLI_LINK")" = "$LOCAL_CLI_NAME" ] || die "internal error: CLI path $CLI_LINK"
[ "$(basename "$LOCAL_HOME")" = "$LOCAL_HOME_DIR_NAME" ] || die "internal error: home $LOCAL_HOME"
reject_stable_overlap "app" "$APP_DEST" || exit 1
reject_stable_overlap "$LOCAL_CLI_NAME link" "$CLI_LINK" || exit 1

# Refuse before changing anything.
require_local_bundle_or_absent "$APP_DEST" || exit 1

# Is lume-local present, and may its uninstaller be called?
lume_local_present() {
    [ -e "$PREFIX/.local/bin/$LOCAL_LUME_BIN_NAME" ] || [ -L "$PREFIX/.local/bin/$LOCAL_LUME_BIN_NAME" ] \
        || [ -d "$HOME/$LOCAL_LUME_DIR_NAME" ]
}

confirm() {
    local reply
    printf '%s [y/N] ' "$1"
    read -r reply || reply=""
    case "$reply" in y|Y|yes|YES) return 0 ;; *) return 1 ;; esac
}

echo "This removes Cua Spaces Local. The released Cua Spaces, ~/.cua, ~/.local/bin/cua and ~/.lume are not touched."
echo "  helper login item:  $LOCAL_HELPER_LABEL"
echo "  app:                $APP_DEST"
echo "  CLI:                $CLI_LINK"
if [ "$DELETE_VOLUME" = 1 ]; then
    echo "  state:              $LOCAL_HOME and $LOCAL_APP_SUPPORT"
    echo "  volume:             DELETED FOR GOOD (--delete-volume-data): every file in $LOCAL_VOLUME_NAME kept on this Mac,"
    echo "                      its version history and the changes not uploaded yet"
else
    echo "  state:              $LOCAL_HOME (except the volume's files) and $LOCAL_APP_SUPPORT"
    echo "  volume:             kept, with its version history and the changes not uploaded yet"
fi
echo "  macOS leftovers:    the $LOCAL_BUNDLE_ID preferences, caches, web view data and window state in ~/Library"
echo "                      (and those of the old id $LOCAL_LEGACY_BUNDLE_ID, if any)"
if [ "$KEEP_PERMISSIONS" = 1 ]; then
    echo "  permissions:        kept (--keep-permissions)"
else
    echo "  permissions:        reset (Screen Recording, Accessibility and the rest for $LOCAL_BUNDLE_ID)"
fi
echo "  Keychain items:     ${LOCAL_KEYCHAIN_SERVICES[*]}"
echo "  relay:              this Mac's entry, if Local is signed in"
echo "  coding agents:      Local's MCP server ($LOCAL_CLI_NAME) and its *-local skills; the released app's entries stay"
if [ "$YES" != 1 ]; then
    confirm "Remove them?" || { log "cancelled, nothing was removed"; exit 0; }
fi

REMOVE_LUME=0
if [ "$WITH_LUME_LOCAL" = 1 ]; then
    REMOVE_LUME=1
elif [ "$YES" != 1 ] && lume_local_present; then
    confirm "Also remove $LOCAL_LUME_BIN_NAME and its VMs in ~/$LOCAL_LUME_DIR_NAME?" && REMOVE_LUME=1
fi

# --- This Mac's entry in the relay, and Local's entries in your coding agents --------

# The bundled Local CLI for one environment (staging, or prod for the opt-in),
# as Local and nothing else: every CUA_ variable of the caller's shell is
# dropped, so a stray CUA_HOME or CUA_API_KEY for the released Cua Spaces can
# neither aim it at that install nor hand its key to this one, and CUA_ENV is
# the one asked for. It gives up after 30 seconds (CUA_UNINSTALL_CLI_SECS
# changes that): the CLI runs in a process group of its own, and the whole group
# is stopped, so a program it started (`claude mcp remove`) cannot go on editing
# an agent's configuration after the uninstall has finished.
run_local_cli() {
    local cli="$1" env="$2" secs="${CUA_UNINSTALL_CLI_SECS:-30}" var
    shift 2
    (
        for var in $(compgen -e); do
            case "$var" in CUA_*) unset "$var" ;; esac
        done
        export CUA_CHANNEL=local CUA_ENV="$env" CUA_TELEMETRY=0
        exec /usr/bin/perl -e '
            my $secs = shift @ARGV;
            setpgrp(0, 0);
            my $pid = fork();
            exit 127 unless defined $pid;
            if (!$pid) { exec @ARGV or exit 127 }
            $SIG{ALRM} = sub {
                $SIG{TERM} = "IGNORE";
                kill "TERM", -$$;
                my $until = time + 2;
                while (time < $until && waitpid($pid, 1) == 0) { select(undef, undef, undef, 0.1) }
                kill "KILL", -$$;
                exit 124;
            };
            alarm $secs;
            waitpid($pid, 0);
            my $st = $?;
            exit($st & 127 ? 128 + ($st & 127) : $st >> 8);
        ' -- "$secs" "$cli" "$@"
    )
}

# Succeeds when every link in `dir` (down to `maxdepth` levels) resolves to a
# place of its own and not to anything of the released Cua Spaces, and so does
# every link inside the folders those links lead to (`levels` folders deep).
# `find -H` looks inside `dir` when `dir` itself is a link.
links_are_isolated() {
    local dir="$1" levels="$2" maxdepth="$3" entry resolved
    [ "$levels" -gt 0 ] || return 0
    while IFS= read -r entry; do
        resolved="$(canonicalize_path "$entry")" || return 1
        reject_stable_overlap "Local state" "$resolved" >/dev/null 2>&1 || return 1
        if [ -d "$resolved" ]; then
            links_are_isolated "$resolved" $((levels - 1)) 4 || return 1
        fi
    done < <(find -H "$dir" -maxdepth "$maxdepth" -type l 2>/dev/null)
}

# Whether a Local home may be handed to the Local CLI: it, the folders the CLI
# reads and removes in it, and every link in them, however indirect, resolve to
# places of their own and not to anything of the released Cua Spaces (a link such
# as ~/.cua-local -> ~/.cua, or ~/.cua-local/host/config.json ->
# ~/.cua/host/config.json, or a host folder elsewhere that holds such a link,
# would make the CLI unregister and delete Stable's host or its Spaces).
local_home_is_isolated() {
    local home="$1" sub resolved
    for sub in "" /host /helper /agent-setup.json; do
        resolved="$(canonicalize_path "$home$sub")" || return 1
        reject_stable_overlap "Local state" "$resolved" >/dev/null 2>&1 || return 1
    done
    links_are_isolated "$home" 3 1 || return 1
    links_are_isolated "$home/host" 3 4 || return 1
    links_are_isolated "$home/helper" 3 4 || return 1
    # The helper's spec is shared by every environment: it lives in the Local
    # home itself, and `host remove` deletes it whichever environment it runs for.
    resolved="$(canonicalize_path "$LOCAL_HOME/helper")" || return 1
    reject_stable_overlap "Local state" "$resolved" >/dev/null 2>&1 || return 1
    links_are_isolated "$LOCAL_HOME/helper" 3 4 || return 1
}

# Takes this Mac off the relay, while the sign-in and the host's machine token
# still exist: they are what proves it may. Best effort. Not signed in (or no
# app left to ask): there is nothing to unregister, so it says nothing.
take_off_relay() {
    local cli="$1" env="$2"
    run_local_cli "$cli" "$env" auth status >/dev/null 2>&1 || return 0
    log "taking this Mac off the $env relay"
    if ! run_local_cli "$cli" "$env" host remove --force --uninstalling >/dev/null 2>&1; then
        warn "could not take this Mac off the $env relay (offline?): it may stay listed, offline, in your computers until you remove it there."
    fi
}

# Takes Local's MCP server (`cua-local`) and skills (`*-local`) out of Claude
# Code and the other coding agents, while the home that records what Local
# wrote is still there: without it they would point at a deleted binary.
# `agents remove` undoes only what this home's record says Local wrote, so the
# released Cua Spaces' `cua` entry and skills, and `cua-driver`, stay. Best
# effort, with the same limit as the relay call; it needs no sign-in.
remove_agent_entries() {
    local cli="$1" env="$2"
    log "removing Local's MCP server and skills from your coding agents"
    if ! run_local_cli "$cli" "$env" agents remove --yes >/dev/null 2>&1; then
        warn "could not remove Local's entries from your coding agents ($env): the $LOCAL_CLI_NAME MCP server and the *-local skills may still be listed there; remove them by hand."
    fi
}

# For each environment Local has state for (staging, and prod when Local was
# opted in to it): off the relay, then out of the coding agents. Nothing is
# asked of the Local CLI when it is missing (a half-removed install) or when the
# home leads into the released Cua Spaces' folders; the others are left in
# ISOLATED_ENVS for stop_local_daemons (the check takes seconds).
ISOLATED_ENVS=()
unregister_local() {
    local cli="$APP_DEST/Contents/MacOS/cua" env home
    [ -f "$cli" ] && [ -x "$cli" ] && [ ! -L "$cli" ] || return 0
    for env in staging prod; do
        case "$env" in
            staging) home="$LOCAL_HOME" ;;
            *) home="$LOCAL_HOME/envs/prod" ;;
        esac
        [ -d "$home" ] || continue
        if ! local_home_is_isolated "$home"; then
            warn "not taking this Mac off the $env relay or removing its coding agent entries: $home leads into the released Cua Spaces' folders."
            continue
        fi
        ISOLATED_ENVS+=("$env")
        take_off_relay "$cli" "$env"
        remove_agent_entries "$cli" "$env"
    done
}
unregister_local

# --- Cua Volume Local ---------------------------------------------------------------

# Stops the daemon of each environment in ISOLATED_ENVS. A stopping daemon
# saves the volume's pending writes and unmounts it. Stopping the app stopped
# its own daemon already; this one also reaches a daemon started from a
# terminal. "No daemon is running" is a success here.
stop_local_daemons() {
    local cli="$APP_DEST/Contents/MacOS/cua" env out
    for env in ${ISOLATED_ENVS[@]+"${ISOLATED_ENVS[@]}"}; do
        # A daemon takes up to 30 seconds to wind down.
        out="$(CUA_UNINSTALL_CLI_SECS="${CUA_UNINSTALL_CLI_SECS:-60}" run_local_cli "$cli" "$env" daemon stop 2>&1)" && continue
        case "$out" in
            *"no cua daemon is running"*) ;;
            *) warn "could not confirm that Local's $env daemon stopped; changes not uploaded yet stay in the volume's folder." ;;
        esac
    done
}

# Succeeds when Cua Volume Local is mounted at its folder: an NFS mount served
# from this Mac, nothing else. Reads the mount table only, so a mount whose
# daemon is gone cannot block it. Fails closed (returns 0, mounted) if `mount`
# cannot be read so --delete-volume-data never deletes under an unknown state.
local_volume_mounted() {
    local parent table
    parent="$(canonicalize_path "$HOME")" || return 0
    table="$(mount 2>/dev/null)" || return 0
    printf '%s\n' "$table" | grep -F "127.0.0.1:/ on $parent/$LOCAL_VOLUME_NAME (nfs" >/dev/null
}

# Unmounts a volume its daemon left mounted (it crashed, or was stopped the
# hard way), and removes the empty folder it was mounted on, as the daemon does.
unmount_local_volume() {
    if local_volume_mounted; then
        log "unmounting $LOCAL_VOLUME_MOUNT"
        # Without its server a plain unmount can wait forever: 20 seconds, then force.
        /usr/bin/perl -e 'alarm shift @ARGV; exec @ARGV or exit 127' 20 umount "$LOCAL_VOLUME_MOUNT" >/dev/null 2>&1 \
            || umount -f "$LOCAL_VOLUME_MOUNT" >/dev/null 2>&1 || true
        if local_volume_mounted; then
            warn "$LOCAL_VOLUME_MOUNT is still mounted; restart this Mac to unmount it."
            return 0
        fi
    fi
    if [ -d "$LOCAL_VOLUME_MOUNT" ] && [ ! -L "$LOCAL_VOLUME_MOUNT" ]; then
        rmdir "$LOCAL_VOLUME_MOUNT" 2>/dev/null || true
    fi
}

# --- The helper login item and the host runner ------------------------------------

# Only this bundle's own code may unregister its login item, so ask the app
# (the same call the host setup makes). Without the app, stop the job. An app
# with the old Local id at this path is handled the same way.
if is_legacy_local_bundle "$APP_DEST"; then
    log "found the old ${LOCAL_APP_DIR_NAME%.app} (bundle id $LOCAL_LEGACY_BUNDLE_ID); removing it too"
fi
if [ -x "$APP_DEST/Contents/MacOS/CuaSpacesMac" ]; then
    log "unregistering the helper login item"
fi
# Cua Driver's login item (CUA-3638), while the app is still here to remove
# it: left registered, its supervisor keeps running and writes ~/.cua-local
# again after the uninstall. The app is stopped first, so it can't register
# the item again meanwhile; then the job is stopped in case it could not.
# An app from before the driver item has no --driver-helper (it would open
# its window instead), so it is asked only when it ships the item.
quit_local_app "$APP_DEST"
if [ -x "$APP_DEST/Contents/MacOS/CuaSpacesMac" ] \
    && [ -f "$APP_DEST/Contents/Library/LaunchAgents/$LOCAL_DRIVER_LABEL.plist" ]; then
    # Gone only when the app says so; a status it couldn't read counts as still there.
    CUA_CHANNEL=local "$APP_DEST/Contents/MacOS/CuaSpacesMac" --driver-helper unregister >/dev/null 2>&1 \
        || CUA_CHANNEL=local "$APP_DEST/Contents/MacOS/CuaSpacesMac" --driver-helper status 2>/dev/null \
            | grep -Eq '"status":"(not-registered|not-found)"' \
        || warn "the app could not unregister Cua Driver's login item; remove $LOCAL_APP_DIR_NAME from System Settings > Login Items if it stays."
fi
retire_local_app "$APP_DEST"
launchctl bootout "gui/$(id -u)/$LOCAL_DRIVER_LABEL" >/dev/null 2>&1 || true
# The volume, now that nothing can start the daemon again and while the CLI
# that stops it is still here.
stop_local_daemons
unmount_local_volume
# Permissions next, while the app is still installed: tccutil resolves the
# bundle id through the app and fails once it is gone.
if [ "$KEEP_PERMISSIONS" != 1 ]; then
    if [ -d "$APP_DEST" ] && [ -f "$APP_DEST/Contents/Info.plist" ]; then
        reset_local_permissions "$APP_DEST" "$(bundle_id_of "$APP_DEST")"
    else
        log "no app is installed, so macOS cannot reset its permissions: install Local again and rerun this to clear them"
    fi
fi
# The plain runner (`cua host setup` without the app) has its own Local label.
launchctl bootout "$GUI_DOMAIN/$LOCAL_HOST_LABEL" >/dev/null 2>&1 || true
if [ -f "$HOST_JOB_PLIST" ]; then
    rm -f "$HOST_JOB_PLIST"
    log "removed $HOST_JOB_PLIST"
fi

# --- The app and the CLI ---------------------------------------------------------------

if [ -d "$APP_DEST" ]; then
    if [ -x "$LSREGISTER" ]; then
        "$LSREGISTER" -u "$APP_DEST" >/dev/null 2>&1 || true
    fi
    rm -rf "$APP_DEST"
    log "removed $APP_DEST"
fi
# A backup left by an interrupted install of the Local app.
for backup in "$APP_DEST".install-backup.*; do
    [ -d "$backup" ] || continue
    rm -rf "$backup"
    log "removed $backup"
done

# `cua-local` is the Local CLI by name: the install links it into the bundle,
# the app's first run may copy it. Either way the name is Local's.
if [ -d "$CLI_LINK" ] && [ ! -L "$CLI_LINK" ]; then
    warn "$CLI_LINK is a directory; leaving it"
elif [ -e "$CLI_LINK" ] || [ -L "$CLI_LINK" ]; then
    rm -f "$CLI_LINK"
    log "removed $CLI_LINK"
fi

# --- State -------------------------------------------------------------------------------

# The volume's folders that were kept, for the closing lines.
KEPT_VOLUMES=()

# Removes everything in the cua home `home` except the volume's state, and
# `home` itself once it is empty. The homes of other environments (envs/<env>)
# are cleaned the same way. Links are removed, never followed.
remove_local_home() {
    local home="$1" entry name state
    while IFS= read -r -d '' entry; do
        name="${entry##*/}"
        for state in "${LOCAL_VOLUME_STATE_NAMES[@]}"; do
            [ "$name" = "$state" ] || continue
            if [ "$DELETE_VOLUME" = 1 ]; then
                rm -rf -- "$entry"
                log "deleted the volume's files in $entry"
            elif [ -L "$entry" ] || ! rmdir "$entry" 2>/dev/null; then
                KEPT_VOLUMES+=("$entry")
            fi
            continue 2
        done
        if [ "$name" = envs ] && [ -d "$entry" ] && [ ! -L "$entry" ]; then
            remove_local_envs "$entry"
        else
            rm -rf -- "$entry"
        fi
    done < <(find "$home" -mindepth 1 -maxdepth 1 -print0)
    rmdir "$home" 2>/dev/null || true
}

remove_local_envs() {
    local envs="$1" entry
    while IFS= read -r -d '' entry; do
        if [ -d "$entry" ] && [ ! -L "$entry" ]; then
            remove_local_home "$entry"
        else
            rm -f -- "$entry"
        fi
    done < <(find "$envs" -mindepth 1 -maxdepth 1 -print0)
    rmdir "$envs" 2>/dev/null || true
}

if [ "$DELETE_VOLUME" = 1 ] && local_volume_mounted; then
    warn "keeping the volume's files although --delete-volume-data was given: the volume is still mounted. Rerun this after a restart."
    DELETE_VOLUME=0
fi
if [ -L "$LOCAL_HOME" ]; then
    LOCAL_HOME_TARGET="$(readlink "$LOCAL_HOME")"
    rm -f "$LOCAL_HOME"
    log "removed $LOCAL_HOME, a link; $LOCAL_HOME_TARGET, where it led, was left as it is"
elif [ -d "$LOCAL_HOME" ]; then
    remove_local_home "$LOCAL_HOME"
    if [ -e "$LOCAL_HOME" ]; then
        log "removed what was in $LOCAL_HOME, except the volume's files"
    else
        log "removed $LOCAL_HOME"
    fi
fi
if [ -d "$LOCAL_APP_SUPPORT" ]; then
    rm -rf "$LOCAL_APP_SUPPORT"
    log "removed $LOCAL_APP_SUPPORT"
fi

# What macOS keeps for the Local bundle id (every name carries it; Stable's
# folders have its own id and are never listed). The app is stopped above, so
# it cannot write them back.
while IFS= read -r leaf; do
    case "$leaf" in
        *"$LOCAL_BUNDLE_ID"*) ;;
        *) die "internal error: $leaf is not a Local path" ;;
    esac
    leftover="$HOME/Library/$leaf"
    if [ -e "$leftover" ] || [ -L "$leftover" ]; then
        rm -rf "$leftover"
        log "removed $leftover"
    fi
done < <(library_leaves "$LOCAL_BUNDLE_ID")

# The old Local bundle id's leftovers, from before the rename: the same kinds
# of files under the old id (none is a name of the current id or Stable's).
while IFS= read -r leftover; do
    [ -n "$leftover" ] || continue
    log "removed $leftover"
done < <(remove_legacy_local_data)

# The Keychain tool deletes one item per call and has no wildcard: repeat per
# service (one item per account) until none is left. Local services only.
if command -v security >/dev/null 2>&1; then
    for service in "${LOCAL_KEYCHAIN_SERVICES[@]}"; do
        removed=0
        while [ "$removed" -lt 50 ] && security delete-generic-password -s "$service" >/dev/null 2>&1; do
            removed=$((removed + 1))
        done
        [ "$removed" = 0 ] || log "removed $removed Keychain item(s) of $service"
    done
fi

# --- lume-local ----------------------------------------------------------------------------

if [ "$REMOVE_LUME" = 1 ]; then
    if [ ! -f "$LUME_UNINSTALL" ]; then
        warn "lume-local was not removed: this checkout has no libs/lume/scripts/uninstall-local.sh."
    elif ! grep -q "$LOCAL_LUME_BIN_NAME" "$LUME_UNINSTALL"; then
        warn "$LOCAL_LUME_BIN_NAME was not removed: $LUME_UNINSTALL does not know it."
    else
        log "removing lume-local"
        lume_args=()
        # Not asking twice: it was confirmed above.
        if grep -q -- '--yes' "$LUME_UNINSTALL"; then
            lume_args+=(--yes)
        elif grep -q -- '--force' "$LUME_UNINSTALL"; then
            lume_args+=(--force)
        fi
        /bin/bash "$LUME_UNINSTALL" ${lume_args[@]+"${lume_args[@]}"}
    fi
fi

echo ""
ok "Cua Spaces Local was removed; the released Cua Spaces was left untouched."
for kept in ${KEPT_VOLUMES[@]+"${KEPT_VOLUMES[@]}"}; do
    echo "Kept: $kept ($LOCAL_VOLUME_NAME's files, their version history and the changes not uploaded yet)."
done
if local_volume_mounted || [ -L "$LOCAL_VOLUME_MOUNT" ] || [ -e "$LOCAL_VOLUME_MOUNT" ]; then
    echo "Kept: $LOCAL_VOLUME_MOUNT"
fi
if [ "${#KEPT_VOLUMES[@]}" -gt 0 ]; then
    echo "Install Cua Spaces Local again to open those files in ~/$LOCAL_VOLUME_NAME, or rerun this with --delete-volume-data to delete them for good."
fi
if [ "$KEEP_PERMISSIONS" = 1 ]; then
    echo "Kept: the permissions macOS granted $LOCAL_BUNDLE_ID."
fi
