#!/bin/bash
set -e

# Lume Installer
# This script installs Lume to your system

# Define colors for output
BOLD=$(tput bold 2>/dev/null || echo "")
NORMAL=$(tput sgr0 2>/dev/null || echo "")
RED=$(tput setaf 1 2>/dev/null || echo "")
GREEN=$(tput setaf 2 2>/dev/null || echo "")
BLUE=$(tput setaf 4 2>/dev/null || echo "")
YELLOW=$(tput setaf 3 2>/dev/null || echo "")

# Check if running as root or with sudo
if [ "$(id -u)" -eq 0 ] || [ -n "$SUDO_USER" ]; then
  echo "${RED}Error: Do not run this script with sudo or as root.${NORMAL}"
  echo "If you need to install to a system directory, create it first with proper permissions:"
  echo "  sudo mkdir -p /desired/directory && sudo chown $(whoami) /desired/directory"
  echo "Then run the installer normally:"
  echo "  ./install.sh --install-dir=/desired/directory"
  exit 1
fi

# Default installation directory (user-specific, doesn't require sudo)
DEFAULT_INSTALL_DIR="$HOME/.local/bin"
INSTALL_DIR="${INSTALL_DIR:-$DEFAULT_INSTALL_DIR}"

# Default .app bundle installation directory
APP_INSTALL_DIR="$HOME/.local/share/lume"

# GitHub info
GITHUB_REPO="trycua/cua"

# Option to skip background service setup (default: install it)
INSTALL_BACKGROUND_SERVICE=true

# Deprecated auto-updater flags are still accepted for compatibility, but
# scheduled self-updates are no longer installed. Updates are explicit:
# `lume check-update` and `lume update --apply`.
INSTALL_AUTO_UPDATER=false
UPDATE_ON_LOGIN=false

# Release selection:
#   LUME_VERSION=0.11.8 pins a specific stable `lume-v0.11.8` release.
#   LUME_VERSION=nightly-lume-v0.3.11-nightly.20260812.42 pins an exact
#   immutable nightly release. Stable discovery never selects nightlies.
#   LUME_BAKED_VERSION is updated in the release PR so the default
#   installer path does not need a GitHub API call.
LUME_VERSION="${LUME_VERSION:-}"
LUME_HOME="${LUME_HOME:-$HOME/.lume}"
LUME_CHANNEL=""
LUME_CHANNEL_EXPLICIT=false
# ~~~ BAKED_VERSION: auto-updated in the release PR — do not edit ~~~
LUME_BAKED_VERSION="0.11.25" # x-release-please-version
# ~~~ END_BAKED_VERSION ~~~

# Default port for lume serve (default: 7777)
LUME_PORT=7777

# Parse command line arguments
while [ "$#" -gt 0 ]; do
  case "$1" in
    --install-dir)
      INSTALL_DIR="$2"
      shift
      ;;
    --install-dir=*)
      INSTALL_DIR="${1#*=}"
      ;;
    --port)
      LUME_PORT="$2"
      shift
      ;;
    --no-background-service)
      INSTALL_BACKGROUND_SERVICE=false
      ;;
    --channel)
      [ -n "${2:-}" ] || { echo "${RED}Error: --channel requires stable or nightly.${NORMAL}" >&2; exit 2; }
      LUME_CHANNEL="$2"
      LUME_CHANNEL_EXPLICIT=true
      shift
      ;;
    --channel=*)
      LUME_CHANNEL="${1#*=}"
      LUME_CHANNEL_EXPLICIT=true
      ;;
    --no-auto-updater)
      echo "${YELLOW}Warning: --no-auto-updater is deprecated; scheduled auto-updates are no longer installed.${NORMAL}"
      INSTALL_AUTO_UPDATER=false
      ;;
    --update-on-login)
      echo "${YELLOW}Warning: --update-on-login is deprecated; use 'lume update --apply' for explicit updates.${NORMAL}"
      UPDATE_ON_LOGIN=true
      ;;
    --help)
      echo "${BOLD}${BLUE}Lume Installer${NORMAL}"
      echo "Usage: $0 [OPTIONS]"
      echo ""
      echo "Options:"
      echo "  --install-dir DIR         Install to the specified directory (default: $DEFAULT_INSTALL_DIR)"
      echo "  --port PORT               Specify the port for lume serve (default: 7777)"
      echo "  --no-background-service   Do not setup the Lume background service (LaunchAgent)"
      echo "  --channel CHANNEL         Persist and install the latest stable or nightly release"
      echo "  --no-auto-updater         Deprecated no-op; scheduled auto-updates are no longer installed"
      echo "  --update-on-login         Deprecated no-op; use 'lume update --apply'"
      echo "  --help                    Display this help message"
      echo ""
      echo "Examples:"
      echo "  $0                                   # Install to $DEFAULT_INSTALL_DIR and setup background service"
      echo "  $0 --install-dir=/usr/local/bin      # Install to system directory (may require root privileges)"
      echo "  $0 --port 7778                       # Use port 7778 instead of the default 7777"
      echo "  $0 --no-background-service           # Install without setting up the background service"
      echo "  INSTALL_DIR=/opt/lume $0             # Install to /opt/lume (legacy env var support)"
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

case "$LUME_PORT" in
  ''|*[!0-9]*|??????*)
    echo "${RED}Error: --port must be between 1 and 65535, got '$LUME_PORT'.${NORMAL}" >&2
    exit 2
    ;;
esac
if [ "$LUME_PORT" -lt 1 ] || [ "$LUME_PORT" -gt 65535 ]; then
  echo "${RED}Error: --port must be between 1 and 65535, got '$LUME_PORT'.${NORMAL}" >&2
  exit 2
fi

RELEASE_CHANNEL_PATH="$LUME_HOME/release-channel"
if [ "$LUME_CHANNEL_EXPLICIT" = true ] && [ -n "$LUME_VERSION" ]; then
  echo "${RED}Error: --channel cannot be combined with LUME_VERSION; exact pins do not change saved channel state.${NORMAL}" >&2
  exit 2
fi
if [ "$LUME_CHANNEL_EXPLICIT" != true ]; then
  if [ -n "$LUME_VERSION" ]; then
    # Exact pins are one-shot and outrank persisted preference. Keep them
    # usable as a recovery path even if the preference file is malformed.
    LUME_CHANNEL="stable"
  elif [ -f "$RELEASE_CHANNEL_PATH" ]; then
    LUME_CHANNEL=$(tr -d '[:space:]' < "$RELEASE_CHANNEL_PATH")
  else
    LUME_CHANNEL="stable"
  fi
fi
case "$LUME_CHANNEL" in
  stable) LUME_TAG_PREFIX="lume-v" ;;
  nightly) LUME_TAG_PREFIX="nightly-lume-v" ;;
  *)
    echo "${RED}Error: invalid release channel '$LUME_CHANNEL' in $RELEASE_CHANNEL_PATH; expected stable or nightly.${NORMAL}" >&2
    echo "Repair with: lume channel set stable" >&2
    exit 1
    ;;
esac

echo "${BOLD}${BLUE}"
echo "  ⠀⣀⣀⡀⠀⠀⠀⠀⢀⣀⣀⣀⡀⠘⠋⢉⠙⣷⠀⠀ ⠀"
echo " ⠀⠀⢀⣴⣿⡿⠋⣉⠁⣠⣾⣿⣿⣿⣿⡿⠿⣦⡈⠀⣿⡇⠃⠀"
echo " ⠀⠀⠀⣽⣿⣧⠀⠃⢰⣿⣿⡏⠙⣿⠿⢧⣀⣼⣷⠀⡿⠃⠀⠀"
echo " ⠀⠀⠀⠉⣿⣿⣦⠀⢿⣿⣿⣷⣾⡏⠀⠀⢹⣿⣿⠀⠀⠀⠀⠀⠀"
echo " ⠀⠀⠀⠀⠀⠉⠛⠁⠈⠿⣿⣿⣿⣷⣄⣠⡼⠟⠁${NORMAL}${BOLD}  Lume Installer${NORMAL}"
echo "${BLUE}           macOS VM CLI and server${NORMAL}"
echo ""
echo "This script will install Lume to your system."

# Check if we're running with appropriate permissions
check_permissions() {
  # System directories that typically require root privileges
  SYSTEM_DIRS=("/usr/local/bin" "/usr/bin" "/bin" "/opt")

  NEEDS_ROOT=false
  for DIR in "${SYSTEM_DIRS[@]}"; do
    if [[ "$INSTALL_DIR" == "$DIR"* ]] && [ ! -w "$INSTALL_DIR" ]; then
      NEEDS_ROOT=true
      break
    fi
  done

  if [ "$NEEDS_ROOT" = true ]; then
    echo "${YELLOW}Warning: Installing to $INSTALL_DIR may require root privileges.${NORMAL}"
    echo "Consider these alternatives:"
    echo "  • Install to a user-writable location: $0 --install-dir=$HOME/.local/bin"
    echo "  • Create the directory with correct permissions first:"
    echo "    sudo mkdir -p $INSTALL_DIR && sudo chown $(whoami) $INSTALL_DIR"
    echo ""

    # Check if we already have write permission (might have been set up previously)
    if [ ! -w "$INSTALL_DIR" ] && [ ! -w "$(dirname "$INSTALL_DIR")" ]; then
      echo "${RED}Error: You don't have write permission to $INSTALL_DIR${NORMAL}"
      echo "Please choose a different installation directory or ensure you have the proper permissions."
      exit 1
    fi
  fi
}

# Detect OS and architecture
detect_platform() {
  OS=$(uname -s | tr '[:upper:]' '[:lower:]')
  ARCH=$(uname -m)

  if [ "$OS" != "darwin" ]; then
    echo "${RED}Error: Currently only macOS is supported.${NORMAL}"
    exit 1
  fi

  if [ "$ARCH" != "arm64" ]; then
    echo "${RED}Error: Lume only supports macOS on Apple Silicon (ARM64).${NORMAL}"
    exit 1
  fi

  PLATFORM="darwin-arm64"
  echo "Detected platform: ${BOLD}$PLATFORM${NORMAL}"
}

# Create temporary directory
create_temp_dir() {
  TEMP_DIR=$(mktemp -d)
  echo "Using temporary directory: $TEMP_DIR"

  # Make sure we clean up on exit
  APP_STAGE_DIR=""
  WRAPPER_TMP=""
  trap clean_up EXIT
}

# Runs on every exit. An install interrupted between moving the old app away
# and moving the new one into place puts the old one back.
clean_up() {
  rm -rf "$TEMP_DIR"
  if [ -n "$WRAPPER_TMP" ]; then rm -f "$WRAPPER_TMP"; fi
  if [ -n "$APP_STAGE_DIR" ]; then
    if [ -e "$APP_STAGE_DIR/previous.app" ] && [ ! -e "$APP_INSTALL_DIR/lume.app" ]; then
      mv "$APP_STAGE_DIR/previous.app" "$APP_INSTALL_DIR/lume.app" || return 0
    fi
    rm -rf "$APP_STAGE_DIR"
  fi
}

# Get the latest lume release tag
get_latest_lume_tag() {
  if [ -n "$LUME_VERSION" ]; then
    local selected=""
    if [[ "$LUME_VERSION" =~ ^(lume-v|v)?([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
      selected="lume-v${BASH_REMATCH[2]}"
    elif [[ "$LUME_VERSION" =~ ^nightly-lume-v([0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*)$ ]]; then
      selected="nightly-lume-v${BASH_REMATCH[1]}"
    elif [[ "$LUME_VERSION" =~ ^([0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*)$ ]]; then
      selected="nightly-lume-v${BASH_REMATCH[1]}"
    else
      echo "${RED}Error: LUME_VERSION must be an exact x.y.z stable version or canonical nightly tag.${NORMAL}" >&2
      return 1
    fi
    echo "Using Lume release from LUME_VERSION: ${BOLD}$selected${NORMAL}" >&2
    echo "$selected"
    return 0
  fi

  if [ "$LUME_CHANNEL" = "stable" ] && [ -n "$LUME_BAKED_VERSION" ]; then
    local baked="${LUME_BAKED_VERSION#v}"
    if ! [[ "$baked" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
      echo "${RED}Error: baked Lume version must be an exact stable x.y.z version.${NORMAL}" >&2
      return 1
    fi
    echo "Using baked Lume release: ${BOLD}lume-v$baked${NORMAL}" >&2
    echo "lume-v$baked"
    return 0
  fi

  echo "Finding latest Lume release..." >&2

  local page=1
  local per_page=100
  local max_pages=10  # Safety limit (1000 tags max)
  local LUME_TAG=""
  local versions=""

  while [ $page -le $max_pages ]; do
    echo "Checking page $page..." >&2

    local response=$(curl -s "https://api.github.com/repos/$GITHUB_REPO/releases?per_page=$per_page&page=$page")

    if [ -z "$response" ] || [ "$(echo "$response" | grep -c '"tag_name"')" -eq 0 ]; then
      if [ $page -eq 1 ]; then
        echo "${RED}Error: Failed to fetch tags from GitHub API.${NORMAL}" >&2
        exit 1
      else
        echo "${RED}Error: No lume tags found after checking $((page - 1)) pages.${NORMAL}" >&2
        exit 1
      fi
    fi

    local page_versions
    page_versions=$(printf '%s' "$response" | awk -v prefix="$LUME_TAG_PREFIX" -v channel="$LUME_CHANNEL" '
      /"tag_name"[[:space:]]*:/ {
        tag = $0
        sub(/^.*"tag_name"[[:space:]]*:[[:space:]]*"/, "", tag)
        sub(/".*$/, "", tag)
        next
      }
      tag != "" && /"draft"[[:space:]]*:/ {
        if ($0 ~ /"draft"[[:space:]]*:[[:space:]]*false/ &&
            index(tag, prefix) == 1) {
          version = substr(tag, length(prefix) + 1)
          if ((channel == "stable" && version ~ /^[0-9]+\.[0-9]+\.[0-9]+$/) ||
              (channel == "nightly" && version ~ /^[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*$/)) {
            print version
          }
        }
        tag = ""
      }
    ')
    if [ -n "$page_versions" ]; then
      versions="${versions}${versions:+$'\n'}${page_versions}"
    fi

    local page_count
    page_count=$(printf '%s' "$response" | awk '{ count += gsub(/"tag_name"[[:space:]]*:/, "&") } END { print count + 0 }')
    if [ "$page_count" -lt "$per_page" ]; then
      break
    fi

    page=$((page + 1))
  done

  local latest
  latest=$(printf '%s\n' "$versions" | sed '/^$/d' | sort -t. -k1,1nr -k2,2nr -k3,3nr -k4,4nr -k5,5nr | head -n 1)
  if [ -z "$latest" ]; then
    echo "${RED}Error: Could not find any published $LUME_CHANNEL Lume tags after checking $max_pages pages.${NORMAL}" >&2
    return 1
  fi
  LUME_TAG="$LUME_TAG_PREFIX$latest"
  echo "Found latest Lume release: ${BOLD}$LUME_TAG${NORMAL}" >&2
  echo "$LUME_TAG"
}

# Download URL to FILE over HTTPS, redirects included. HTTP errors fail.
fetch() {
  curl -fL --proto '=https' --proto-redir '=https' --tlsv1.2 --retry 3 --connect-timeout 30 \
    --progress-bar "$1" -o "$2"
}

# Print the SHA-256 that release manifest FILE publishes for ASSET of TAG.
published_sha256() {
  local manifest="$1" tag="$2" asset="$3" index=0 name digest
  if [ "$(plutil -extract tag raw -o - "$manifest" 2>/dev/null)" != "$tag" ]; then
    echo "${RED}Error: the release manifest is not for $tag.${NORMAL}" >&2
    return 1
  fi
  while name=$(plutil -extract "assets.$index.name" raw -o - "$manifest" 2>/dev/null); do
    if [ "$name" = "$asset" ]; then
      digest=$(plutil -extract "assets.$index.sha256" raw -o - "$manifest" 2>/dev/null) || digest=""
      if [[ "$digest" =~ ^[0-9a-f]{64}$ ]]; then
        echo "$digest"
        return 0
      fi
      break
    fi
    index=$((index + 1))
  done
  echo "${RED}Error: the release manifest has no valid checksum for $asset.${NORMAL}" >&2
  return 1
}

# Download the latest release
download_release() {
  local release_url
  LUME_TAG=$(get_latest_lume_tag)

  if [ -z "$LUME_TAG" ]; then
    echo "${RED}Error: Could not determine latest Lume release tag.${NORMAL}"
    exit 1
  fi
  if ! command -v curl > /dev/null 2>&1; then
    echo "${RED}Error: curl is required but not installed.${NORMAL}"
    exit 1
  fi

  release_url="https://github.com/$GITHUB_REPO/releases/download/$LUME_TAG"
  echo "Downloading Lume release $LUME_TAG from: $release_url"

  if ! fetch "$release_url/release-manifest.json" "$TEMP_DIR/release-manifest.json"; then
    echo "${RED}Error: Could not download the checksums of $LUME_TAG, so it cannot be verified.${NORMAL}"
    echo "Very old releases publish none and can no longer be installed with this script."
    exit 1
  fi
  if ! fetch "$release_url/lume.tar.gz" "$TEMP_DIR/lume.tar.gz"; then
    echo "${RED}Error: Failed to download Lume.${NORMAL}"
    exit 1
  fi
}

# Verify the download against its published checksum, and the app against
# Cua's Developer ID signature. Nothing is installed unless both match.
verify_release() {
  local expected actual requirement
  if ! expected=$(published_sha256 "$TEMP_DIR/release-manifest.json" "$LUME_TAG" "lume.tar.gz"); then
    exit 1
  fi
  actual=$(shasum -a 256 "$TEMP_DIR/lume.tar.gz" | awk '{ print $1 }')
  if [ "$actual" != "$expected" ]; then
    echo "${RED}Error: the checksum of lume.tar.gz does not match the published one.${NORMAL}"
    echo "  Published: $expected"
    echo "  Downloaded: $actual"
    exit 1
  fi

  # Its own directory: the archive must not be able to touch the other files here.
  mkdir "$TEMP_DIR/release"
  if ! tar -xzf "$TEMP_DIR/lume.tar.gz" -C "$TEMP_DIR/release"; then
    echo "${RED}Error: Could not extract lume.tar.gz.${NORMAL}"
    exit 1
  fi
  if [ -L "$TEMP_DIR/release/lume.app" ] || [ ! -d "$TEMP_DIR/release/lume.app" ]; then
    echo "${RED}Error: the release does not contain lume.app.${NORMAL}"
    exit 1
  fi

  requirement='=anchor apple generic and identifier "com.trycua.lume" and certificate leaf[subject.OU] = "YCK386LBJ7"'
  if ! codesign --verify --deep --strict -R "$requirement" "$TEMP_DIR/release/lume.app"; then
    echo "${RED}Error: lume.app is not signed by Cua AI, Inc.${NORMAL}"
    exit 1
  fi
  echo "Verified the checksum and signature of $LUME_TAG"
}

persist_release_channel() {
  if [ "$LUME_CHANNEL_EXPLICIT" = true ]; then
    mkdir -p "$LUME_HOME"
    channel_tmp="$LUME_HOME/.release-channel.$$"
    printf '%s\n' "$LUME_CHANNEL" > "$channel_tmp"
    mv -f "$channel_tmp" "$RELEASE_CHANNEL_PATH"
    echo "Saved release channel: ${BOLD}$LUME_CHANNEL${NORMAL}"
  fi
}

# Install the verified app
install_binary() {
  mkdir -p "$INSTALL_DIR"
  # The LaunchAgent starts in another directory, so a relative path would not work.
  INSTALL_DIR=$(CDPATH='' cd -- "$INSTALL_DIR" && pwd)
  mkdir -p "$APP_INSTALL_DIR"

  if [ -d "$INSTALL_DIR/lume" ] && [ ! -L "$INSTALL_DIR/lume" ]; then
    echo "${RED}Error: $INSTALL_DIR/lume is a directory; move it away and run this again.${NORMAL}"
    exit 1
  fi

  echo "Installing lume.app bundle..."
  # Copied next to its destination first, so the swap below is two renames.
  APP_STAGE_DIR=$(mktemp -d "$APP_INSTALL_DIR/.install.XXXXXX")
  mv "$TEMP_DIR/release/lume.app" "$APP_STAGE_DIR/lume.app"
  # A wrapper written aside and moved into place replaces a link or an old
  # standalone binary instead of writing through it.
  WRAPPER_TMP=$(mktemp "$INSTALL_DIR/.lume.XXXXXX")
  cat > "$WRAPPER_TMP" <<WRAPPER_EOF
#!/bin/sh
exec "$APP_INSTALL_DIR/lume.app/Contents/MacOS/lume" "\$@"
WRAPPER_EOF
  chmod 755 "$WRAPPER_TMP"

  if [ -e "$APP_INSTALL_DIR/lume.app" ] || [ -L "$APP_INSTALL_DIR/lume.app" ]; then
    mv "$APP_INSTALL_DIR/lume.app" "$APP_STAGE_DIR/previous.app"
  fi
  mv "$APP_STAGE_DIR/lume.app" "$APP_INSTALL_DIR/lume.app"
  mv -fh "$WRAPPER_TMP" "$INSTALL_DIR/lume"
  WRAPPER_TMP=""
  rm -rf "$APP_STAGE_DIR"
  APP_STAGE_DIR=""

  # The resource bundle of the old standalone binary
  rm -rf "$INSTALL_DIR/lume_lume.bundle"

  echo "${GREEN}Installation complete!${NORMAL}"
  echo "Lume installed to ${BOLD}$APP_INSTALL_DIR/lume.app${NORMAL}"
  echo "CLI available at ${BOLD}$INSTALL_DIR/lume${NORMAL}"

  # Check if the installation directory is in PATH
  if [ -n "${PATH##*$INSTALL_DIR*}" ]; then
    SHELL_NAME=$(basename "$SHELL")
    echo ""
    echo "${YELLOW}╔════════════════════════════════════════════════════════════════╗${NORMAL}"
    echo "${YELLOW}║  ${BOLD}ACTION REQUIRED:${NORMAL}${YELLOW} $INSTALL_DIR is not in your PATH${NORMAL}"
    echo "${YELLOW}╚════════════════════════════════════════════════════════════════╝${NORMAL}"
    echo ""
    case "$SHELL_NAME" in
      zsh)
        echo "Run these commands:"
        echo "  ${BOLD}echo 'export PATH=\"\$PATH:$INSTALL_DIR\"' >> ~/.zshrc${NORMAL}"
        echo "  ${BOLD}source ~/.zshrc${NORMAL}"
        echo ""
        echo "Or restart your terminal after running the first command."
        ;;
      bash)
        echo "Run these commands:"
        echo "  ${BOLD}echo 'export PATH=\"\$PATH:$INSTALL_DIR\"' >> ~/.bash_profile${NORMAL}"
        echo "  ${BOLD}source ~/.bash_profile${NORMAL}"
        echo ""
        echo "Or restart your terminal after running the first command."
        ;;
      fish)
        echo "Run this command:"
        echo "  ${BOLD}echo 'fish_add_path $INSTALL_DIR' >> ~/.config/fish/config.fish${NORMAL}"
        echo ""
        echo "Then restart your terminal."
        ;;
      *)
        echo "Add $INSTALL_DIR to your PATH in your shell profile file,"
        echo "then restart your terminal or source your profile."
        ;;
    esac
    echo ""
  fi
}

# Remove scheduled auto-updater artifacts from older installers.
cleanup_deprecated_auto_updater() {
  UPDATER_SERVICE_NAME="com.trycua.lume_updater"
  UPDATER_PLIST_PATH="$HOME/Library/LaunchAgents/$UPDATER_SERVICE_NAME.plist"
  UPDATER_SCRIPT="$INSTALL_DIR/lume-update"

  if crontab -l 2>/dev/null | grep -q "lume-update"; then
    echo "Removing deprecated auto-updater cron job..."
    crontab -l 2>/dev/null | grep -v "lume-update" | crontab - 2>/dev/null || true
  fi

  if [ -f "$UPDATER_PLIST_PATH" ]; then
    echo "Removing deprecated auto-updater LaunchAgent..."
    launchctl bootout "gui/$(id -u)/$UPDATER_SERVICE_NAME" 2>/dev/null || true
    rm "$UPDATER_PLIST_PATH"
  fi

  if [ -f "$UPDATER_SCRIPT" ]; then
    rm "$UPDATER_SCRIPT"
  fi
}

# Create the daemon's logs readable by this user only, and remove the ones
# earlier versions wrote to /tmp: those were world-readable and could hold
# request bodies and VNC passwords.
prepare_daemon_logs() {
  local raw p
  for raw in "$LOG_DIR" "$LOG_DIR/lume_daemon.log" "$LOG_DIR/lume_daemon.error.log"; do
    p="$raw"
    while [ "$p" != "/" ]; do
      case "$p" in
        */) p="${p%/}"; p="${p:-/}" ;;
        */.) p="${p%/.}"; p="${p:-/}" ;;
        *) break ;;
      esac
    done
    if [ -L "$p" ]; then
      echo "${RED:-}Error: refusing daemon log path '$raw': path must not be a symlink.${NORMAL:-}" >&2
      return 1
    fi
  done
  (umask 077 && mkdir -p "$LOG_DIR" && chmod 700 "$LOG_DIR" && : >> "$LOG_DIR/lume_daemon.log" && : >> "$LOG_DIR/lume_daemon.error.log" && chmod 600 "$LOG_DIR/lume_daemon.log" "$LOG_DIR/lume_daemon.error.log")
  rm -f /tmp/lume_daemon.log 2>/dev/null || true
  rm -f /tmp/lume_daemon.error.log 2>/dev/null || true
}

# Print $1 as XML text: a path may contain `&` or `<`.
xml_escape() {
  printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'
}

# Load the Lume daemon LaunchAgent into this user's GUI session, and fail
# unless launchd has it. `launchctl load` targets the caller's own session,
# which over SSH is not the GUI one: launchd refuses it, yet `load` exits 0.
load_lume_daemon() {
  local domain target error bootstrap_rc
  domain="gui/$(id -u)"
  target="$domain/$SERVICE_NAME"
  launchctl bootout "$target" 2>/dev/null || true
  # bootout returns before launchd has let go of the service.
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    launchctl print "$target" >/dev/null 2>&1 || break
    sleep 0.5
  done
  launchctl enable "$target" 2>/dev/null || true
  bootstrap_rc=0
  error=$(launchctl bootstrap "$domain" "$PLIST_PATH" 2>&1) || bootstrap_rc=$?
  if [ "$bootstrap_rc" -ne 0 ] || ! launchctl print "$target" >/dev/null 2>&1; then
    echo "${RED}Error: launchd did not load the Lume daemon LaunchAgent into $domain.${NORMAL}"
    [ -z "$error" ] || echo "launchctl: $error"
    echo "It runs in your GUI login session, so it loads when you next log in to this Mac's"
    echo "desktop (at its screen, or with automatic login). To load it from a logged-in session:"
    echo "  launchctl bootstrap $domain \"$PLIST_PATH\""
    echo "Or rerun this installer with --no-background-service and start Lume with: lume serve"
    exit 1
  fi
}

# Record consent-aware installation and per-version release events through
# the installed binary so identity, preference precedence, request timeouts,
# and 2xx-only marker semantics stay in one implementation. This happens
# before the LaunchAgent can start Lume and race first-run registration.
record_installation_telemetry() {
  echo ""
  echo "${BLUE}Telemetry defaults to enabled for new installations; saved preferences and environment overrides are honored.${NORMAL}"
  echo "${BLUE}When enabled, Lume collects a pseudonymous installation ID and bounded, content-free usage metadata.${NORMAL}"
  echo "  No prompts, VM/image names, file paths, or VM contents are collected."
  echo "  Disable persistently at any time: $INSTALL_DIR/lume config telemetry disable"

  INSTALL_CHANNEL="${LUME_INSTALL_CHANNEL:-install_script}"
  case "$INSTALL_CHANNEL" in
    install_script|update_apply|first_run) ;;
    *) INSTALL_CHANNEL="install_script" ;;
  esac

  # `--version` is a side-effect-free command after the registration preflight.
  # Telemetry failure must never turn a successful install into a failure.
  LUME_INSTALL_CHANNEL="$INSTALL_CHANNEL" \
    "$INSTALL_DIR/lume" --version >/dev/null 2>&1 || true
}

# Main installation flow
main() {
  check_permissions
  detect_platform
  create_temp_dir
  download_release
  verify_release
  persist_release_channel
  install_binary
  record_installation_telemetry

  echo ""
  echo "${GREEN}${BOLD}Lume has been successfully installed!${NORMAL}"
  echo "Run ${BOLD}lume${NORMAL} to get started."

  if [ "$INSTALL_BACKGROUND_SERVICE" = true ]; then
    # --- Setup background service (LaunchAgent) for Lume ---
    SERVICE_NAME="com.trycua.lume_daemon"
    PLIST_PATH="$HOME/Library/LaunchAgents/$SERVICE_NAME.plist"
    LUME_BIN="$INSTALL_DIR/lume"
    WRAPPER_SCRIPT="$INSTALL_DIR/lume-daemon"
    UPDATER_SCRIPT="$INSTALL_DIR/lume-update"
    # Where `lume logs` reads them (LumeChannel.swift).
    LOG_DIR="$HOME/Library/Logs/lume"

    echo ""
    echo "Setting up LaunchAgent to run lume daemon on login..."

    # Create LaunchAgents directory if it doesn't exist
    mkdir -p "$HOME/Library/LaunchAgents"

    # Unload existing service if present
    if [ -f "$PLIST_PATH" ]; then
      echo "Existing LaunchAgent found. Unloading..."
      launchctl bootout "gui/$(id -u)/$SERVICE_NAME" 2>/dev/null || true
    fi

    # Clean up old wrapper script if it exists (no longer needed)
    if [ -f "$WRAPPER_SCRIPT" ]; then
      rm -f "$WRAPPER_SCRIPT"
    fi

    prepare_daemon_logs

    # Create the plist file - runs lume via the wrapper script
    # The wrapper delegates to lume.app/Contents/MacOS/lume
    cat <<EOF > "$PLIST_PATH"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$SERVICE_NAME</string>
    <key>ProgramArguments</key>
    <array>
        <string>$(xml_escape "$LUME_BIN")</string>
        <string>serve</string>
        <string>--port</string>
        <string>$LUME_PORT</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>WorkingDirectory</key>
    <string>$(xml_escape "$HOME")</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:$(xml_escape "$HOME")/.local/bin</string>
        <key>HOME</key>
        <string>$(xml_escape "$HOME")</string>
    </dict>
    <key>StandardOutPath</key>
    <string>$(xml_escape "$LOG_DIR")/lume_daemon.log</string>
    <key>StandardErrorPath</key>
    <string>$(xml_escape "$LOG_DIR")/lume_daemon.error.log</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>SessionType</key>
    <string>Aqua</string>
</dict>
</plist>
EOF

    # Set permissions
    chmod 644 "$PLIST_PATH"

    # Load the LaunchAgent
    echo "Loading LaunchAgent..."
    load_lume_daemon

    echo "${GREEN}Lume daemon LaunchAgent installed and loaded. It will start automatically on login!${NORMAL}"
    echo "To check status: launchctl print gui/$(id -u)/$SERVICE_NAME"
    echo "To view logs: tail -f \"$LOG_DIR/lume_daemon.log\""
    echo ""
    echo "To remove the lume daemon service, run:"
    echo "  launchctl bootout gui/$(id -u)/$SERVICE_NAME"
    echo "  rm \"$PLIST_PATH\""
  else
    SERVICE_NAME="com.trycua.lume_daemon"
    PLIST_PATH="$HOME/Library/LaunchAgents/$SERVICE_NAME.plist"
    if [ -f "$PLIST_PATH" ]; then
      echo "Removing existing Lume background service (LaunchAgent)..."
      launchctl bootout "gui/$(id -u)/$SERVICE_NAME" 2>/dev/null || true
      rm "$PLIST_PATH"
      echo "Lume background service (LaunchAgent) removed."
    else
      echo "Skipping Lume background service (LaunchAgent) setup as requested (use --no-background-service)."
    fi
    rm -f /tmp/lume_daemon.log 2>/dev/null || true
    rm -f /tmp/lume_daemon.error.log 2>/dev/null || true
  fi

  cleanup_deprecated_auto_updater
  echo ""
  echo "Updates are explicit. To check later, run:"
  echo "  ${BOLD}lume check-update${NORMAL}"
  echo "To update, run:"
  echo "  ${BOLD}lume update --apply${NORMAL}"
}

# Run the installation
main
