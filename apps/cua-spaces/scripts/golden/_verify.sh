# shellcheck shell=bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# _verify.sh - download and signature checks shared by the golden scripts.
# Source it; do not run it. The pinned versions, digests and vendor teams are
# in golden-pins.env. Every function returns non-zero when a check fails, so
# callers must stop on failure (`|| exit 1`): nothing here falls back to an
# unchecked path.

# Cua's Apple Developer team (scripts/install/install.sh uses the same one) and
# the bundle ids of the two daemons. The seeded TCC grants target these ids.
CUA_APPLE_TEAM=YCK386LBJ7
# shellcheck disable=SC2034 # used by the scripts that source this file
CUA_DRIVER_BUNDLE_ID=com.trycua.driver.local
# shellcheck disable=SC2034
CUA_SPACESD_BUNDLE_ID=com.trycua.cua-env-driver

verify_error() { printf 'verification failed: %s\n' "$*" >&2; }

# verify_sha256 FILE SHA256
verify_sha256() {
  local file="$1" want="$2" got
  if [[ ! "$want" =~ ^[0-9a-f]{64}$ ]]; then
    verify_error "no valid pinned SHA-256 for ${file##*/}"
    return 1
  fi
  got="$(shasum -a 256 "$file" | cut -d' ' -f1)"
  if [ "$got" != "$want" ]; then
    verify_error "${file##*/} has SHA-256 ${got:-none}, expected $want"
    return 1
  fi
}

# fetch_verified URL SHA256 DEST: DEST exists afterwards only if it matches.
# HTTPS only, redirects included.
fetch_verified() {
  local url="$1" sha="$2" dest="$3"
  case "$url" in
    https://*) ;;
    *) verify_error "refusing a URL that is not HTTPS: $url"; return 1 ;;
  esac
  if ! curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 \
    --retry 3 --retry-delay 2 -o "$dest" "$url"; then
    rm -f -- "$dest"
    verify_error "could not download $url"
    return 1
  fi
  if ! verify_sha256 "$dest" "$sha"; then
    rm -f -- "$dest"
    return 1
  fi
}

# verify_apple_signature PATH TEAM IDENTIFIER: PATH (a bundle or an executable)
# is intact, and signed with a Developer ID certificate that Apple issued to
# TEAM, under exactly IDENTIFIER. An ad-hoc signature reports
# "TeamIdentifier=not set" and is refused.
verify_apple_signature() {
  local path="$1" team="$2" identifier="$3" out got requirement
  if [[ ! "$team" =~ ^[A-Z0-9]{10}$ ]] || [ -z "$identifier" ]; then
    verify_error "no expected Apple team or identifier for $path"
    return 1
  fi
  if ! out="$(codesign --verify --deep --strict --verbose=2 "$path" 2>&1)"; then
    printf '%s\n' "$out" >&2
    verify_error "the code signature of $path is missing or not valid"
    return 1
  fi
  if ! out="$(codesign -dv --verbose=4 "$path" 2>&1)"; then
    verify_error "could not read the code signature of $path"
    return 1
  fi
  got="$(printf '%s\n' "$out" | sed -n 's/^TeamIdentifier=//p')"
  if [ "$got" != "$team" ]; then
    verify_error "$path is signed by Apple team '${got:-none}', expected $team"
    return 1
  fi
  got="$(printf '%s\n' "$out" | sed -n 's/^Identifier=//p')"
  if [ "$got" != "$identifier" ]; then
    verify_error "$path is signed as '${got:-none}', expected $identifier"
    return 1
  fi
  # The lines above are text inside the signature. This requirement ties them
  # to a Developer ID certificate that Apple issued to the team.
  requirement="=anchor apple generic and identifier \"$identifier\""
  requirement="$requirement and certificate 1[field.1.2.840.113635.100.6.2.6] exists"
  requirement="$requirement and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
  requirement="$requirement and certificate leaf[subject.OU] = \"$team\""
  if ! codesign --verify -R "$requirement" "$path" >/dev/null 2>&1; then
    verify_error "$path was not signed with the Apple Developer ID of team $team"
    return 1
  fi
}

# verify_cua_app APP IDENTIFIER: APP is a Developer ID build from Cua.
verify_cua_app() { verify_apple_signature "$1" "$CUA_APPLE_TEAM" "$2"; }

# verify_pkg_signature PKG TEAM: PKG carries a Developer ID Installer signature
# of TEAM that chains to Apple.
verify_pkg_signature() {
  local pkg="$1" team="$2" out leaf
  if ! out="$(pkgutil --check-signature "$pkg" 2>&1)"; then
    printf '%s\n' "$out" >&2
    verify_error "the installer signature of ${pkg##*/} is missing or not valid"
    return 1
  fi
  leaf="$(printf '%s\n' "$out" | sed -n 's/^ *1\. //p')"
  case "$out" in
    *"Status: signed by a developer certificate issued by Apple for distribution"*) ;;
    *) verify_error "${pkg##*/} is not signed with a Developer ID Installer certificate"; return 1 ;;
  esac
  case "$leaf" in
    "Developer ID Installer: "*" ($team)") ;;
    *) verify_error "${pkg##*/} is signed by '${leaf:-none}', expected team $team"; return 1 ;;
  esac
}

# install_dmg_app DMG DEST TEAM IDENTIFIER WORKDIR: replace DEST with the app of
# the same name in DMG. The signature is checked on the installed copy, before
# quarantine is removed and before anything runs; a copy that fails is deleted.
install_dmg_app() {
  local dmg="$1" dest="$2" team="$3" identifier="$4" mnt="$5/mnt" copied=0
  case "$dest" in
    /*/*.app) ;;
    *) verify_error "refusing to replace $dest"; return 1 ;;
  esac
  mkdir -p "$mnt" || return 1
  # -nobrowse: no Finder window. Do not pipe `yes` into hdiutil: it dies of
  # SIGPIPE when hdiutil exits, which pipefail turns into a failed build.
  if ! hdiutil attach -nobrowse -readonly -noautoopen -mountpoint "$mnt" "$dmg" >/dev/null; then
    verify_error "could not mount ${dmg##*/}"
    return 1
  fi
  if [ -d "$mnt/${dest##*/}" ] && rm -rf -- "$dest" && ditto "$mnt/${dest##*/}" "$dest"; then
    copied=1
  fi
  hdiutil detach "$mnt" -quiet || hdiutil detach "$mnt" -force || true
  if [ "$copied" != 1 ]; then
    rm -rf -- "$dest"
    verify_error "could not copy ${dest##*/} out of ${dmg##*/}"
    return 1
  fi
  # Finder metadata from the disk image is not part of the signature, and
  # `codesign --strict` refuses it (Chrome's image carries it on every file).
  xattr -dr com.apple.FinderInfo "$dest" 2>/dev/null || true
  xattr -dr com.apple.ResourceFork "$dest" 2>/dev/null || true
  if ! verify_apple_signature "$dest" "$team" "$identifier"; then
    rm -rf -- "$dest"
    return 1
  fi
  # Verified. A quarantined app raises a Gatekeeper dialog on first launch,
  # which nothing in an unattended Space can answer.
  xattr -dr com.apple.quarantine "$dest" 2>/dev/null || true
}
