#!/usr/bin/env bash
# Downloads the static (musl) headless cua-spacesd the `cua` CLI and the
# Spaces app bundle to inject into OCI images, from the cua-spacesd release
# libs/cua-spacesd/VERSION pins, verifies its Sigstore signature and installs
# it as DEST/cua-spacesd-linux-<arch>, where the daemon looks for it (next to
# `cua`, or in an app's Contents/Resources).
#
# Usage: fetch_static_spacesd.sh REPO ARCH|LABEL DEST
#   REPO   trycua/cua or trycua/cua-staging: the repository being released
#   ARCH   x86_64 or aarch64 (or both, comma separated)
#   LABEL  a cd-cua-sdk native label (darwin-arm64, linux-x64-gnu, ...): its
#          own architecture
#
# Trust: a checksum published in the release proves nothing, because whoever
# can replace the binary can replace the checksum. The binary must instead
# match its keyless Sigstore bundle (<asset>.sigstore.json), whose certificate
# must name cd-cua-spacesd.yml of REPO running at the tag
# cua-spacesd-v<version>, issued by GitHub Actions' OIDC. An older release, a
# branch run, another workflow or another repository does not verify. There is
# no unsigned fallback.
#
# A binary already in DEST (a restored cache) is verified the same way on
# every run and downloaded again when it does not verify.
#
# Needs curl; uses `gh` (GH_TOKEN) for the release assets when it is
# installed, else curl and python3. cosign is downloaded here, pinned by
# SHA-256, so every caller (bare containers, Windows on Arm) checks with the
# same verifier.
#
# Tests only, refused in GitHub Actions:
#   CUA_SPACESD_TEST_BASE_URL  file:// directory holding <tag>/<asset>
#   CUA_SPACESD_TEST_COSIGN    cosign to run in place of the pinned one
set -euo pipefail
# shellcheck source=retry.sh
. "$(dirname "${BASH_SOURCE[0]}")/retry.sh"

COSIGN_VERSION=3.1.7

die() { echo "fetch_static_spacesd: $*" >&2; exit 1; }

[ $# -eq 3 ] || { echo "usage: fetch_static_spacesd.sh REPO ARCH|LABEL DEST" >&2; exit 2; }
REPO="$1" WHAT="$2" DEST="$3"
case "$REPO" in
  trycua/cua | trycua/cua-staging) ;;
  *) die "refusing repository '$REPO': cua-spacesd is released from trycua/cua and trycua/cua-staging" ;;
esac

TEST_BASE_URL="${CUA_SPACESD_TEST_BASE_URL:-}"
TEST_COSIGN="${CUA_SPACESD_TEST_COSIGN:-}"
if [ -n "$TEST_BASE_URL$TEST_COSIGN" ] && [ -n "${GITHUB_ACTIONS:-}" ] && [ "${GITHUB_ACTIONS}" != false ]; then
  die "the CUA_SPACESD_TEST_* overrides are not allowed in GitHub Actions"
fi
case "$TEST_BASE_URL" in
  "" | file:///*) ;;
  *) die "CUA_SPACESD_TEST_BASE_URL must be a file:// URL, not '$TEST_BASE_URL'" ;;
esac

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
VERSION="$(tr -d '[:space:]' < "$ROOT/libs/cua-spacesd/VERSION")"
[ -n "$VERSION" ] || die "libs/cua-spacesd/VERSION is empty"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] ||
  die "libs/cua-spacesd/VERSION is not a version: '$VERSION'"
TAG="cua-spacesd-v$VERSION"

case "$WHAT" in
  *,*) IFS=, read -r -a arches <<<"$WHAT" ;;
  *arm64* | *aarch64*) arches=(aarch64) ;;
  *x64* | *x86_64*) arches=(x86_64) ;;
  *) echo "cannot tell the architecture from $WHAT" >&2; exit 2 ;;
esac
for arch in "${arches[@]}"; do
  case "$arch" in
    x86_64 | aarch64) ;;
    *) echo "unknown architecture '$arch' in $WHAT" >&2; exit 2 ;;
  esac
done

mkdir -p "$DEST"
# Inside DEST, so the final rename stays on one filesystem and is atomic.
work="$(mktemp -d "$DEST/.fetch-spacesd.XXXXXX")"
trap 'rm -rf "${work:?}"' EXIT

# HTTPS only, redirects included.
https_get() {
  curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 \
    --retry 5 --retry-delay 5 --retry-all-errors --connect-timeout 20 "$@"
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum < "$1" | awk '{print $1}'
  else
    shasum -a 256 < "$1" | awk '{print $1}'
  fi
}

# A symlink could make chmod, the verifier or the install act on another file.
is_plain_file() { [ -f "$1" ] && [ ! -L "$1" ] && [ -s "$1" ]; }

# download NAME: fetches one release asset to $work/NAME.
download() {
  local name="$1" rel id
  rm -f "${work:?}/${name:?}"
  if [ -n "$TEST_BASE_URL" ]; then
    curl -fsS --proto '=file' -o "$work/$name" "$TEST_BASE_URL/$TAG/$name" || return 1
  elif command -v gh >/dev/null 2>&1; then
    retry gh release download "$TAG" --repo "$REPO" --dir "$work" --pattern "$name" || return 1
  else
    # Some native jobs build inside a container without `gh`: use the REST API
    # (GH_TOKEN, when set, also reads a private repository).
    local auth=()
    [ -n "${GH_TOKEN:-}" ] && auth=(-H "Authorization: Bearer $GH_TOKEN")
    rel="$(https_get ${auth[@]+"${auth[@]}"} -H "Accept: application/vnd.github+json" \
      "https://api.github.com/repos/$REPO/releases/tags/$TAG")" || return 1
    id="$(python3 -c 'import json,sys; n=sys.argv[1]; print(next((a["id"] for a in json.load(sys.stdin)["assets"] if a["name"]==n), ""))' "$name" <<<"$rel")" || return 1
    [ -n "$id" ] || { echo "$TAG has no asset $name" >&2; return 1; }
    [[ "$id" =~ ^[0-9]+$ ]] || { echo "$TAG asset $name has invalid id '$id'" >&2; return 1; }
    https_get ${auth[@]+"${auth[@]}"} -H "Accept: application/octet-stream" -o "$work/$name" \
      "https://api.github.com/repos/$REPO/releases/assets/$id" || return 1
  fi
  is_plain_file "$work/$name" || { echo "$name is not a non-empty regular file" >&2; return 1; }
}

# Sets $cosign to a verifier whose bytes are pinned below. The digests are
# those of the release's signed cosign_checksums.txt; update them with
# COSIGN_VERSION.
setup_cosign() {
  if [ -n "$TEST_COSIGN" ]; then
    cosign="$TEST_COSIGN"
    return
  fi
  local asset want got
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64)
      asset=cosign-linux-amd64 want=51c91de4d1a42872db0067b48518175e8cb08f6c1d53c21bdc8cb1c552f53afe ;;
    Linux-aarch64 | Linux-arm64)
      asset=cosign-linux-arm64 want=c84ae4e7cf6e53144927a255cc74f160d737d916332d2e78eec681ec33b90977 ;;
    Darwin-x86_64)
      asset=cosign-darwin-amd64 want=95e7b4de8ede9874d7e3550e80ba792341490fa6ad33b8dd704dec9fa86943b6 ;;
    Darwin-arm64)
      asset=cosign-darwin-arm64 want=b631fe3891235e5359c0564b789b958862b36cb16ef476954caac7e57c150522 ;;
    # No Windows on Arm build is published; the x64 one runs under emulation.
    MINGW* | MSYS* | CYGWIN*)
      asset=cosign-windows-amd64.exe want=be12bfd0f59136ea1c044edbca976a15b448a931239c58e020edc90dd6721695 ;;
    *) die "no pinned cosign for $(uname -s)-$(uname -m)" ;;
  esac
  cosign="$work/$asset"
  https_get -o "$cosign" "https://github.com/sigstore/cosign/releases/download/v$COSIGN_VERSION/$asset" ||
    die "cannot download cosign $COSIGN_VERSION"
  is_plain_file "$cosign" || die "$asset is not a non-empty regular file"
  got="$(sha256_of "$cosign")"
  [ "$got" = "$want" ] || die "$asset $COSIGN_VERSION: SHA-256 $got does not match the pinned $want"
  chmod 0755 "$cosign"
}

# verify FILE BUNDLE: FILE was signed by REPO's release workflow at TAG.
verify() {
  "$cosign" verify-blob \
    --bundle "$2" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    --certificate-identity "https://github.com/$REPO/.github/workflows/cd-cua-spacesd.yml@refs/tags/$TAG" \
    --certificate-github-workflow-repository "$REPO" \
    --certificate-github-workflow-ref "refs/tags/$TAG" \
    "$1"
}

setup_cosign
for arch in "${arches[@]}"; do
  asset="cua-spacesd-$arch-unknown-linux-musl"
  bundle="$asset.sigstore.json"
  dest="$DEST/cua-spacesd-linux-$arch"
  file="$work/$asset"
  [ ! -d "$dest" ] || [ -L "$dest" ] || die "$dest is a directory"

  download "$bundle" || die "$REPO $TAG: cannot download $bundle; refusing an unsigned cua-spacesd"
  # Verify a private copy, so the bytes installed are the bytes verified.
  verified=""
  if is_plain_file "$dest"; then
    cp "$dest" "$file"
    if verify "$file" "$work/$bundle"; then
      verified=cached
    else
      # Remove the rejected copy so a read-only (0444/0555) cache cannot block re-download.
      rm -f "${file:?}"
      echo "$dest does not verify as $TAG; downloading it again" >&2
    fi
  fi
  if [ -z "$verified" ]; then
    download "$asset" || die "$REPO $TAG: cannot download $asset"
    # Retried because cosign reads Sigstore's trust root over the network.
    retry verify "$file" "$work/$bundle" ||
      die "$asset has no valid Sigstore signature from $REPO cd-cua-spacesd.yml at $TAG; not installing it"
    verified=downloaded
  fi

  chmod 0755 "$file"
  # `mv` onto a symlink to a directory would move into that directory.
  [ ! -L "$dest" ] || rm -f "${dest:?}"
  mv -f "$file" "$dest"
  echo "bundled $dest (cua-spacesd $VERSION, $verified, signature verified, sha256 $(sha256_of "$dest"))"
done
