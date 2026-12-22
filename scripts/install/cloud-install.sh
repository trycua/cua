#!/bin/sh
# Cua Cloud CLI preview installer (macOS and Linux).
#
#   curl --proto '=https' --tlsv1.2 -fsSL https://cua.ai/cloud/install.sh | sh
#   curl --proto '=https' --tlsv1.2 -fsSL https://cua.ai/cloud/install.sh | sh -s -- --as cua-preview
#   curl --proto '=https' --tlsv1.2 -fsSL https://cua.ai/cloud/install.sh | sh -s -- --version 1.0.0-preview.1
#
# Installs the standalone Cua Cloud CLI binary (`cua`) for Dedicated macOS
# environments from the rolling `cua-cloud-preview-latest` release manifest
# (`cloud-cli-manifest.json`) or a specific `cua-cloud-v<version>` release.
# Always verifies SHA-256 against both the manifest and `SHA256SUMS`, and
# verifies the keyless Sigstore (cosign) bundle whenever `cosign` is installed.
#
# Options:
#   --prefix DIR         install directory for the binary (default: ~/.local/bin)
#   --as NAME            installed binary filename (default: cua)
#   --version VERSION    install this preview release (e.g. 1.0.0-preview.1)
#   --require-signature  fail unless a cosign signature verifies
#   -v, --verbose        print manifest, download, and verification details
#   --dry-run            print planned actions without changing files
#   -h, --help           show this help
#
# Environment (for testing and mirrors):
#   CUA_CLOUD_INSTALL_REPO          GitHub repo (default: trycua/cua)
#   CUA_CLOUD_INSTALL_BASE_URL      release download base URL
#   CUA_CLOUD_INSTALL_MANIFEST_URL  explicit cloud-cli-manifest.json URL
#   CUA_CLOUD_INSTALL_OS            override OS detection (darwin|linux)
#   CUA_CLOUD_INSTALL_ARCH          override CPU architecture detection (x64|arm64)
#   CUA_CLOUD_INSTALL_SYSTEM_BIN    override /usr/local/bin for shadow detection
set -eu

REPO="${CUA_CLOUD_INSTALL_REPO:-trycua/cua}"
LATEST_TAG="cua-cloud-preview-latest"
COSIGN_ISSUER="https://token.actions.githubusercontent.com"

prefix=""
prefix_set=0
as_name="cua"
version=""
require_sig=0
verbose=0
dry_run=0
tmp=""
stage_file=""

say() { printf '%s\n' "$*"; }
info() { [ "$verbose" = 0 ] || printf 'cua-cloud-install: %s\n' "$*"; }
warn() { printf 'cua-cloud-install: warning: %s\n' "$*" >&2; }
die() {
    printf 'cua-cloud-install: error: %s\n' "$*" >&2
    exit 1
}
has() { command -v "$1" >/dev/null 2>&1; }

usage() {
    sed -n '2,/^set -eu/p' "$0" 2>/dev/null | sed -e '$d' -e 's/^# \{0,1\}//' || true
}

cleanup() {
    if [ -n "$stage_file" ] && [ -e "$stage_file" ]; then
        case "$stage_file" in
        */.*.tmp.*) rm -f -- "$stage_file" 2>/dev/null || true ;;
        esac
    fi
    if [ -n "$tmp" ] && [ -d "$tmp" ]; then
        case "$tmp" in
        */cua-cloud-install.*) rm -rf -- "$tmp" 2>/dev/null || true ;;
        esac
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

parse_args() {
    while [ $# -gt 0 ]; do
        case "$1" in
        --prefix)
            [ $# -ge 2 ] || die "--prefix needs a directory"
            prefix="$2"
            prefix_set=1
            shift
            ;;
        --prefix=*)
            prefix="${1#--prefix=}"
            prefix_set=1
            ;;
        --as)
            [ $# -ge 2 ] || die "--as needs a binary name"
            as_name="$2"
            shift
            ;;
        --as=*) as_name="${1#--as=}" ;;
        --version)
            [ $# -ge 2 ] || die "--version needs a version"
            version="$2"
            shift
            ;;
        --version=*) version="${1#--version=}" ;;
        --require-signature) require_sig=1 ;;
        -v | --verbose) verbose=1 ;;
        --dry-run) dry_run=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *) die "unknown option: $1 (see --help)" ;;
        esac
        shift
    done

    case "$REPO" in
    *[!A-Za-z0-9._/-]* | "" | */*/* | /* | */) die "invalid CUA_CLOUD_INSTALL_REPO: $REPO" ;;
    */*) ;;
    *) die "invalid CUA_CLOUD_INSTALL_REPO: $REPO" ;;
    esac

    case "$as_name" in
    "" | .* | -* | */* | *..* | *[!A-Za-z0-9._-]*)
        die "--as must be a plain filename using letters, digits, dots, underscores, or hyphens, not '$as_name'"
        ;;
    esac
    if [ "${#as_name}" -gt 63 ]; then
        die "--as name is too long (max 63 characters)"
    fi

    version="${version#cua-cloud-v}"
    version="${version#v}"
    if [ -n "$version" ]; then
        printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$' ||
            die "--version must look like 1.0.0-preview.1, not '$version'"
    fi

    if [ -n "$prefix" ]; then
        case "$prefix" in
        /*) ;;
        *) prefix="$(pwd)/$prefix" ;;
        esac
    elif [ "$prefix_set" = 1 ]; then
        die "--prefix needs a non-empty directory"
    else
        [ -n "${HOME:-}" ] || die "HOME is not set; pass --prefix DIR"
        prefix="$HOME/.local/bin"
    fi
    # Strip trailing slashes while keeping root intact.
    while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do
        prefix="${prefix%/}"
    done
}

detect_platform() {
    os="${CUA_CLOUD_INSTALL_OS:-$(uname -s)}"
    arch="${CUA_CLOUD_INSTALL_ARCH:-$(uname -m)}"
    case "$os" in
    Darwin | darwin | macos) os=darwin ;;
    Linux | linux) os=linux ;;
    MINGW* | MSYS* | CYGWIN* | Windows_NT | windows)
        die "on Windows, run: irm https://cua.ai/cloud/install.ps1 | iex"
        ;;
    *) die "unsupported OS: $os" ;;
    esac
    case "$arch" in
    x86_64 | amd64 | x64) arch=x64 ;;
    arm64 | aarch64 | armv8*) arch=arm64 ;;
    *) die "unsupported CPU architecture: $arch" ;;
    esac
    if [ "$os" = darwin ] && [ "$arch" = x64 ] && [ -z "${CUA_CLOUD_INSTALL_ARCH:-}" ]; then
        if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
            arch=arm64
        fi
    fi
    if [ "$os" = linux ] && [ -z "${CUA_CLOUD_INSTALL_OS:-}" ] && has ldd; then
        if ldd --version 2>&1 | grep -qi musl; then
            warn "musl libc detected; the Cua Cloud CLI needs glibc 2.31 or newer"
        fi
    fi
    platform="$os-$arch"
}

check_url() {
    case "$1" in
    *[[:space:]]* | http://*@* | https://*@*)
        die "refusing a malformed download URL: $1"
        ;;
    https://*) ;;
    http://127.0.0.1[:/]* | http://localhost[:/]* | http://\[::1\][:/]*) ;;
    file://*)
        case "${manifest_url:-}" in
        file://*) ;;
        *) die "refusing a file:// URL from a remote manifest: $1" ;;
        esac
        ;;
    *) die "refusing a non-HTTPS download: $1" ;;
    esac
}

fetch() { # url dest
    check_url "$1"
    case "$1" in
    file://*)
        src_path="${1#file://}"
        [ -f "$src_path" ] || die "could not read $1"
        cp -- "$src_path" "$2" || die "could not read $1"
        return 0
        ;;
    esac
    if has curl; then
        case "$1" in
        https://*)
            curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1" ||
                die "download failed: $1"
            ;;
        *)
            curl --proto '=https,http' --proto-redir '=https,http' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1" ||
                die "download failed: $1"
            ;;
        esac
    elif has wget; then
        case "$1" in
        https://*)
            wget -q --https-only --secure-protocol=TLSv1_2 -O "$2" "$1" ||
                die "download failed: $1"
            ;;
        *)
            wget -q -O "$2" "$1" || die "download failed: $1"
            ;;
        esac
    else
        die "need curl or wget to download"
    fi
}

to_lower() { printf '%s' "$1" | tr '[:upper:]' '[:lower:]'; }

is_sha256() {
    [ "${#1}" = 64 ] || return 1
    case "$1" in
    *[!0-9a-fA-F]*) return 1 ;;
    esac
    return 0
}

sha256_of() {
    if has sha256sum; then
        sha256sum "$1" | cut -d' ' -f1 | tr '[:upper:]' '[:lower:]'
    elif has shasum; then
        shasum -a 256 "$1" | cut -d' ' -f1 | tr '[:upper:]' '[:lower:]'
    elif has openssl; then
        openssl dgst -sha256 "$1" | sed 's/.*= *//' | tr '[:upper:]' '[:lower:]'
    else
        die "need sha256sum, shasum, or openssl to verify downloads"
    fi
}

lookup_sha256sums() { # sums_file filename
    awk -v target="$2" '
        length($1) == 64 && $1 ~ /^[0-9A-Fa-f]+$/ {
            digest = tolower($1)
            line = $0
            sub(/^[^ \t]+[ \t]+/, "", line)
            sub(/^\*/, "", line)
            sub(/\r$/, "", line)
            if (line == target) {
                print digest
                found = 1
                exit 0
            }
        }
        END { if (!found) exit 1 }
    ' "$1"
}

json_field() { # line key
    printf '%s\n' "$1" | sed -n "s/.*\"$2\" *: *\"\\([^\"]*\\)\".*/\\1/p"
}

manifest_entry() {
    grep '"component" *: *"cloud-cli"' "$manifest" |
        grep "\"platform\" *: *\"$platform\"" |
        grep '"kind" *: *"tar\.gz"' | head -n 1 || true
}

resolve_url() { # value
    case "$1" in
    *://*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$manifest_dir" "$1" ;;
    esac
}

load_manifest() {
    base_url="${CUA_CLOUD_INSTALL_BASE_URL:-https://github.com/$REPO/releases/download}"
    while [ "$base_url" != "/" ] && [ "${base_url%/}" != "$base_url" ]; do
        base_url="${base_url%/}"
    done
    if [ -n "${CUA_CLOUD_INSTALL_MANIFEST_URL:-}" ]; then
        manifest_url="$CUA_CLOUD_INSTALL_MANIFEST_URL"
    elif [ -n "$version" ]; then
        manifest_url="$base_url/cua-cloud-v$version/cloud-cli-manifest.json"
    else
        manifest_url="$base_url/$LATEST_TAG/cloud-cli-manifest.json"
    fi
    info "platform $platform, manifest $manifest_url"
    manifest="$tmp/cloud-cli-manifest.json"
    fetch "$manifest_url" "$manifest"
    grep -q '"schema" *: *1' "$manifest" || die "unsupported release manifest at $manifest_url"
    manifest_dir="${manifest_url%/*}"
}

verify_cosign() { # file entry entry_version name
    bundle="$(json_field "$2" cosign_bundle)"
    if [ -n "$bundle" ] && has cosign; then
        bundle_url="$(resolve_url "$bundle")"
        bundle_file="$1.sigstore.json"
        info "downloading signature bundle $bundle_url"
        fetch "$bundle_url" "$bundle_file"
        identity="https://github.com/$REPO/.github/workflows/cd-cua-cloud-cli.yml@refs/tags/cua-cloud-v$3"
        cosign verify-blob --bundle "$bundle_file" \
            --certificate-identity "$identity" \
            --certificate-oidc-issuer "$COSIGN_ISSUER" \
            "$1" >/dev/null 2>&1 || die "cosign signature check failed for $4"
        info "verified cosign signature for $4"
        return 0
    fi
    if [ "$require_sig" = 1 ]; then
        die "no verifiable cosign signature for $4 (install cosign and ensure the release includes a cosign bundle)"
    fi
    if [ -n "$bundle" ]; then
        info "cosign is not installed; skipping signature verification (SHA-256 verified; pass --require-signature to require cosign)"
    else
        info "manifest lists no cosign bundle for $4; SHA-256 verified"
    fi
}

check_archive_entries() { # tarball
    entries="$(tar -tzf "$1" 2>/dev/null)" || die "could not inspect archive ${1##*/}"
    [ -n "$entries" ] || die "archive ${1##*/} is empty"
    if printf '%s\n' "$entries" | grep -Eq '(^/|^\.\.$|^\.\./|/\.\./|/\.\.$)'; then
        die "refusing archive ${1##*/} with unsafe path entry"
    fi
    listing="$(tar -tvzf "$1" 2>/dev/null)" || die "could not inspect archive ${1##*/}"
    [ -n "$listing" ] || die "archive ${1##*/} is empty"
    if printf '%s\n' "$listing" | grep -Evq '^[-d]'; then
        die "refusing archive ${1##*/} with unsupported entry type"
    fi
}

read_cua_version() { # path
    [ -x "$1" ] || return 0
    "$1" --version 2>/dev/null </dev/null | sed -n '1s/^cua[[:space:]][[:space:]]*\([^[:space:]]*\).*/\1/p' || true
}

maybe_migrate_legacy() { # target
    [ "$as_name" = cua ] || return 0
    [ -e "$1" ] || [ -L "$1" ] || return 0
    existing_ver="$(read_cua_version "$1")"
    case "$existing_ver" in
    0.*)
        spaces_target="$prefix/cua-spaces"
        if [ -e "$spaces_target" ] || [ -L "$spaces_target" ]; then
            warn "found legacy cua $existing_ver at $1, but $spaces_target already exists; replacing $1 without moving it"
        elif [ "$dry_run" = 1 ]; then
            say "[dry-run] mv $1 -> $spaces_target (legacy cua $existing_ver)"
        else
            mv -- "$1" "$spaces_target"
            say "Moved legacy cua $existing_ver to $spaces_target"
        fi
        ;;
    1.* | [2-9].* | [1-9][0-9]*)
        info "existing $1 is cua $existing_ver; replacing in place"
        ;;
    esac
}

strip_trailing_slash() {
    p="$1"
    while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do
        p="${p%/}"
    done
    printf '%s' "$p"
}

path_has() { # dir
    want="$(strip_trailing_slash "$1")"
    rest="${PATH:-}:"
    while [ -n "$rest" ]; do
        seg="${rest%%:*}"
        rest="${rest#*:}"
        [ -n "$seg" ] || continue
        if [ "$(strip_trailing_slash "$seg")" = "$want" ]; then
            return 0
        fi
    done
    return 1
}

path_shadows() { # shadow_dir installed_dir
    sdir="$(strip_trailing_slash "$1")"
    idir="$(strip_trailing_slash "$2")"
    [ "$sdir" != "$idir" ] || return 1
    rest="${PATH:-}:"
    while [ -n "$rest" ]; do
        seg="${rest%%:*}"
        rest="${rest#*:}"
        [ -n "$seg" ] || continue
        cur="$(strip_trailing_slash "$seg")"
        if [ "$cur" = "$sdir" ]; then
            return 0
        fi
        if [ "$cur" = "$idir" ]; then
            return 1
        fi
    done
    return 1
}

read_symlink() { # path
    if has readlink; then
        readlink "$1" 2>/dev/null || true
    else
        # shellcheck disable=SC2012 # POSIX fallback when readlink is absent.
        ls -ld -- "$1" 2>/dev/null | sed -n 's/.* -> //p' || true
    fi
}

is_root_owned() { # path
    owner=""
    if has stat; then
        owner="$(stat -f %u "$1" 2>/dev/null || stat -c %u "$1" 2>/dev/null || true)"
    fi
    [ "$owner" = 0 ]
}

check_shadow_symlink() { # target
    [ "$as_name" = cua ] || return 0
    sys_bin="${CUA_CLOUD_INSTALL_SYSTEM_BIN:-/usr/local/bin}"
    sys_bin="$(strip_trailing_slash "$sys_bin")"
    sys_cua="$sys_bin/cua"
    [ "$sys_cua" != "$1" ] || return 0
    [ -L "$sys_cua" ] || return 0
    link_target="$(read_symlink "$sys_cua")"
    case "$link_target" in
    *"/Cua Spaces.app/"* | "Cua Spaces.app/"*) ;;
    *) return 0 ;;
    esac
    if ! path_shadows "$sys_bin" "$prefix"; then
        return 0
    fi
    if [ "$(id -u)" != 0 ] && { is_root_owned "$sys_cua" || [ ! -w "$sys_bin" ]; }; then
        warn "$sys_cua (points to $link_target) shadows $1. Remove it with: sudo rm $sys_cua"
    else
        warn "$sys_cua (points to $link_target) shadows $1. Remove it with: rm $sys_cua"
    fi
}

main() {
    parse_args "$@"
    detect_platform

    tmp_base="$(strip_trailing_slash "${TMPDIR:-/tmp}")"
    tmp="$(mktemp -d "$tmp_base/cua-cloud-install.XXXXXXXXXX" 2>/dev/null || mktemp -d "$tmp_base/cua-cloud-install.XXXXXX")"
    [ -n "$tmp" ] && [ -d "$tmp" ] || die "could not create temporary directory"

    load_manifest

    entry="$(manifest_entry)"
    [ -n "$entry" ] || die "no cloud-cli tar.gz artifact for $platform in $manifest_url"
    name="$(json_field "$entry" name)"
    raw_url="$(json_field "$entry" url)"
    manifest_sum="$(to_lower "$(json_field "$entry" sha256)")"
    entry_version="$(json_field "$entry" version)"

    [ -n "$name" ] && [ -n "$raw_url" ] && [ -n "$manifest_sum" ] && [ -n "$entry_version" ] ||
        die "incomplete manifest entry for $platform"
    case "$name" in
    "" | .* | -* | */* | *..* | *[!A-Za-z0-9._-]*) die "bad artifact name in manifest: $name" ;;
    esac
    case "$entry_version" in
    *[!0-9A-Za-z.+-]*) die "bad version in manifest: $entry_version" ;;
    esac
    if [ -n "$version" ] && [ "$entry_version" != "$version" ]; then
        die "manifest lists version $entry_version, expected $version"
    fi
    is_sha256 "$manifest_sum" || die "invalid sha256 in manifest for $name"

    url="$(resolve_url "$raw_url")"
    target="$prefix/$as_name"

    if [ "$dry_run" = 1 ]; then
        say "[dry-run] download $url (sha256 $manifest_sum)"
        maybe_migrate_legacy "$target"
        say "[dry-run] install $as_name $entry_version -> $target"
        check_shadow_symlink "$target"
        return 0
    fi

    artifact="$tmp/$name"
    info "downloading $name"
    fetch "$url" "$artifact"

    sums_url="${url%/*}/SHA256SUMS"
    sums_file="$tmp/SHA256SUMS"
    info "downloading SHA256SUMS"
    fetch "$sums_url" "$sums_file"
    sums_sum="$(lookup_sha256sums "$sums_file" "$name")" ||
        die "SHA256SUMS does not list $name; nothing was installed"
    if [ "$sums_sum" != "$manifest_sum" ]; then
        die "checksum mismatch for $name between manifest and SHA256SUMS; nothing was installed"
    fi

    actual="$(sha256_of "$artifact")"
    if [ "$actual" != "$sums_sum" ]; then
        die "checksum mismatch for $name (expected $sums_sum, got $actual); nothing was installed"
    fi
    info "verified sha256 for $name"

    verify_cosign "$artifact" "$entry" "$entry_version" "$name"

    check_archive_entries "$artifact"
    mkdir -p "$tmp/cli"
    tar -xzf "$artifact" -C "$tmp/cli" || die "could not unpack $name"
    src="$(find "$tmp/cli" -maxdepth 2 -type f -name cua | head -n 1)"
    [ -n "$src" ] && [ ! -L "$src" ] || die "no cua binary inside $name"

    mkdir -p "$prefix" || die "cannot create $prefix (pass --prefix DIR to choose another directory)"
    stage_file="$prefix/.$as_name.tmp.$$"
    cp -- "$src" "$stage_file"
    chmod 0755 "$stage_file"

    maybe_migrate_legacy "$target"
    mv -f -- "$stage_file" "$target"
    stage_file=""

    say "Installed $as_name $entry_version to $target"
    check_shadow_symlink "$target"
    if ! path_has "$prefix"; then
        say "Add $prefix to your PATH to run $as_name from any shell:"
        # shellcheck disable=SC2016
        say "  export PATH=\"$prefix:\$PATH\""
    fi
    say "Next: run \"$as_name login\" to sign in to Cua Cloud."
}

main "$@"
