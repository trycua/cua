#!/usr/bin/env bash
# Tests for fetch_static_spacesd.sh: offline, with fixture releases under
# file:// and stand-ins for cosign, curl, gh and sleep.
#
#   .github/scripts/tests/fetch_static_spacesd_test.sh          offline cases
#   .github/scripts/tests/fetch_static_spacesd_test.sh --live   also fetch and
#       verify the pinned trycua/cua release with the real, pinned cosign
set -euo pipefail

SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FETCH="$SCRIPTS/fetch_static_spacesd.sh"
# The overrides under test are refused in GitHub Actions.
unset GITHUB_ACTIONS CUA_SPACESD_TEST_BASE_URL CUA_SPACESD_TEST_COSIGN

T="$(mktemp -d)"
T="$(cd "$T" && pwd -P)"
trap 'rm -rf "${T:?}"' EXIT
VERSION=1.2.3
TAG="cua-spacesd-v$VERSION"
X86=cua-spacesd-x86_64-unknown-linux-musl
ARM=cua-spacesd-aarch64-unknown-linux-musl
ISSUER=https://token.actions.githubusercontent.com
passed=0

# --- stand-ins ---------------------------------------------------------------
mkdir -p "$T/shims" "$T/curlshim" "$T/ghshim"
printf '#!/bin/sh\nexit 0\n' > "$T/shims/sleep"

# A bundle is "<sha256> <issuer> <identity>". Like cosign, this fails unless
# the blob and both pins match it, and fails when a pin is not passed.
cat > "$T/shims/cosign" <<'SHIM'
#!/usr/bin/env bash
set -eu
echo "$*" >> "$CALLS/cosign"
[ "$1" = verify-blob ]; shift
bundle="" issuer="" identity="" repo="" ref="" blob=""
while [ $# -gt 0 ]; do
  case "$1" in
    --bundle) bundle="$2"; shift 2 ;;
    --certificate-oidc-issuer) issuer="$2"; shift 2 ;;
    --certificate-identity) identity="$2"; shift 2 ;;
    --certificate-github-workflow-repository) repo="$2"; shift 2 ;;
    --certificate-github-workflow-ref) ref="$2"; shift 2 ;;
    -*) echo "unexpected flag $1" >&2; exit 1 ;;
    *) blob="$1"; shift ;;
  esac
done
read -r b_sha b_issuer b_identity < "$bundle"
sha="$( (sha256sum < "$blob" 2>/dev/null || shasum -a 256 < "$blob") | awk '{print $1}')"
[ "$sha" = "$b_sha" ] || { echo "payload mismatch" >&2; exit 1; }
[ "$issuer" = "$b_issuer" ] || { echo "issuer mismatch" >&2; exit 1; }
[ "$identity" = "$b_identity" ] || { echo "identity mismatch: $b_identity" >&2; exit 1; }
[ "$identity" = "https://github.com/$repo/.github/workflows/cd-cua-spacesd.yml@$ref" ]
SHIM

# Records its arguments and serves the GitHub REST API from $REL.
cat > "$T/curlshim/curl" <<'SHIM'
#!/usr/bin/env bash
set -eu
echo "$*" >> "$CALLS/curl"
out="" url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    http*) url="$1"; shift ;;
    *) shift ;;
  esac
done
case "$url" in
  */releases/tags/*)
    python3 -c 'import json,os,sys
oid=os.environ.get("CURL_ASSET_ID")
print(json.dumps({"assets":[{"id":i if oid is None else oid,"name":n} for i,n in enumerate(sorted(os.listdir(sys.argv[1])))]}))' "$REL" ;;
  */releases/assets/*)
    python3 -c 'import os,shutil,sys
d=sys.argv[1]; shutil.copyfile(os.path.join(d,sorted(os.listdir(d))[int(sys.argv[2])]),sys.argv[3])' "$REL" "${url##*/}" "$out" ;;
  */sigstore/cosign/*) echo "not the pinned cosign" > "$out" ;;
  *) echo "unexpected URL $url" >&2; exit 22 ;;
esac
SHIM

cat > "$T/ghshim/gh" <<'SHIM'
#!/usr/bin/env bash
set -eu
echo "$*" >> "$CALLS/gh"
dir="" pattern=""
while [ $# -gt 0 ]; do
  case "$1" in --dir) dir="$2"; shift 2 ;; --pattern) pattern="$2"; shift 2 ;; *) shift ;; esac
done
if [ -n "${GH_PLANT_SYMLINK:-}" ]; then ln -sfn "$GH_PLANT_SYMLINK" "$dir/$pattern"; exit 0; fi
cp "$REL/$pattern" "$dir/$pattern"
SHIM
chmod +x "$T/shims/sleep" "$T/shims/cosign" "$T/curlshim/curl" "$T/ghshim/gh"

# --- helpers -----------------------------------------------------------------
sha() { (sha256sum < "$1" 2>/dev/null || shasum -a 256 < "$1") | awk '{print $1}'; }
mode() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }
identity() { echo "https://github.com/${1:-trycua/cua}/.github/workflows/${3:-cd-cua-spacesd.yml}@${2:-refs/tags/$TAG}"; }
sign() { echo "$(sha "$1") ${3:-$ISSUER} ${2:-$(identity)}" > "$1.sigstore.json"; }

# Starts a case in its own directory with a good signed release.
begin() {
  NAME="$1"
  C="$T/case$((passed + 1))"
  export CALLS="$C/calls" REL="$C/release/$TAG"
  DEST="$C/dest"
  mkdir -p "$CALLS" "$REL" "$C/tree/libs/cua-spacesd"
  echo "$VERSION" > "$C/tree/libs/cua-spacesd/VERSION"
  local a
  for a in "$X86" "$ARM"; do
    echo "good $a" > "$REL/$a"
    echo "$(sha "$REL/$a")  $a" > "$REL/$a.sha256"
    sign "$REL/$a"
  done
}

fail() {
  echo "FAIL  $NAME: $*" >&2
  [ ! -f "$C/log" ] || sed 's/^/    /' "$C/log" >&2
  exit 1
}

ok() { passed=$((passed + 1)); echo "ok    $NAME"; }

# run [VAR=value ...] -- ARGS: runs the script in the case's tree.
run() {
  local vars=()
  while [ "$1" != -- ]; do vars+=("$1"); shift; done
  shift
  rc=0
  (cd "$C/tree" && env GIT_CEILING_DIRECTORIES="$T" PATH="$T/shims:$PATH" \
    ${vars[@]+"${vars[@]}"} bash "$FETCH" "$@") > "$C/log" 2>&1 || rc=$?
}
offline() { run CUA_SPACESD_TEST_BASE_URL="file://$C/release" CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- "$@"; }

expect_ok() { [ "$rc" -eq 0 ] || fail "exit $rc"; }
expect_log() { grep -qF -- "$1" "$C/log" || fail "no '$1' in the output"; }
expect_refused() {
  [ "$rc" -ne 0 ] || fail "was accepted"
  expect_log "$1"
  [ ! -e "$DEST/cua-spacesd-linux-x86_64" ] || fail "installed a binary"
  expect_no_leftovers
}
expect_no_leftovers() {
  [ -z "$(find "$C" -name '.fetch-spacesd.*')" ] || fail "left its work directory"
}
expect_installed() {
  local f="$DEST/cua-spacesd-linux-$1"
  if [ ! -f "$f" ] || [ -L "$f" ]; then fail "$f is not a regular file"; fi
  cmp -s "$f" "$REL/cua-spacesd-$1-unknown-linux-musl" || fail "$f has other bytes"
  [ "$(mode "$f")" = 755 ] || fail "$f has mode $(mode "$f")"
}

# --- installs ----------------------------------------------------------------
begin "installs both architectures"
offline trycua/cua aarch64,x86_64 "$DEST"
expect_ok; expect_installed x86_64; expect_installed aarch64; expect_no_leftovers; ok

begin "labels pick their architecture"
offline trycua/cua linux-x64-gnu "$DEST"
expect_ok; expect_installed x86_64
[ ! -e "$DEST/cua-spacesd-linux-aarch64" ] || fail "also installed aarch64"
offline trycua/cua win32-arm64-msvc "$DEST"
expect_ok; expect_installed aarch64; ok

begin "staging verifies against its own identity"
sign "$REL/$X86" "$(identity trycua/cua-staging)"
offline trycua/cua-staging x86_64 "$DEST"
expect_ok; expect_installed x86_64; ok

begin "a prerelease version is accepted"
echo "1.2.3-rc.1" > "$C/tree/libs/cua-spacesd/VERSION"
mv "$REL" "$C/release/cua-spacesd-v1.2.3-rc.1"; REL="$C/release/cua-spacesd-v1.2.3-rc.1"
sign "$REL/$X86" "$(identity trycua/cua refs/tags/cua-spacesd-v1.2.3-rc.1)"
offline trycua/cua x86_64 "$DEST"
expect_ok; expect_installed x86_64; ok

# --- signatures --------------------------------------------------------------
begin "a replaced binary with a matching checksum is refused"
echo evil > "$REL/$X86"; echo "$(sha "$REL/$X86")  $X86" > "$REL/$X86.sha256"
offline trycua/cua x86_64 "$DEST"
expect_refused "no valid Sigstore signature"; ok

begin "a missing bundle is refused"
mv "$REL/$X86.sigstore.json" "$C/not-served"
offline trycua/cua x86_64 "$DEST"
expect_refused "refusing an unsigned cua-spacesd"; ok

begin "an empty bundle is refused"
: > "$REL/$X86.sigstore.json"
offline trycua/cua x86_64 "$DEST"
expect_refused "not a non-empty regular file"; ok

begin "an empty binary is refused"
: > "$REL/$X86"; sign "$REL/$X86"
offline trycua/cua x86_64 "$DEST"
expect_refused "not a non-empty regular file"; ok

refuse_identity() {
  begin "refuses a signature from $1"
  sign "$REL/$X86" "$2" "${3:-$ISSUER}"
  offline trycua/cua x86_64 "$DEST"
  expect_refused "no valid Sigstore signature"; ok
}
refuse_identity "another version's tag" "$(identity trycua/cua refs/tags/cua-spacesd-v1.2.2)"
refuse_identity "a branch run" "$(identity trycua/cua refs/heads/main)"
refuse_identity "another workflow" "$(identity trycua/cua "refs/tags/$TAG" cd-cua-sdk.yml)"
refuse_identity "another repository" "$(identity someone/cua)"
refuse_identity "staging, for a trycua/cua build" "$(identity trycua/cua-staging)"
refuse_identity "another issuer" "$(identity)" https://accounts.google.com

# --- cached binaries ---------------------------------------------------------
begin "a cached binary is verified again and kept"
mkdir -p "$DEST"; cp "$REL/$X86" "$DEST/cua-spacesd-linux-x86_64"; chmod 0644 "$DEST/cua-spacesd-linux-x86_64"
mv "$REL/$X86" "$C/not-served"
offline trycua/cua x86_64 "$DEST"
expect_ok; expect_log "cached, signature verified"
[ "$(wc -l < "$CALLS/cosign")" -eq 1 ] || fail "cosign did not run once"
mv "$C/not-served" "$REL/$X86"; expect_installed x86_64; ok

begin "a tampered cached binary is replaced"
mkdir -p "$DEST"; echo evil > "$DEST/cua-spacesd-linux-x86_64"
offline trycua/cua x86_64 "$DEST"
expect_ok; expect_log "downloading it again"; expect_installed x86_64; ok

begin "a read-only tampered cached binary is replaced"
mkdir -p "$DEST"; echo evil > "$DEST/cua-spacesd-linux-x86_64"; chmod 0444 "$DEST/cua-spacesd-linux-x86_64"
offline trycua/cua x86_64 "$DEST"
expect_ok; expect_log "downloading it again"; expect_installed x86_64; ok

begin "a cached symlink is replaced, not followed"
mkdir -p "$DEST" "$C/elsewhere"; cp "$REL/$X86" "$C/target"; chmod 0600 "$C/target"
ln -s "$C/target" "$DEST/cua-spacesd-linux-x86_64"
ln -s "$C/elsewhere" "$DEST/cua-spacesd-linux-aarch64"
offline trycua/cua x86_64,aarch64 "$DEST"
expect_ok; expect_installed x86_64; expect_installed aarch64
[ "$(mode "$C/target")" = 600 ] || fail "changed the symlink's target"
[ -z "$(ls "$C/elsewhere")" ] || fail "installed through the symlink"; ok

begin "a failed fetch leaves the installed file alone"
mkdir -p "$DEST"; echo previous > "$DEST/cua-spacesd-linux-x86_64"; echo evil > "$REL/$X86"
offline trycua/cua x86_64 "$DEST"
[ "$rc" -ne 0 ] || fail "was accepted"
[ "$(cat "$DEST/cua-spacesd-linux-x86_64")" = previous ] || fail "changed the file"
expect_no_leftovers; ok

# --- transport and downloads -------------------------------------------------
begin "without gh, curl is held to HTTPS and TLS 1.2"
# A PATH with only the tools the script needs, so an installed gh is not found.
mkdir -p "$C/bin"
for tool in bash env awk cat chmod cp dirname git mkdir mktemp mv python3 rm shasum sha256sum tr uname; do
  if p="$(command -v "$tool")"; then ln -s "$p" "$C/bin/$tool"; fi
done
run PATH="$T/curlshim:$T/shims:$C/bin" GH_TOKEN=t CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- trycua/cua x86_64 "$DEST"
expect_ok; expect_installed x86_64
[ "$(wc -l < "$CALLS/curl")" -eq 4 ] || fail "expected 4 curl calls"
[ "$(grep -cF -- "--proto =https --proto-redir =https --tlsv1.2" "$CALLS/curl")" -eq 4 ] || fail "a curl call is not pinned to HTTPS"
if grep -qF "http://" "$CALLS/curl"; then fail "used http://"; fi
ok

begin "without gh, a non-numeric asset id is refused"
mkdir -p "$C/bin"
for tool in bash env awk cat chmod cp dirname git mkdir mktemp mv python3 rm shasum sha256sum tr uname; do
  if p="$(command -v "$tool")"; then ln -s "$p" "$C/bin/$tool"; fi
done
run PATH="$T/curlshim:$T/shims:$C/bin" CURL_ASSET_ID="../123" CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- trycua/cua x86_64 "$DEST"
expect_refused "invalid id"
if grep -qF "/releases/assets/" "$CALLS/curl"; then fail "fetched an unvalidated asset id"; fi
ok

begin "with gh, the assets come from the pinned tag"
run PATH="$T/ghshim:$T/shims:$PATH" CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- trycua/cua x86_64 "$DEST"
expect_ok; expect_installed x86_64
[ "$(grep -cF "release download $TAG --repo trycua/cua" "$CALLS/gh")" -eq 2 ] || fail "unexpected gh calls"; ok

begin "a downloaded symlink is refused before it is used"
cp "$REL/$X86" "$C/target"; chmod 0600 "$C/target"
run PATH="$T/ghshim:$T/shims:$PATH" GH_PLANT_SYMLINK="$C/target" CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- trycua/cua x86_64 "$DEST"
expect_refused "not a non-empty regular file"
[ "$(mode "$C/target")" = 600 ] || fail "changed the symlink's target"
[ ! -e "$CALLS/cosign" ] || fail "verified a symlink"; ok

begin "a cosign other than the pinned one is refused"
run PATH="$T/curlshim:$T/shims:$PATH" -- trycua/cua x86_64 "$DEST"
expect_refused "does not match the pinned"
grep -qF -- "--proto =https --proto-redir =https --tlsv1.2" "$CALLS/curl" || fail "the cosign download is not pinned to HTTPS"
[ ! -e "$CALLS/cosign" ] || fail "ran a cosign from PATH"; ok

# --- input checks ------------------------------------------------------------
for url in "http://127.0.0.1:1" "https://example.com" "file://host/x"; do
  begin "test base URL $url is refused"
  run CUA_SPACESD_TEST_BASE_URL="$url" CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- trycua/cua x86_64 "$DEST"
  expect_refused "must be a file:// URL"; ok
done

for val in true 1; do
  for var in "CUA_SPACESD_TEST_BASE_URL=file:///x" "CUA_SPACESD_TEST_COSIGN=/bin/true"; do
    begin "${var%%=*} is refused when GITHUB_ACTIONS=$val"
    run GITHUB_ACTIONS="$val" "$var" -- trycua/cua x86_64 "$DEST"
    expect_refused "not allowed in GitHub Actions"; ok
  done
done

begin "test overrides are allowed when GITHUB_ACTIONS=false"
run GITHUB_ACTIONS=false CUA_SPACESD_TEST_BASE_URL="file://$C/release" CUA_SPACESD_TEST_COSIGN="$T/shims/cosign" -- trycua/cua x86_64 "$DEST"
expect_ok; expect_installed x86_64; ok

for bad in "" "../1.2.3" "1.2" "latest"; do
  begin "VERSION '$bad' is refused"
  echo "$bad" > "$C/tree/libs/cua-spacesd/VERSION"
  offline trycua/cua x86_64 "$DEST"
  expect_refused "libs/cua-spacesd/VERSION is"; ok
done

begin "an unknown repository is refused"
offline someone/cua x86_64 "$DEST"
expect_refused "refusing repository"; ok

begin "an unknown architecture is refused"
offline trycua/cua x86_64,riscv64 "$DEST"
expect_refused "unknown architecture"; ok

# --- the real release --------------------------------------------------------
if [ "${1:-}" = --live ]; then
  begin "live: the pinned release verifies, and a tampered copy is replaced"
  cp "$SCRIPTS/../../libs/cua-spacesd/VERSION" "$C/tree/libs/cua-spacesd/VERSION"
  run -- trycua/cua x86_64 "$DEST"
  expect_ok; expect_log "downloaded, signature verified"; cat "$C/log"
  want="$(sha "$DEST/cua-spacesd-linux-x86_64")"
  echo x >> "$DEST/cua-spacesd-linux-x86_64"
  run -- trycua/cua x86_64 "$DEST"
  expect_ok; expect_log "downloading it again"; cat "$C/log"
  [ "$(sha "$DEST/cua-spacesd-linux-x86_64")" = "$want" ] || fail "kept the tampered copy"; ok
fi

echo "$passed passed"
