#!/bin/bash
# Runs install.sh into a fake HOME with a stubbed download and code signature,
# and checks that nothing unverified is installed and a failed install leaves
# the previous one working.
set -euo pipefail

INSTALLER="$(cd "$(dirname "$0")/.." && pwd)/install.sh"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
VERSION="9.8.7"
TAG="lume-v$VERSION"

fail() {
  echo "FAIL: $CASE: $1" >&2
  [ ! -f "$ROOT/output" ] || cat "$ROOT/output" >&2
  exit 1
}

# Sets up an empty HOME, a release to download and the command stubs.
start_case() {
  CASE="$1"
  ROOT="$WORK/$CASE"
  RELEASE="$ROOT/release"
  APP="$ROOT/home/.local/share/lume/lume.app"
  WRAPPER="$ROOT/home/.local/bin/lume"
  mkdir -p "$ROOT/home" "$ROOT/stubs" "$RELEASE" "$ROOT/tmp"
  make_archive new
  make_manifest "$TAG" "$(shasum -a 256 "$RELEASE/lume.tar.gz" | awk '{ print $1 }')"

  cat > "$ROOT/stubs/curl" <<STUB
#!/bin/bash
echo "\$*" >> "$ROOT/curl.log"
while [ "\$#" -gt 0 ]; do
  case "\$1" in
    https://*) url="\$1" ;;
    -o) out="\$2"; shift ;;
  esac
  shift
done
[ -f "$RELEASE/\${url##*/}" ] || exit 22
cp "$RELEASE/\${url##*/}" "\$out"
STUB
  cat > "$ROOT/stubs/codesign" <<STUB
#!/bin/bash
printf '%s\n' "\$@" > "$ROOT/codesign.log"
[ ! -e "$ROOT/bad-signature" ]
STUB
  printf '#!/bin/bash\nexit 0\n' > "$ROOT/stubs/launchctl"
  printf '#!/bin/bash\nexit 1\n' > "$ROOT/stubs/crontab"
  # shellcheck disable=SC2016
  printf '#!/bin/bash\ncase "$1" in -m) echo arm64 ;; *) echo Darwin ;; esac\n' > "$ROOT/stubs/uname"
  chmod +x "$ROOT/stubs/"*
}

# An archive whose app prints NAME.
make_archive() {
  local source="$ROOT/source-$1"
  mkdir -p "$source/lume.app/Contents/MacOS"
  printf '#!/bin/sh\necho %s\n' "$1" > "$source/lume.app/Contents/MacOS/lume"
  chmod +x "$source/lume.app/Contents/MacOS/lume"
  printf '#!/bin/sh\necho archive-wrapper\n' > "$source/lume"
  tar -czf "$RELEASE/lume.tar.gz" -C "$source" lume lume.app
}

make_manifest() {
  cat > "$RELEASE/release-manifest.json" <<JSON
{
  "previousTag": "lume-v0.0.1",
  "tag": "$1",
  "assets": [
    { "name": "lume.pkg.tar.gz", "sha256": "$(printf 'b%.0s' {1..64})", "bytes": 1 },
    { "bytes": 2, "name": "lume.tar.gz", "sha256": "$2" }
  ]
}
JSON
}

install_previous() {
  mkdir -p "$APP/Contents/MacOS" "$(dirname "$WRAPPER")"
  printf '#!/bin/sh\necho previous\n' > "$APP/Contents/MacOS/lume"
  chmod +x "$APP/Contents/MacOS/lume"
  printf '#!/bin/sh\nexec "%s/Contents/MacOS/lume"\n' "$APP" > "$WRAPPER"
  chmod +x "$WRAPPER"
}

run_installer() { run_installer_with_service --no-background-service "$@"; }

run_installer_with_service() {
  env -u SUDO_USER -u LUME_HOME -u INSTALL_DIR HOME="$ROOT/home" TMPDIR="$ROOT/tmp" SHELL=/bin/zsh \
    PATH="$ROOT/stubs:/usr/bin:/bin:/usr/sbin:/sbin" LUME_VERSION="$VERSION" \
    /bin/bash "$INSTALLER" "$@" > "$ROOT/output" 2>&1
}

expect_refused() {
  if run_installer; then fail "the install succeeded"; fi
  grep -qF "$1" "$ROOT/output" || fail "no message '$1'"
  [ "$("$WRAPPER")" = "previous" ] || fail "the previous install no longer works"
  expect_no_leftovers
}

expect_no_leftovers() {
  local left
  left=$(find "$ROOT/home/.local" "$ROOT/tmp" -name '.install.*' -o -name '.lume.*' -o -name 'tmp.*')
  [ -z "$left" ] || fail "left behind: $left"
}

start_case fresh_install
run_installer || fail "the install failed"
[ "$("$WRAPPER")" = "new" ] || fail "the new app is not installed"
expect_no_leftovers
grep -qx -- '--strict' "$ROOT/codesign.log" || fail "the signature check is not strict"
grep -qF 'certificate leaf[subject.OU] = "YCK386LBJ7"' "$ROOT/codesign.log" || fail "no Team ID check"
while read -r call; do
  case "$call" in
    *"--proto =https --proto-redir =https"*) ;;
    *) fail "a download may leave HTTPS: $call" ;;
  esac
done < "$ROOT/curl.log"

for form in "--install-dir=" "--install-dir "; do
  start_case "install_dir_${#form}_${form//[^=]/}"
  # The second form is two arguments.
  # shellcheck disable=SC2086
  run_installer ${form}$ROOT/custom || fail "'$form' was refused"
  [ "$("$ROOT/custom/lume")" = "new" ] || fail "'$form' was not used"
  [ ! -e "$WRAPPER" ] || fail "'$form' also installed to the default directory"
done

# The LaunchAgent names the command by an absolute path, whatever is in it.
service_value() { plutil -extract "$1" raw -o - "$ROOT/home/Library/LaunchAgents/com.trycua.lume_daemon.plist"; }
start_case service_install_dir_with_markup
run_installer_with_service --install-dir "$ROOT/R&D <lume>" --port 7788 || fail "the install failed"
[ "$(service_value ProgramArguments.0)" = "$ROOT/R&D <lume>/lume" ] || fail "the LaunchAgent does not run the installed command"
[ "$(service_value ProgramArguments.3)" = 7788 ] || fail "the LaunchAgent has another port"

start_case service_relative_install_dir
mkdir "$ROOT/cwd"
(cd "$ROOT/cwd" && run_installer_with_service --install-dir tools) || fail "the install failed"
[ "$(service_value ProgramArguments.0)" = "$ROOT/cwd/tools/lume" ] || fail "the LaunchAgent does not run the installed command"

for port in 80a 0 65536 123456 ""; do
  start_case "port_$port"
  install_previous
  if run_installer_with_service --port "$port"; then fail "the port was accepted"; fi
  grep -qF -- "--port must be between" "$ROOT/output" || fail "no message about the port"
  [ "$("$WRAPPER")" = "previous" ] || fail "the previous install was replaced"
done

start_case replaces_previous
install_previous
run_installer || fail "the install failed"
[ "$("$WRAPPER")" = "new" ] || fail "the new app is not installed"
expect_no_leftovers

start_case replaces_links_without_following_them
mkdir -p "$ROOT/home/.local/bin" "$(dirname "$APP")" "$ROOT/target-app" "$ROOT/target-dir"
echo keep > "$ROOT/target-app/keep"
ln -s "$ROOT/target-app" "$APP"
ln -s "$ROOT/target-dir" "$WRAPPER"
run_installer || fail "the install failed"
[ "$("$WRAPPER")" = "new" ] || fail "the new app is not installed"
[ "$(cat "$ROOT/target-app/keep")" = "keep" ] || fail "the link's target was changed"
[ -z "$(ls -A "$ROOT/target-dir")" ] || fail "the wrapper was written through a link"

start_case checksum_mismatch
install_previous
make_manifest "$TAG" "$(printf 'a%.0s' {1..64})"
expect_refused "does not match the published one"
[ ! -e "$ROOT/codesign.log" ] || fail "an archive with a wrong checksum was extracted"

start_case manifest_missing
install_previous
rm "$RELEASE/release-manifest.json"
expect_refused "cannot be verified"

start_case checksum_missing
install_previous
make_manifest "$TAG" ""
expect_refused "no valid checksum"

start_case manifest_of_another_release
install_previous
make_manifest "lume-v1.0.0" "$(shasum -a 256 "$RELEASE/lume.tar.gz" | awk '{ print $1 }')"
expect_refused "is not for $TAG"

start_case archive_missing
install_previous
rm "$RELEASE/lume.tar.gz"
expect_refused "Failed to download"

start_case wrong_signature
install_previous
touch "$ROOT/bad-signature"
expect_refused "is not signed by"

start_case swap_failure_restores_previous
install_previous
cat > "$ROOT/stubs/mv" <<STUB
#!/bin/bash
# Fails only the move of the new app into place.
case "\$1 \$2" in
  *"/.install."*"/lume.app $APP") [ -e "$ROOT/failed" ] || { touch "$ROOT/failed"; exit 1; } ;;
esac
exec /bin/mv "\$@"
STUB
chmod +x "$ROOT/stubs/mv"
if run_installer; then fail "the install succeeded"; fi
[ -e "$ROOT/failed" ] || fail "the swap was not reached"
[ "$("$WRAPPER")" = "previous" ] || fail "the previous app was not restored"
expect_no_leftovers

echo "All install verification tests passed"
