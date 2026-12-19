#!/bin/sh
# Hermetic POSIX-sh tests for cloud-install.sh.
# Uses file:// URLs and a curl shim (no network, no background processes).
#
#   sh scripts/install/tests/cloud-install.test.sh
#   CUA_CLOUD_TEST_SHELL=dash sh scripts/install/tests/cloud-install.test.sh
set -u

here="$(cd "$(dirname "$0")" && pwd)"
installer="$here/../cloud-install.sh"
manifest_lib="$here/.."
sh_bin="${CUA_CLOUD_TEST_SHELL:-sh}"

tmp_base="${TMPDIR:-/tmp}"
tmp_base="${tmp_base%/}"
work="$(mktemp -d "$tmp_base/cua-cloud-install-test.XXXXXXXXXX" 2>/dev/null || mktemp -d "$tmp_base/cua-cloud-install-test.XXXXXX")"
pass=0
fail=0
seq_num=0
locked_dirs=""

cleanup() {
    if [ -n "$locked_dirs" ]; then
        rest="$locked_dirs:"
        while [ -n "$rest" ]; do
            d="${rest%%:*}"
            rest="${rest#*:}"
            [ -n "$d" ] && [ -d "$d" ] && chmod 0755 "$d" 2>/dev/null || true
        done
    fi
    if [ -n "$work" ] && [ -d "$work" ]; then
        case "$work" in
        */cua-cloud-install-test.*) rm -rf -- "$work" 2>/dev/null || true ;;
        esac
    fi
}
trap cleanup EXIT INT TERM

ok() {
    pass=$((pass + 1))
    printf 'ok   %s\n' "$1"
}

not_ok() {
    fail=$((fail + 1))
    printf 'FAIL %s\n' "$1"
    if [ -f "$work/out" ]; then
        sed 's/^/     | /' "$work/out"
    fi
}

check() { # name command...
    name="$1"
    shift
    if "$@"; then ok "$name"; else not_ok "$name"; fi
}

# Build a clean PATH without cosign so host cosign never interferes.
clean_bin="$work/clean-bin"
mkdir -p "$clean_bin"
rest="$PATH:"
while [ -n "$rest" ]; do
    dir="${rest%%:*}"
    rest="${rest#*:}"
    [ -n "$dir" ] && [ -d "$dir" ] || continue
    for f in "$dir"/*; do
        [ -x "$f" ] || continue
        base="${f##*/}"
        [ "$base" = cosign ] && continue
        [ -e "$clean_bin/$base" ] || ln -s "$f" "$clean_bin/$base"
    done
done

# ------------------------------------------------------------ fake releases

ver1="1.0.0-preview.1"
ver2="1.0.0-preview.2"
release_root="$work/releases"
tag1="$release_root/cua-cloud-v$ver1"
tag2="$release_root/cua-cloud-v$ver2"
rolling="$release_root/cua-cloud-preview-latest"
mkdir -p "$tag1" "$tag2" "$rolling" "$work/stage"

build_release() { # version tag_dir
    rver="$1"
    rdir="$2"
    for platform in darwin-arm64 darwin-x64 linux-x64 linux-arm64; do
        sdir="$work/stage/$rver-$platform"
        mkdir -p "$sdir"
        cat >"$sdir/cua" <<EOF
#!/bin/sh
if [ "\${1:-}" = --version ]; then
    printf 'cua %s\n' "$rver"
    exit 0
fi
printf 'platform=%s version=%s\n' "$platform" "$rver"
EOF
        chmod 0755 "$sdir/cua"
        tar -czf "$rdir/cua-cloud-$rver-$platform.tar.gz" -C "$sdir" cua
        printf 'valid-bundle-for:%s\n' "cua-cloud-v$rver" >"$rdir/cua-cloud-$rver-$platform.tar.gz.sigstore.json"
    done
    (cd "$rdir" && if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -- "cua-cloud-$rver-"*.tar.gz | sort -k2 >SHA256SUMS
    else
        shasum -a 256 "cua-cloud-$rver-"*.tar.gz | sort -k2 >SHA256SUMS
    fi)
}

write_manifest() { # version tag_dir base_url out_file
    python3 - "$manifest_lib" "$1" "$2" "$3" "$4" <<'PY'
import sys
from pathlib import Path

sys.path.insert(0, sys.argv[1])
import release_manifest as rm

version, tag_dir, base_url, out_file = sys.argv[2], Path(sys.argv[3]), sys.argv[4], Path(sys.argv[5])
artifacts = []
for platform in ("darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64"):
    name = f"cua-cloud-{version}-{platform}.tar.gz"
    path = tag_dir / name
    if not path.is_file():
        continue
    entry = {
        "component": "cloud-cli",
        "platform": platform,
        "kind": "tar.gz",
        "version": version,
        "name": name,
        "url": rm.url_for(base_url, name) if base_url else name,
        "sha256": rm.sha256(path),
        "size": path.stat().st_size,
    }
    bundle = tag_dir / f"{name}.sigstore.json"
    if bundle.is_file():
        entry["cosign_bundle"] = rm.url_for(base_url, bundle.name) if base_url else bundle.name
    artifacts.append(entry)

manifest = {
    "schema": rm.SCHEMA,
    "repo": "trycua/cua",
    "versions": {"cloud-cli": version},
    "artifacts": artifacts,
}
out_file.write_text(rm.render(manifest), encoding="utf-8")
PY
}

build_release "$ver1" "$tag1"
build_release "$ver2" "$tag2"

file_base="file://$release_root"
https_base="https://github.com/trycua/cua/releases/download"

write_manifest "$ver1" "$tag1" "" "$tag1/cloud-cli-manifest.json"
write_manifest "$ver1" "$tag1" "$file_base/cua-cloud-v$ver1" "$rolling/cloud-cli-manifest.json"
write_manifest "$ver2" "$tag2" "" "$tag2/cloud-cli-manifest.json"

# Second mirror tree using https:// URLs for the curl shim test.
https_root="$work/https-releases"
mkdir -p "$https_root/cua-cloud-v$ver1" "$https_root/cua-cloud-preview-latest"
cp "$tag1"/* "$https_root/cua-cloud-v$ver1/"
write_manifest "$ver1" "$https_root/cua-cloud-v$ver1" "$https_base/cua-cloud-v$ver1" \
    "$https_root/cua-cloud-preview-latest/cloud-cli-manifest.json"
write_manifest "$ver1" "$https_root/cua-cloud-v$ver1" "$https_base/cua-cloud-v$ver1" \
    "$https_root/cua-cloud-v$ver1/cloud-cli-manifest.json"

# ------------------------------------------------------------ shims

curl_shim_dir="$work/curl-shim"
mkdir -p "$curl_shim_dir"
cat >"$curl_shim_dir/curl" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$FAKE_CURL_LOG"
out=""
url=""
proto=""
proto_redir=""
tls12=0
while [ $# -gt 0 ]; do
    case "$1" in
    -o) out="$2"; shift 2 ;;
    --proto) proto="$2"; shift 2 ;;
    --proto-redir) proto_redir="$2"; shift 2 ;;
    --retry) shift 2 ;;
    --tlsv1.2) tls12=1; shift ;;
    -*) shift ;;
    *) url="$1"; shift ;;
    esac
done
if [ "$proto" != "=https" ] || [ "$proto_redir" != "=https" ] || [ "$tls12" != 1 ]; then
    echo "curl shim: expected --proto =https --proto-redir =https --tlsv1.2" >&2
    exit 90
fi
prefix="https://github.com/trycua/cua/releases/download/"
case "$url" in
"$prefix"*) rel="${url#"$prefix"}" ;;
*) echo "curl shim: unexpected url $url" >&2; exit 22 ;;
esac
src="$FAKE_CURL_ROOT/$rel"
[ -f "$src" ] || exit 22
cp -- "$src" "$out"
EOF
chmod 0755 "$curl_shim_dir/curl"

cosign_dir="$work/cosign-bin"
mkdir -p "$cosign_dir"
cat >"$cosign_dir/cosign" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$FAKE_COSIGN_LOG"
bundle=""
ident=""
issuer=""
while [ $# -gt 0 ]; do
    case "$1" in
    verify-blob) shift ;;
    --bundle) bundle="$2"; shift 2 ;;
    --certificate-identity) ident="$2"; shift 2 ;;
    --certificate-oidc-issuer) issuer="$2"; shift 2 ;;
    *) shift ;;
    esac
done
[ "${FAKE_COSIGN_FAIL:-0}" = 0 ] || exit 1
[ "$issuer" = "https://token.actions.githubusercontent.com" ] || exit 1
[ "$ident" = "$FAKE_COSIGN_WANT_IDENTITY" ] || exit 1
grep -Fx "$FAKE_COSIGN_WANT_BUNDLE" "$bundle" >/dev/null 2>&1
EOF
chmod 0755 "$cosign_dir/cosign"

# ------------------------------------------------------------ runner

run_inst() { # [ENV=VAL ...] -- [ARGS...]
    seq_num=$((seq_num + 1))
    home="$work/home-$seq_num"
    mkdir -p "$home"
    envs=""
    while [ $# -gt 0 ] && [ "$1" != -- ]; do
        envs="$envs $1"
        shift
    done
    [ "${1:-}" = -- ] && shift
    # shellcheck disable=SC2086
    env -i PATH="$clean_bin" HOME="$home" TMPDIR="$work" \
        CUA_CLOUD_INSTALL_BASE_URL="$file_base" \
        CUA_CLOUD_INSTALL_OS=linux CUA_CLOUD_INSTALL_ARCH=x86_64 \
        CUA_CLOUD_INSTALL_SYSTEM_BIN="$work/no-sys-bin" \
        $envs \
        "$sh_bin" "$installer" "$@" </dev/null >"$work/out" 2>&1
    status=$?
    return 0
}

make_stub_cua() { # path version
    mkdir -p "$(dirname "$1")"
    cat >"$1" <<EOF
#!/bin/sh
if [ "\${1:-}" = --version ]; then
    printf 'cua %s\n' "$2"
    exit 0
fi
printf 'stub %s\n' "$2"
EOF
    chmod 0755 "$1"
}

has_out() { grep -q "$1" "$work/out"; }
has_out_fixed() { grep -qF "$1" "$work/out"; }

# ------------------------------------------------------------ tests

run_inst -- --prefix "$work/p1"
check "file:// rolling install: exits 0" [ "$status" = 0 ]
check "file:// rolling install: installs executable cua" [ -x "$work/p1/cua" ]
check "file:// rolling install: reports expected version" sh -c "[ \"\$('$work/p1/cua' --version)\" = 'cua $ver1' ]"
check "file:// rolling install: selects linux-x64 build" sh -c "'$work/p1/cua' | grep -q 'platform=linux-x64'"
check "file:// rolling install: leaves no staging file behind" sh -c "! ls -a '$work/p1' | grep -q '\.tmp\.'"
check "file:// rolling install: prints PATH hint when prefix not on PATH" has_out "Add $work/p1 to your PATH"

curl_log="$work/curl.log"
run_inst PATH="$curl_shim_dir:$clean_bin" CUA_CLOUD_INSTALL_BASE_URL="$https_base" \
    FAKE_CURL_ROOT="$https_root" FAKE_CURL_LOG="$curl_log" \
    -- --prefix "$work/p-curl"
check "https curl shim install: exits 0 and enforces TLS 1.2 + HTTPS" sh -c "[ $status = 0 ] && [ \"\$('$work/p-curl/cua' --version)\" = 'cua $ver1' ] && grep -q -- '--proto =https --proto-redir =https --tlsv1.2 -fsSL' '$curl_log'"
check "https curl shim install: fetches rolling manifest, archive, and SHA256SUMS" sh -c "grep -q 'cua-cloud-preview-latest/cloud-cli-manifest.json' '$curl_log' && grep -q 'cua-cloud-v$ver1/cua-cloud-$ver1-linux-x64.tar.gz' '$curl_log' && grep -q 'cua-cloud-v$ver1/SHA256SUMS' '$curl_log'"

run_inst --
check "default prefix: installs to ~/.local/bin/cua" sh -c "[ $status = 0 ] && [ -x '$home/.local/bin/cua' ] && [ \"\$('$home/.local/bin/cua' --version)\" = 'cua $ver1' ]"

run_inst -- --version "$ver1" --prefix "$work/p-ver"
check "--version installs exact preview release" sh -c "[ $status = 0 ] && [ \"\$('$work/p-ver/cua' --version)\" = 'cua $ver1' ]"

run_inst -- --version "cua-cloud-v$ver2" --prefix "$work/p-ver2"
check "--version strips cua-cloud-v prefix" sh -c "[ $status = 0 ] && [ \"\$('$work/p-ver2/cua' --version)\" = 'cua $ver2' ]"

run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="$file_base/cua-cloud-v$ver1/cloud-cli-manifest.json" \
    -- --version "$ver2" --prefix "$work/p-ver-mismatch"
check "--version rejects mismatched manifest version" sh -c "[ $status != 0 ] && grep -q 'expected $ver2' '$work/out' && [ ! -e '$work/p-ver-mismatch/cua' ]"

run_inst -- --version latest --prefix "$work/p-bad-ver"
check "--version rejects invalid format" sh -c "[ $status != 0 ] && grep -q 'must look like' '$work/out'"

run_inst -- --prefix ""
check "--prefix rejects empty string" sh -c "[ $status != 0 ] && grep -q 'non-empty directory' '$work/out'"

# SHA-256 tamper failure must abort without moving existing 0.31.28 binary.
tamper="$release_root/tamper"
mkdir -p "$tamper"
cp "$tag1"/* "$tamper/"
printf 'corrupted-bytes\n' >>"$tamper/cua-cloud-$ver1-linux-x64.tar.gz"
make_stub_cua "$work/p-tamper/cua" "0.31.28"
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$tamper/cloud-cli-manifest.json" \
    -- --prefix "$work/p-tamper"
check "SHA-256 tamper: fails with checksum mismatch" sh -c "[ $status != 0 ] && grep -q 'checksum mismatch' '$work/out'"
check "SHA-256 tamper: leaves existing 0.31.28 cua intact" sh -c "[ \"\$('$work/p-tamper/cua' --version)\" = 'cua 0.31.28' ] && [ ! -e '$work/p-tamper/cua-spaces' ]"

# Manifest vs SHA256SUMS disagreement must abort.
mismatch="$release_root/mismatch"
mkdir -p "$mismatch"
cp "$tag1"/* "$mismatch/"
sed 's/^[0-9a-f]\{8\}/00000000/' "$tag1/SHA256SUMS" >"$mismatch/SHA256SUMS"
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$mismatch/cloud-cli-manifest.json" \
    -- --prefix "$work/p-mismatch"
check "manifest vs SHA256SUMS mismatch: aborts" sh -c "[ $status != 0 ] && grep -q 'between manifest and SHA256SUMS' '$work/out' && [ ! -e '$work/p-mismatch/cua' ]"

# Missing entry in SHA256SUMS must abort.
nosum="$release_root/nosum"
mkdir -p "$nosum"
cp "$tag1"/* "$nosum/"
grep -v 'linux-x64' "$tag1/SHA256SUMS" >"$nosum/SHA256SUMS"
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$nosum/cloud-cli-manifest.json" \
    -- --prefix "$work/p-nosum"
check "missing SHA256SUMS entry: aborts" sh -c "[ $status != 0 ] && grep -q 'does not list' '$work/out' && [ ! -e '$work/p-nosum/cua' ]"

# URL hygiene checks.
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="http://example.invalid/cloud-cli-manifest.json" -- --prefix "$work/p-http"
check "plain HTTP manifest URL is refused" sh -c "[ $status != 0 ] && grep -q 'non-HTTPS' '$work/out'"

run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="http://127.0.0.1:1@example.invalid/cloud-cli-manifest.json" -- --prefix "$work/p-uinfo"
check "URL with userinfo is refused" sh -c "[ $status != 0 ] && grep -q 'malformed' '$work/out'"

mkdir -p "$https_root/bad-file"
write_manifest "$ver1" "$tag1" "file://$tag1" "$https_root/bad-file/cloud-cli-manifest.json"
run_inst PATH="$curl_shim_dir:$clean_bin" \
    FAKE_CURL_ROOT="$https_root" FAKE_CURL_LOG="$work/curl-bad.log" \
    CUA_CLOUD_INSTALL_MANIFEST_URL="$https_base/bad-file/cloud-cli-manifest.json" \
    -- --prefix "$work/p-remote-file"
check "file:// artifact URL from remote manifest is refused" sh -c "[ $status != 0 ] && grep -q 'remote manifest' '$work/out' && [ ! -e '$work/p-remote-file/cua' ]"

# --as cua-preview side-by-side install must not touch existing 0.31.28 cua.
make_stub_cua "$work/p-as/cua" "0.31.28"
run_inst -- --as cua-preview --prefix "$work/p-as"
check "--as cua-preview: installs cua-preview" sh -c "[ $status = 0 ] && [ \"\$('$work/p-as/cua-preview' --version)\" = 'cua $ver1' ]"
check "--as cua-preview: preserves existing 0.31.28 cua without moving" sh -c "[ \"\$('$work/p-as/cua' --version)\" = 'cua 0.31.28' ] && [ ! -e '$work/p-as/cua-spaces' ]"

run_inst -- --as ../evil --prefix "$work/p-badas"
check "--as rejects path traversal" sh -c "[ $status != 0 ] && grep -q 'plain filename' '$work/out'"

run_inst -- --as -flag --prefix "$work/p-badas2"
check "--as rejects leading hyphen" sh -c "[ $status != 0 ] && grep -q 'plain filename' '$work/out'"

# Legacy 0.31.28 -> cua-spaces migration when cua-spaces is absent.
make_stub_cua "$work/p-mig/cua" "0.31.28"
run_inst -- --prefix "$work/p-mig"
check "0.31.28 migration: exits 0 and prints migration note" sh -c "[ $status = 0 ] && grep -q 'Moved legacy cua 0.31.28 to $work/p-mig/cua-spaces' '$work/out'"
check "0.31.28 migration: moves old binary to cua-spaces" sh -c "[ \"\$('$work/p-mig/cua-spaces' --version)\" = 'cua 0.31.28' ]"
check "0.31.28 migration: installs new cua 1.0.0-preview.1" sh -c "[ \"\$('$work/p-mig/cua' --version)\" = 'cua $ver1' ]"

# Legacy 0.31.28 when cua-spaces already exists: do not overwrite cua-spaces.
make_stub_cua "$work/p-mig-exists/cua" "0.31.28"
make_stub_cua "$work/p-mig-exists/cua-spaces" "0.31.27"
run_inst -- --prefix "$work/p-mig-exists"
check "0.31.28 with existing cua-spaces: warns and keeps existing cua-spaces" sh -c "[ $status = 0 ] && grep -q 'already exists' '$work/out' && [ \"\$('$work/p-mig-exists/cua-spaces' --version)\" = 'cua 0.31.27' ] && [ \"\$('$work/p-mig-exists/cua' --version)\" = 'cua $ver1' ]"

# 1.0.0-preview.1 preservation: never moved to cua-spaces.
make_stub_cua "$work/p-prev/cua" "$ver1"
run_inst -- --version "$ver2" --prefix "$work/p-prev"
check "1.0.0-preview.1 upgrade: replaces cua in place, never creates cua-spaces" sh -c "[ $status = 0 ] && [ \"\$('$work/p-prev/cua' --version)\" = 'cua $ver2' ] && [ ! -e '$work/p-prev/cua-spaces' ]"

# /usr/local/bin/cua -> Cua Spaces.app shadow warning (non-writable system bin).
sys_bin="$work/sys-bin"
mkdir -p "$sys_bin"
ln -s "/Applications/Cua Spaces.app/Contents/MacOS/cua" "$sys_bin/cua"
chmod 0555 "$sys_bin"
locked_dirs="${locked_dirs:+$locked_dirs:}$sys_bin"

run_inst PATH="$sys_bin:$clean_bin" CUA_CLOUD_INSTALL_SYSTEM_BIN="$sys_bin" \
    -- --prefix "$work/p-shadow"
check "shadow symlink: prints warning mentioning Cua Spaces.app" sh -c "[ $status = 0 ] && grep -q 'Cua Spaces.app' '$work/out' && grep -q 'shadows $work/p-shadow/cua' '$work/out'"
check "shadow symlink: leaves symlink untouched" [ -L "$sys_bin/cua" ]
if [ "$(id -u)" != 0 ]; then
    check "shadow symlink (non-root, read-only dir): prints exact sudo rm command" has_out_fixed "sudo rm $sys_bin/cua"
fi

# When --prefix is ahead of sys_bin on PATH, no shadow warning.
mkdir -p "$work/p-noshadow"
run_inst PATH="$work/p-noshadow:$sys_bin:$clean_bin" CUA_CLOUD_INSTALL_SYSTEM_BIN="$sys_bin" \
    -- --prefix "$work/p-noshadow"
check "prefix ahead on PATH: no shadow warning" sh -c "[ $status = 0 ] && ! grep -q 'shadows' '$work/out'"

# When installing with --as cua-preview, no shadow warning.
run_inst PATH="$sys_bin:$clean_bin" CUA_CLOUD_INSTALL_SYSTEM_BIN="$sys_bin" \
    -- --as cua-preview --prefix "$work/p-shadow-as"
check "--as cua-preview: no shadow warning" sh -c "[ $status = 0 ] && ! grep -q 'shadows' '$work/out'"

# When symlink points somewhere else (not Cua Spaces.app), no shadow warning.
other_sys="$work/other-sys"
mkdir -p "$other_sys"
ln -s "/opt/other/bin/cua" "$other_sys/cua"
run_inst PATH="$other_sys:$clean_bin" CUA_CLOUD_INSTALL_SYSTEM_BIN="$other_sys" \
    -- --prefix "$work/p-shadow-other"
check "unrelated symlink: no shadow warning" sh -c "[ $status = 0 ] && ! grep -q 'shadows' '$work/out'"

# Cosign verification.
want_id="https://github.com/trycua/cua/.github/workflows/cd-cua-cloud-cli.yml@refs/tags/cua-cloud-v$ver1"
run_inst PATH="$cosign_dir:$clean_bin" \
    FAKE_COSIGN_LOG="$work/cosign.log" \
    FAKE_COSIGN_WANT_IDENTITY="$want_id" \
    FAKE_COSIGN_WANT_BUNDLE="valid-bundle-for:cua-cloud-v$ver1" \
    -- --require-signature --prefix "$work/p-cosign-ok"
check "cosign valid: satisfies --require-signature" sh -c "[ $status = 0 ] && [ -x '$work/p-cosign-ok/cua' ]"

run_inst PATH="$cosign_dir:$clean_bin" \
    FAKE_COSIGN_LOG="$work/cosign.log" \
    FAKE_COSIGN_FAIL=1 \
    FAKE_COSIGN_WANT_IDENTITY="$want_id" \
    FAKE_COSIGN_WANT_BUNDLE="valid-bundle-for:cua-cloud-v$ver1" \
    -- --prefix "$work/p-cosign-bad"
check "cosign invalid: aborts without installing" sh -c "[ $status != 0 ] && grep -q 'cosign signature check failed' '$work/out' && [ ! -e '$work/p-cosign-bad/cua' ]"

run_inst -- --require-signature --prefix "$work/p-cosign-missing"
check "--require-signature without cosign: aborts" sh -c "[ $status != 0 ] && grep -q 'no verifiable cosign signature' '$work/out' && [ ! -e '$work/p-cosign-missing/cua' ]"

# Platform mapping.
run_inst CUA_CLOUD_INSTALL_OS=Darwin CUA_CLOUD_INSTALL_ARCH=arm64 -- --prefix "$work/p-mac-arm"
check "Darwin arm64 maps to darwin-arm64" sh -c "[ $status = 0 ] && '$work/p-mac-arm/cua' | grep -q 'platform=darwin-arm64'"

run_inst CUA_CLOUD_INSTALL_OS=Darwin CUA_CLOUD_INSTALL_ARCH=x86_64 -- --prefix "$work/p-mac-x64"
check "Darwin x86_64 maps to darwin-x64" sh -c "[ $status = 0 ] && '$work/p-mac-x64/cua' | grep -q 'platform=darwin-x64'"

run_inst CUA_CLOUD_INSTALL_OS=Linux CUA_CLOUD_INSTALL_ARCH=aarch64 -- --prefix "$work/p-lin-arm"
check "Linux aarch64 maps to linux-arm64" sh -c "[ $status = 0 ] && '$work/p-lin-arm/cua' | grep -q 'platform=linux-arm64'"

run_inst CUA_CLOUD_INSTALL_OS=MINGW64_NT-10.0 --
check "Windows shell points to cloud/install.ps1" sh -c "[ $status != 0 ] && grep -q 'cua.ai/cloud/install.ps1' '$work/out'"

run_inst CUA_CLOUD_INSTALL_ARCH=mips --
check "unsupported arch fails" sh -c "[ $status != 0 ] && grep -q 'unsupported CPU architecture' '$work/out'"

# Archive path traversal rejection.
evil="$release_root/evil"
mkdir -p "$evil"
python3 - "$evil/cua-cloud-$ver1-linux-x64.tar.gz" <<'PY'
import io, sys, tarfile
with tarfile.open(sys.argv[1], "w:gz") as tf:
    data = b"pwn"
    info = tarfile.TarInfo("../evil.txt")
    info.size = len(data)
    tf.addfile(info, io.BytesIO(data))
PY
(cd "$evil" && if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "cua-cloud-$ver1-linux-x64.tar.gz" >SHA256SUMS
else
    shasum -a 256 "cua-cloud-$ver1-linux-x64.tar.gz" >SHA256SUMS
fi)
write_manifest "$ver1" "$evil" "" "$evil/cloud-cli-manifest.json"
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$evil/cloud-cli-manifest.json" \
    -- --prefix "$work/p-evil"
check "archive path traversal: refused" sh -c "[ $status != 0 ] && grep -q 'unsafe path entry' '$work/out' && [ ! -e '$work/p-evil/cua' ]"

# Archive symlink-escape rejection (nothing written outside temp dir).
escape_dir="$work/escape-target"
sym="$release_root/sym"
mkdir -p "$escape_dir" "$sym"
python3 - "$sym/cua-cloud-$ver1-linux-x64.tar.gz" "$escape_dir" <<'PY'
import io, sys, tarfile
with tarfile.open(sys.argv[1], "w:gz") as tf:
    link = tarfile.TarInfo("sub")
    link.type = tarfile.SYMTYPE
    link.linkname = sys.argv[2]
    tf.addfile(link)
    data = b"pwned"
    info = tarfile.TarInfo("sub/pwned.txt")
    info.size = len(data)
    tf.addfile(info, io.BytesIO(data))
PY
(cd "$sym" && if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "cua-cloud-$ver1-linux-x64.tar.gz" >SHA256SUMS
else
    shasum -a 256 "cua-cloud-$ver1-linux-x64.tar.gz" >SHA256SUMS
fi)
write_manifest "$ver1" "$sym" "" "$sym/cloud-cli-manifest.json"
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$sym/cloud-cli-manifest.json" \
    -- --prefix "$work/p-sym"
check "archive symlink escape: refused before extracting" sh -c "[ $status != 0 ] && grep -q 'unsupported entry type' '$work/out' && [ ! -e '$escape_dir/pwned.txt' ] && [ ! -e '$work/p-sym/cua' ]"

# Archive hardlink rejection.
hard="$release_root/hard"
mkdir -p "$hard"
python3 - "$hard/cua-cloud-$ver1-linux-x64.tar.gz" <<'PY'
import io, sys, tarfile
with tarfile.open(sys.argv[1], "w:gz") as tf:
    data = b"#!/bin/sh\n"
    info = tarfile.TarInfo("other")
    info.mode = 0o755
    info.size = len(data)
    tf.addfile(info, io.BytesIO(data))
    link = tarfile.TarInfo("cua")
    link.type = tarfile.LNKTYPE
    link.linkname = "other"
    tf.addfile(link)
PY
(cd "$hard" && if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "cua-cloud-$ver1-linux-x64.tar.gz" >SHA256SUMS
else
    shasum -a 256 "cua-cloud-$ver1-linux-x64.tar.gz" >SHA256SUMS
fi)
write_manifest "$ver1" "$hard" "" "$hard/cloud-cli-manifest.json"
run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$hard/cloud-cli-manifest.json" \
    -- --prefix "$work/p-hard"
check "archive hardlink: refused" sh -c "[ $status != 0 ] && grep -q 'unsupported entry type' '$work/out' && [ ! -e '$work/p-hard/cua' ]"

# Manifest artifact name validation (reject leading hyphen, dot, backslash, or invalid chars).
badname_dir="$release_root/badname"
mkdir -p "$badname_dir"
for bad_name in "-evil.tar.gz" ".hidden.tar.gz" 'a\\b.tar.gz' "bad;name.tar.gz"; do
    cat >"$badname_dir/cloud-cli-manifest.json" <<EOF
{"schema":1,"artifacts":[{"component":"cloud-cli","platform":"linux-x64","kind":"tar.gz","version":"$ver1","name":"$bad_name","url":"cua-cloud-$ver1-linux-x64.tar.gz","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}
EOF
    run_inst CUA_CLOUD_INSTALL_MANIFEST_URL="file://$badname_dir/cloud-cli-manifest.json" \
        -- --prefix "$work/p-badname"
    check "manifest name '$bad_name': refused" sh -c "[ $status != 0 ] && grep -q 'bad artifact name in manifest' '$work/out' && [ ! -e '$work/p-badname/cua' ]"
done

# --dry-run and --help.
make_stub_cua "$work/p-dry/cua" "0.31.28"
run_inst -- --dry-run --prefix "$work/p-dry"
check "--dry-run does not modify existing binary" sh -c "[ $status = 0 ] && [ \"\$('$work/p-dry/cua' --version)\" = 'cua 0.31.28' ] && [ ! -e '$work/p-dry/cua-spaces' ] && grep -q '\[dry-run\]' '$work/out'"

run_inst -- --help
check "--help exits 0 and shows --as" sh -c "[ $status = 0 ] && grep -q -- '--as NAME' '$work/out'"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" = 0 ]
