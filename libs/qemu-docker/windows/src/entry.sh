#!/bin/bash

cleanup() {
  echo "Received signal, shutting down gracefully..."
  if [ -n "$VM_PID" ]; then
    kill -TERM "$VM_PID" 2>/dev/null
    wait "$VM_PID" 2>/dev/null
  fi
  exit 0
}

# Run a command that can take long. bash runs traps only between foreground
# commands or during `wait`, so without this `docker stop` would kill the
# container before cleanup could reach the VM.
interruptible() {
  "$@" &
  wait $!
}

# Install trap for signals
trap cleanup SIGTERM SIGINT SIGHUP SIGQUIT

# Create windows.boot file if it doesn't exist (required for proper boot)
if [ -d "/storage" -a ! -f "/storage/windows.boot" ]; then
  echo "Creating windows.boot file in /storage..."
  touch /storage/windows.boot
fi

# Generate install_config.json from Docker environment variable
# This allows the INSTALL_WINARENA_APPS env var to be passed to the Windows guest
if [ "$INSTALL_WINARENA_APPS" = "true" ]; then
  echo "Creating install_config.json with INSTALL_WINARENA_APPS=true..."
  echo '{"INSTALL_WINARENA_APPS": true}' > /oem/install_config.json
else
  echo "Creating install_config.json with INSTALL_WINARENA_APPS=false..."
  echo '{"INSTALL_WINARENA_APPS": false}' > /oem/install_config.json
fi

# Directory of QEMU's control socket (see ARGUMENTS in the Dockerfile)
install -d -m 0700 /run/cua-qmp || exit 1

# Start the VM in the background
echo "Starting Windows VM..."
/usr/bin/tini -s /run/entry.sh &
VM_PID=$!
echo "Live stream accessible at localhost:8006"

echo "Waiting for Windows to boot and cua-spacesd to start..."

VM_IP=""
while true; do
  if ! kill -0 "$VM_PID" 2>/dev/null; then
    wait "$VM_PID"
    status=$?
    echo "The VM exited (status $status) before cua-spacesd was ready." >&2
    exit "$((status ? status : 1))"
  fi

  # Wait from VM and get the IP
  if [ -z "$VM_IP" ]; then
    VM_IP=$(ps aux | grep dnsmasq | grep -oP '(?<=--dhcp-range=)[0-9.]+' | head -1)
    if [ -n "$VM_IP" ]; then
      echo "Detected VM IP: $VM_IP"
    else
      echo "Waiting for VM to start..."
      interruptible sleep 5
      continue
    fi
  fi

  # Ready once cua-spacesd answers HTTP on its port (any status, e.g. 401
  # without a token, means the daemon is up). Asked directly: a proxy answers
  # for a VM that is still down.
  if interruptible curl --noproxy '*' --connect-timeout 5 --max-time 10 --silent --output /dev/null "http://$VM_IP:${CUA_ENV_PORT:-3211}/health"; then
    break
  fi

  echo "Waiting for cua-spacesd to be ready. This might take a while..."
  interruptible sleep 5
done

echo "VM is up and running, and cua-spacesd is ready!"

echo "cua-spacesd accessible at localhost:${CUA_ENV_PORT:-3211} (token: C:\\ProgramData\\cua\\env-token in the VM)"

# Detect initial setup by presence of custom ISO
CUSTOM_ISO=$(find / -maxdepth 1 -type f -iname "*.iso" -print -quit 2>/dev/null || true)
if [ -n "$CUSTOM_ISO" ]; then
  echo "Preparation complete. Shutting down gracefully..."
  cleanup
fi

# The container lives as long as the VM.
echo "Container running. Press Ctrl+C to stop."
wait "$VM_PID"
status=$?
echo "The VM exited (status $status)."
exit "$status"
