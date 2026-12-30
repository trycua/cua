#!/usr/bin/env bash
set -Eeuo pipefail

export PATH="/usr/local/bin:$PATH"
# The base image sets no device; this is the one its scripts then use.
export EMULATOR_DEVICE="${EMULATOR_DEVICE:-Nexus 5}"

info() { printf "%b%s%b" "\E[1;34m❯ \E[1;36m" "${1:-}" "\E[0m\n"; }
error() { printf "%b%s%b" "\E[1;31m❯ " "ERROR: ${1:-}" "\E[0m\n" >&2; }
warn() { printf "%b%s%b" "\E[1;31m❯ " "Warning: ${1:-}" "\E[0m\n" >&2; }

EMULATOR_PID=""
cleanup() {
    info "Received signal, shutting down gracefully..."
    if [ -n "$EMULATOR_PID" ]; then
        kill -TERM "$EMULATOR_PID" 2>/dev/null || true
        wait "$EMULATOR_PID" || true
    fi
    exit 0
}
trap cleanup SIGTERM SIGINT SIGHUP SIGQUIT

# Run a command that can take long. bash runs traps only between foreground
# commands or during `wait`, so without this `docker stop` would kill the
# container before cleanup could reach the emulator.
interruptible() {
    "$@" &
    wait $!
}

# What adb printed. A command substitution would keep the traps waiting too.
ADB_OUTPUT=$(mktemp)

# Restart the ADB server
info "Starting ADB server..."
interruptible timeout -k 5 30 adb kill-server 2>/dev/null || true
interruptible timeout -k 5 60 adb start-server

# Start the original docker-android entrypoint in background
# This handles emulator startup, VNC, noVNC, etc.
info "Starting \"${EMULATOR_DEVICE}\" emulator..."
/home/androidusr/docker-android/mixins/scripts/run.sh &
EMULATOR_PID=$!

# Wait for ADB device to appear and boot to complete
# adb can hang on a device that is still booting, so every call has a limit
info "Waiting for emulator to be ready..."
SECONDS=0
counter=0
next_report=0
timeout=600
while [ "$counter" -lt "$timeout" ]; do
    if ! kill -0 "$EMULATOR_PID" 2>/dev/null; then
        status=0
        wait "$EMULATOR_PID" || status=$?
        error "The emulator exited (status $status) before it was ready"
        exit "$((status ? status : 1))"
    fi

    # Check if emulator device is listed
    if interruptible timeout -k 5 10 adb devices >"$ADB_OUTPUT" 2>/dev/null &&
        grep -q "emulator" "$ADB_OUTPUT"; then
        # Check if boot is complete
        if interruptible timeout -k 5 10 adb shell getprop sys.boot_completed >"$ADB_OUTPUT" 2>/dev/null &&
            [ "$(tr -d '\r\n' <"$ADB_OUTPUT")" = "1" ]; then
            info "✓ Emulator \"${EMULATOR_DEVICE}\" is ready!"
            break
        else
            # Show what we're waiting for
            if [ "$counter" -ge "$next_report" ]; then
                next_report=$((counter + 20))
                info "  Emulator detected, waiting for boot to complete... ($counter/$timeout seconds)"
            fi
        fi
    else
        # Show that we're still waiting for device
        if [ "$counter" -ge "$next_report" ]; then
            next_report=$((counter + 20))
            info "  Waiting for emulator device... ($counter/$timeout seconds)"
        fi
    fi
    interruptible sleep 2
    counter=$SECONDS
done

if [ "$counter" -ge "$timeout" ]; then
    error "✗ Emulator \"${EMULATOR_DEVICE}\" failed to start within $timeout seconds"
    info "ADB devices:"
    interruptible timeout -k 5 10 adb devices || true
    info "Emulator processes:"
    ps aux | grep qemu || echo "No qemu processes found"
    exit 1
fi

interruptible sleep 5

# Read the whole list first: grep -q would end the pipe early and fail it.
if interruptible timeout -k 5 60 adb shell pm list packages >"$ADB_OUTPUT" &&
    grep -q "com.example.cua.wallpaper" "$ADB_OUTPUT"; then
    info "✓ Wallpaper Manager already installed"
else
    info "Installing wallpaper-manager.apk..."
    if interruptible timeout -k 5 120 adb install -r /opt/apks/wallpaper-manager.apk; then
        info "✓ Wallpaper Manager installed successfully"
    else
        warn "✗ Failed to install Wallpaper Manager APK"
    fi
fi
# Without this the app cannot open the image it is asked to set.
interruptible timeout -k 5 60 adb shell pm grant com.example.cua.wallpaper \
    android.permission.READ_EXTERNAL_STORAGE ||
    warn "✗ Wallpaper Manager may not read images"

# No in-guest daemon on Android (cua-spacesd does not target Android yet):
# clients drive the emulator over ADB. Keep the container alive with the
# emulator's own supervisor.
info "Emulator ready; control it over ADB."
wait "$EMULATOR_PID"
