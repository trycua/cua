#!/bin/bash
# OEM Installation Entry Point for Linux
# This script is called by the OEM systemd service on first boot

set -euo pipefail

SCRIPT_DIR="/opt/oem"
LOG_FILE="$SCRIPT_DIR/setup.log"

log() {
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] $1" | tee -a "$LOG_FILE"
}

log "=== Starting OEM Setup ==="

# Run main setup script
if [ -f "$SCRIPT_DIR/setup.sh" ]; then
    log "Running setup.sh..."
    status=0
    bash "$SCRIPT_DIR/setup.sh" 2>&1 | tee -a "$LOG_FILE" || status=$?
    if [ "$status" -ne 0 ]; then
        log "ERROR: setup.sh failed with exit code: $status"
        exit "$status"
    fi
    log "setup.sh completed"
else
    log "ERROR: setup.sh not found at $SCRIPT_DIR/setup.sh"
    exit 1
fi

log "=== OEM Setup Completed ==="
