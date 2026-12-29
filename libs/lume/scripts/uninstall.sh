#!/bin/bash
set -e

# Lume Uninstaller
# This script removes Lume from your system
# Usage: /bin/bash -c "$(curl -fsSL https://cua.ai/lume/uninstall.sh)"

# Define colors for output
BOLD=$(tput bold 2>/dev/null || echo "")
NORMAL=$(tput sgr0 2>/dev/null || echo "")
RED=$(tput setaf 1 2>/dev/null || echo "")
GREEN=$(tput setaf 2 2>/dev/null || echo "")
YELLOW=$(tput setaf 3 2>/dev/null || echo "")
BLUE=$(tput setaf 4 2>/dev/null || echo "")

# Default options
PURGE_DATA=false
FORCE=false

# Parse command line arguments
while [ "$#" -gt 0 ]; do
  case "$1" in
    --purge)
      PURGE_DATA=true
      ;;
    --force|-f)
      FORCE=true
      ;;
    --help|-h)
      echo "${BOLD}${BLUE}Lume Uninstaller${NORMAL}"
      echo "Usage: $0 [OPTIONS]"
      echo ""
      echo "Options:"
      echo "  --purge     Also remove all Lume data, telemetry identity, and config"
      echo "  --force     Skip confirmation prompts"
      echo "  --help      Display this help message"
      echo ""
      echo "Examples:"
      echo "  $0                # Uninstall Lume, keep data"
      echo "  $0 --purge        # Uninstall Lume and remove all data"
      echo "  $0 --purge --force  # Uninstall without prompts"
      exit 0
      ;;
    *)
      echo "${RED}Unknown option: $1${NORMAL}"
      echo "Use --help for usage information"
      exit 1
      ;;
  esac
  shift
done

echo "${BOLD}${BLUE}"
echo "  ⠀⣀⣀⡀⠀⠀⠀⠀⢀⣀⣀⣀⡀⠘⠋⢉⠙⣷⠀⠀ ⠀"
echo " ⠀⠀⢀⣴⣿⡿⠋⣉⠁⣠⣾⣿⣿⣿⣿⡿⠿⣦⡈⠀⣿⡇⠃⠀"
echo " ⠀⠀⠀⣽⣿⣧⠀⠃⢰⣿⣿⡏⠙⣿⠿⢧⣀⣼⣷⠀⡿⠃⠀⠀"
echo " ⠀⠀⠀⠉⣿⣿⣦⠀⢿⣿⣿⣷⣾⡏⠀⠀⢹⣿⣿⠀⠀⠀⠀⠀⠀"
echo " ⠀⠀⠀⠀⠀⠉⠛⠁⠈⠿⣿⣿⣿⣷⣄⣠⡼⠟⠁${NORMAL}${BOLD}  Lume Uninstaller${NORMAL}"
echo "${BLUE}           macOS VM CLI and server${NORMAL}"
echo ""

# The VMs in the storage folder $1 that some process still uses. Lume keeps a
# VM's lock file open while it runs, and macOS keeps its disk open, so this also
# finds VMs that `lume ls` would miss.
vms_in_use() {
  local dir file
  for dir in "$1"/*/; do
    for file in .run.lock config.json disk.img; do
      if [ -f "$dir$file" ] && [ -n "$(/usr/sbin/lsof -t -- "$dir$file" 2>/dev/null)" ]; then
        basename "$dir"
        break
      fi
    done
  done
}

# stop_vms LUME STORAGE: stops the VMs in STORAGE with the command LUME, if there
# is one. Fails when one still runs: deleting its files would destroy the disk
# under it.
stop_vms() {
  local vm left tries=0
  if [ ! -x /usr/sbin/lsof ]; then
    echo "${RED}Error: /usr/sbin/lsof is missing, so running VMs cannot be found.${NORMAL}" >&2
    return 1
  fi
  left="$(vms_in_use "$2")"
  if [ -n "$left" ] && [ -n "$1" ] && [ -x "$1" ]; then
    while IFS= read -r vm; do
      echo "  Stopping VM $vm..."
      "$1" stop "$vm" --storage "$2" </dev/null || true
    done <<< "$left"
  fi
  # A VM that was just stopped takes a moment to close its files.
  while left="$(vms_in_use "$2")"; [ -n "$left" ] && [ "$tries" -lt 10 ]; do
    tries=$((tries + 1))
    sleep 1
  done
  [ -z "$left" ] && return 0
  echo "${RED}Error: still running in $2: $(echo "$left" | tr '\n' ' ')${NORMAL}" >&2
  echo "Its VMs and the command were kept. Stop the VMs, then run this again." >&2
  return 1
}

# Confirmation prompt
if [ "$FORCE" = false ]; then
  echo "This will uninstall Lume from your system."
  if [ "$PURGE_DATA" = true ]; then
    echo "${YELLOW}WARNING: --purge flag detected. This will also delete:${NORMAL}"
    echo "  - All VMs and the pseudonymous telemetry identity in ~/.lume/"
    echo "  - Configuration in ~/.config/lume/"
    echo "  - Cached images"
  fi
  echo ""
  read -p "Are you sure you want to continue? [y/N] " -n 1 -r
  echo ""
  if [[ ! $REPLY =~ ^[Yy]$ ]]; then
    echo "Uninstall cancelled."
    exit 0
  fi
fi

echo ""
echo "${BOLD}Stopping Lume services...${NORMAL}"

# Stop and remove LaunchAgent for daemon
DAEMON_PLIST="$HOME/Library/LaunchAgents/com.trycua.lume_daemon.plist"
if [ -f "$DAEMON_PLIST" ]; then
  echo "  Unloading lume daemon..."
  launchctl unload "$DAEMON_PLIST" 2>/dev/null || true
  rm -f "$DAEMON_PLIST"
  echo "  ${GREEN}Removed daemon LaunchAgent${NORMAL}"
else
  echo "  Daemon LaunchAgent not found (skipped)"
fi

# Stop and remove LaunchAgent for updater
UPDATER_PLIST="$HOME/Library/LaunchAgents/com.trycua.lume_updater.plist"
if [ -f "$UPDATER_PLIST" ]; then
  echo "  Unloading lume updater..."
  launchctl unload "$UPDATER_PLIST" 2>/dev/null || true
  rm -f "$UPDATER_PLIST"
  echo "  ${GREEN}Removed updater LaunchAgent${NORMAL}"
else
  echo "  Updater LaunchAgent not found (skipped)"
fi

# Remove cron job for auto-updater
if crontab -l 2>/dev/null | grep -q "lume-update"; then
  echo "  Removing cron job..."
  crontab -l 2>/dev/null | grep -v "lume-update" | crontab - 2>/dev/null || true
  echo "  ${GREEN}Removed auto-updater cron job${NORMAL}"
else
  echo "  Auto-updater cron job not found (skipped)"
fi

# Find the lume binary
LUME_BIN=$(command -v lume 2>/dev/null || echo "")
if [ -z "$LUME_BIN" ]; then
  # Check common locations
  for loc in "$HOME/.local/bin/lume" "/usr/local/bin/lume" "/opt/lume/lume"; do
    if [ -f "$loc" ]; then
      LUME_BIN="$loc"
      break
    fi
  done
fi

# Stop the VMs while the command that stops them is still there.
if [ "$PURGE_DATA" = true ] && [ -d "$HOME/.lume" ]; then
  stop_vms "$LUME_BIN" "$HOME/.lume" || exit 1
fi

echo ""
echo "${BOLD}Removing Lume binaries...${NORMAL}"

if [ -n "$LUME_BIN" ] && [ -f "$LUME_BIN" ]; then
  INSTALL_DIR=$(dirname "$LUME_BIN")
  rm -f "$LUME_BIN"
  echo "  ${GREEN}Removed $LUME_BIN${NORMAL}"

  # Remove updater script if in same directory
  if [ -f "$INSTALL_DIR/lume-update" ]; then
    rm -f "$INSTALL_DIR/lume-update"
    echo "  ${GREEN}Removed $INSTALL_DIR/lume-update${NORMAL}"
  fi

  # Remove legacy wrapper script if exists
  if [ -f "$INSTALL_DIR/lume-daemon" ]; then
    rm -f "$INSTALL_DIR/lume-daemon"
    echo "  ${GREEN}Removed $INSTALL_DIR/lume-daemon${NORMAL}"
  fi

  # Remove legacy resource bundle if exists
  if [ -d "$INSTALL_DIR/lume_lume.bundle" ]; then
    rm -rf "$INSTALL_DIR/lume_lume.bundle"
    echo "  ${GREEN}Removed $INSTALL_DIR/lume_lume.bundle${NORMAL}"
  fi
else
  echo "  ${YELLOW}Lume binary not found (skipped)${NORMAL}"
fi

# Remove .app bundle if installed (new format)
APP_INSTALL_DIR="$HOME/.local/share/lume"
if [ -d "$APP_INSTALL_DIR/lume.app" ]; then
  rm -rf "$APP_INSTALL_DIR/lume.app"
  echo "  ${GREEN}Removed $APP_INSTALL_DIR/lume.app${NORMAL}"
  # Remove the share directory if empty
  rmdir "$APP_INSTALL_DIR" 2>/dev/null && echo "  ${GREEN}Removed $APP_INSTALL_DIR${NORMAL}" || true
fi

# Remove log files
echo ""
echo "${BOLD}Removing log files...${NORMAL}"
for logfile in "$HOME/Library/Logs/lume/lume_daemon.log" "$HOME/Library/Logs/lume/lume_daemon.error.log" /tmp/lume_daemon.log /tmp/lume_daemon.error.log /tmp/lume_updater.log /tmp/lume_updater.error.log; do
  if [ -f "$logfile" ]; then
    rm -f "$logfile"
    echo "  ${GREEN}Removed $logfile${NORMAL}"
  fi
done

# Purge data if requested
if [ "$PURGE_DATA" = true ]; then
  echo ""
  echo "${BOLD}${YELLOW}Purging Lume data...${NORMAL}"

  # Remove VMs and cache
  if [ -d "$HOME/.lume" ]; then
    rm -rf "$HOME/.lume"
    echo "  ${GREEN}Removed ~/.lume/ (VMs, cache, and telemetry identity)${NORMAL}"
  else
    echo "  ~/.lume/ not found (skipped)"
  fi

  # Remove config
  if [ -d "$HOME/.config/lume" ]; then
    rm -rf "$HOME/.config/lume"
    echo "  ${GREEN}Removed ~/.config/lume/ (configuration)${NORMAL}"
  else
    echo "  ~/.config/lume/ not found (skipped)"
  fi
fi

echo ""
echo "${GREEN}${BOLD}Lume has been successfully uninstalled!${NORMAL}"
if [ "$PURGE_DATA" = false ]; then
  echo ""
  echo "Note: Your VMs, telemetry identity, and configuration preference were preserved."
  echo "To also remove all data, run with ${BOLD}--purge${NORMAL}:"
  echo "  /bin/bash -c \"\$(curl -fsSL https://cua.ai/lume/uninstall.sh)\" -- --purge"
fi
echo ""
