#!/usr/bin/env bash
set -Eeuo pipefail

export PATH="/usr/local/bin:$PATH"
# The base image sets no device; this is the one its scripts then use.
export EMULATOR_DEVICE="${EMULATOR_DEVICE:-Nexus 5}"

info () { printf "%b%s%b" "\E[1;34m❯ \E[1;36m" "${1:-}" "\E[0m\n"; }
error () { printf "%b%s%b" "\E[1;31m❯ " "ERROR: ${1:-}" "\E[0m\n" >&2; }
warn () { printf "%b%s%b" "\E[1;31m❯ " "Warning: ${1:-}" "\E[0m\n" >&2; }

# Restart the ADB server
info "Starting ADB server..."
adb kill-server 2>/dev/null || true
adb start-server

# Start the original docker-android entrypoint in background
# This handles emulator startup, VNC, noVNC, etc.
info "Starting \"${EMULATOR_DEVICE}\" emulator..."
/home/androidusr/docker-android/mixins/scripts/run.sh &
EMULATOR_PID=$!

cleanup () {
    info "Received signal, shutting down gracefully..."
    kill -TERM "$EMULATOR_PID" 2>/dev/null || true
    wait "$EMULATOR_PID" || true
    exit 0
}
trap cleanup SIGTERM SIGINT SIGHUP SIGQUIT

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
    emulator_found=$(timeout -k 5 10 adb devices 2>/dev/null | grep -c "emulator" 2>/dev/null || echo "0")
    # Strip whitespace and ensure it's a valid integer
    emulator_found=$(echo "$emulator_found" | tr -d '\n\r' | tr -d ' ')
    # Default to 0 if empty or not a number
    if ! [[ "$emulator_found" =~ ^[0-9]+$ ]]; then
        emulator_found=0
    fi
    if [ "$emulator_found" -gt 0 ]; then
        # Check if boot is complete
        boot_completed=$(timeout -k 5 10 adb shell getprop sys.boot_completed 2>&1 | tr -d '\r\n' | grep -o "1" || echo "0")
        if [ "$boot_completed" = "1" ]; then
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
    sleep 2
    counter=$SECONDS
done

if [ "$counter" -ge "$timeout" ]; then
    error "✗ Emulator \"${EMULATOR_DEVICE}\" failed to start within $timeout seconds"
    info "ADB devices:"
    timeout -k 5 10 adb devices || true
    info "Emulator processes:"
    ps aux | grep qemu || echo "No qemu processes found"
    exit 1
fi

sleep 5

# Read the whole list first: grep -q would end the pipe early and fail it.
packages=$(timeout -k 5 60 adb shell pm list packages) || packages=""
if [[ "$packages" == *com.example.cua.wallpaper* ]]; then
    info "✓ Wallpaper Manager already installed"
else
    info "Installing wallpaper-manager.apk..."
    # In the background, because bash runs traps during `wait` but not during a command
    timeout -k 5 120 adb install -r /opt/apks/wallpaper-manager.apk &
    if wait $!; then
        info "✓ Wallpaper Manager installed successfully"
    else
        warn "✗ Failed to install Wallpaper Manager APK"
    fi
fi

# No in-guest daemon on Android (cua-spacesd does not target Android yet):
# clients drive the emulator over ADB. Keep the container alive with the
# emulator's own supervisor.
info "Emulator ready; control it over ADB."
wait "$EMULATOR_PID"
