#!/bin/sh
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Tests the macOS .pkg without installing it: builds a package from a fake
# app, expands it and checks the payload and scripts, then runs postinstall
# against a temp "volume" ($3). macOS only (pkgbuild/productbuild/pkgutil).
set -u
here="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
pass=0
fail=0
check() {
    name="$1"
    shift
    if "$@"; then
        pass=$((pass + 1))
        echo "ok   $name"
    else
        fail=$((fail + 1))
        echo "FAIL $name"
    fi
}
if [ "$(uname -s)" != Darwin ]; then
    echo "skip: macOS only"
    exit 0
fi

app="$work/Cua Spaces.app"
mkdir -p "$app/Contents/MacOS"
printf '#!/bin/sh\necho cua-spaces\n' >"$app/Contents/MacOS/cua-spaces"
printf '#!/bin/sh\necho "cua 1.2.3"\n' >"$app/Contents/MacOS/cua"
chmod +x "$app/Contents/MacOS/"*
cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.trycua.spaces.prototype</string>
<key>CFBundleExecutable</key><string>cua-spaces</string>
<key>CFBundleShortVersionString</key><string>1.2.3</string>
<key>CFBundleVersion</key><string>1.2.3</string>
</dict></plist>
PLIST

pkg="$work/out/cua-spaces-1.2.3-darwin-universal.pkg"
"$here/scripts/build-pkg.sh" --app "$app" --version 1.2.3 --mode host --out "$pkg" >"$work/build.log" 2>&1
check "build-pkg.sh builds a product archive" [ -f "$pkg" ]
pkgutil --expand "$pkg" "$work/x" >/dev/null 2>&1
check "distribution names the component and version" grep -q 'version="1.2.3"' "$work/x/Distribution"
comp="$work/x/cua-spaces-component.pkg"
check "payload holds the app and its bundled cua" sh -c "pkgutil --payload-files '$pkg' 2>/dev/null | grep -q './Applications/Cua Spaces.app/Contents/MacOS/cua\$'"
cp "$comp/Scripts/postinstall" "$comp/Scripts/spaces-install-mode" "$work/" 2>/dev/null
check "scripts carry postinstall and the baked mode" sh -c "[ -x '$work/postinstall' ] && grep -qx host '$work/spaces-install-mode'"
check "app is not relocatable" sh -c "! grep -q '<relocate>' '$comp/PackageInfo'"

# postinstall against a temp volume: links cua-spaces and writes the mode
# without creating /usr/local/bin/cua.
vol="$work/vol"
mkdir -p "$vol/Applications"
cp -R "$app" "$vol/Applications/"
clean_path="/usr/bin:/bin"
PATH="$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall links /usr/local/bin/cua-spaces into the app" \
    [ "$(readlink "$vol/usr/local/bin/cua-spaces")" = "/Applications/Cua Spaces.app/Contents/MacOS/cua" ]
check "postinstall does not create /usr/local/bin/cua on a fresh install" \
    sh -c "[ ! -e '$vol/usr/local/bin/cua' ] && [ ! -L '$vol/usr/local/bin/cua' ]"
check "postinstall writes the system install-mode file" \
    grep -qx host "$vol/Library/Application Support/Cua/spaces-install-mode"

# Existing symlink into Cua Spaces.app stays when no cua >= 1.0 is on PATH.
ln -s "/Applications/Cua Spaces.app/Contents/MacOS/cua" "$vol/usr/local/bin/cua"
PATH="$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall keeps existing Cua Spaces.app cua symlink without cua >= 1.0" \
    [ "$(readlink "$vol/usr/local/bin/cua")" = "/Applications/Cua Spaces.app/Contents/MacOS/cua" ]

# Existing symlink into Cua Spaces.app stays when only cua 0.x is elsewhere on PATH.
old_bin="$vol/old-bin"
mkdir -p "$old_bin"
printf '#!/bin/sh\necho "cua 0.31.28"\n' >"$old_bin/cua"
chmod +x "$old_bin/cua"
PATH="/old-bin:$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall keeps existing Cua Spaces.app cua symlink when other cua is 0.x" \
    [ "$(readlink "$vol/usr/local/bin/cua")" = "/Applications/Cua Spaces.app/Contents/MacOS/cua" ]

# Existing symlink into Cua Spaces.app is removed when cua >= 1.0 is elsewhere on PATH.
v1_bin="$vol/v1-bin"
mkdir -p "$v1_bin"
printf '#!/bin/sh\necho "cua 1.0.0-preview.1"\n' >"$v1_bin/cua"
chmod +x "$v1_bin/cua"
PATH="/v1-bin:$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall removes stale cua symlink when cua >= 1.0 is on PATH" \
    sh -c "[ ! -L '$vol/usr/local/bin/cua' ] && [ ! -e '$vol/usr/local/bin/cua' ] && grep -q 'removed stale' '$work/post.log'"
check "postinstall keeps /usr/local/bin/cua-spaces when removing stale cua symlink" \
    [ "$(readlink "$vol/usr/local/bin/cua-spaces")" = "/Applications/Cua Spaces.app/Contents/MacOS/cua" ]

# /opt/homebrew/bin/cua is detected even when PATH is minimal (/bin:/usr/bin).
brew_vol="$work/brew-vol"
mkdir -p "$brew_vol/Applications" "$brew_vol/usr/local/bin" "$brew_vol/opt/homebrew/bin"
cp -R "$app" "$brew_vol/Applications/"
ln -s "/Applications/Cua Spaces.app/Contents/MacOS/cua" "$brew_vol/usr/local/bin/cua"
printf '#!/bin/sh\necho "cua 0.31.28"\n' >"$brew_vol/opt/homebrew/bin/cua"
chmod +x "$brew_vol/opt/homebrew/bin/cua"
PATH="/bin:/usr/bin" sh "$work/postinstall" "$pkg" "/" "$brew_vol" >"$work/post.log" 2>&1
check "postinstall keeps stale cua symlink when /opt/homebrew/bin/cua is 0.x" \
    [ "$(readlink "$brew_vol/usr/local/bin/cua")" = "/Applications/Cua Spaces.app/Contents/MacOS/cua" ]
printf '#!/bin/sh\necho "cua 1.0.0"\n' >"$brew_vol/opt/homebrew/bin/cua"
chmod +x "$brew_vol/opt/homebrew/bin/cua"
PATH="/bin:/usr/bin" sh "$work/postinstall" "$pkg" "/" "$brew_vol" >"$work/post.log" 2>&1
check "postinstall removes stale cua symlink when /opt/homebrew/bin/cua is >= 1.0 with minimal PATH" \
    sh -c "[ ! -L '$brew_vol/usr/local/bin/cua' ] && [ ! -e '$brew_vol/usr/local/bin/cua' ] && [ \"\$(readlink '$brew_vol/usr/local/bin/cua-spaces')\" = '/Applications/Cua Spaces.app/Contents/MacOS/cua' ]"

# Alternate target volume: host-only PATH entries outside $vol are ignored,
# while binaries under $vol (even when $vol has a space) are detected.
host_only="$work/host-only"
mkdir -p "$host_only"
printf '#!/bin/sh\necho "cua 1.0.0"\n' >"$host_only/cua"
chmod +x "$host_only/cua"
alt_vol="$work/alt vol"
mkdir -p "$alt_vol/Applications" "$alt_vol/usr/local/bin"
cp -R "$app" "$alt_vol/Applications/"
ln -s "/Applications/Cua Spaces.app/Contents/MacOS/cua" "$alt_vol/usr/local/bin/cua"
PATH="$host_only:/bin:/usr/bin" sh "$work/postinstall" "$pkg" "/" "$alt_vol" >"$work/post.log" 2>&1
check "postinstall ignores cua >= 1.0 outside alternate target volume" \
    [ "$(readlink "$alt_vol/usr/local/bin/cua")" = "/Applications/Cua Spaces.app/Contents/MacOS/cua" ]
mkdir -p "$alt_vol/custom/bin"
printf '#!/bin/sh\necho "cua 1.0.0"\n' >"$alt_vol/custom/bin/cua"
chmod +x "$alt_vol/custom/bin/cua"
PATH="/custom/bin:/bin:/usr/bin" sh "$work/postinstall" "$pkg" "/" "$alt_vol" >"$work/post.log" 2>&1
check "postinstall resolves PATH entries relative to alternate target volume" \
    sh -c "[ ! -L '$alt_vol/usr/local/bin/cua' ] && [ ! -e '$alt_vol/usr/local/bin/cua' ]"

# Hanging binary does not block postinstall and leaves the existing symlink alone.
hang_vol="$work/hang-vol"
mkdir -p "$hang_vol/Applications" "$hang_vol/usr/local/bin" "$hang_vol/opt/homebrew/bin"
cp -R "$app" "$hang_vol/Applications/"
ln -s "/Applications/Cua Spaces.app/Contents/MacOS/cua" "$hang_vol/usr/local/bin/cua"
printf '#!/bin/sh\nexec sleep 30\n' >"$hang_vol/opt/homebrew/bin/cua"
chmod +x "$hang_vol/opt/homebrew/bin/cua"
t_start="$(date +%s)"
PATH="/bin:/usr/bin" sh "$work/postinstall" "$pkg" "/" "$hang_vol" >"$work/post.log" 2>&1
hang_rc=$?
t_end="$(date +%s)"
hang_elapsed=$((t_end - t_start))
check "postinstall bounds hanging cua --version probe and keeps symlink" \
    sh -c "[ '$hang_rc' = 0 ] && [ '$hang_elapsed' -lt 10 ] && [ \"\$(readlink '$hang_vol/usr/local/bin/cua')\" = '/Applications/Cua Spaces.app/Contents/MacOS/cua' ]"

# Unrelated /usr/local/bin/cua (symlink or file) is never touched even with cua >= 1.0 on PATH.
ln -s "$v1_bin/cua" "$vol/usr/local/bin/cua"
PATH="$v1_bin:$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall leaves unrelated cua symlink alone" \
    sh -c "[ \"\$(readlink '$vol/usr/local/bin/cua')\" = '$v1_bin/cua' ] && grep -q 'leaving the existing' '$work/post.log'"
rm "$vol/usr/local/bin/cua"
printf '#!/bin/sh\n' >"$vol/usr/local/bin/cua"
PATH="$v1_bin:$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall leaves an unrelated cua file alone" \
    sh -c "[ ! -L '$vol/usr/local/bin/cua' ] && [ -f '$vol/usr/local/bin/cua' ] && grep -q 'leaving the existing' '$work/post.log'"

# Unrelated /usr/local/bin/cua-spaces is also left alone.
rm "$vol/usr/local/bin/cua-spaces"
printf '#!/bin/sh\n' >"$vol/usr/local/bin/cua-spaces"
PATH="$clean_path" sh "$work/postinstall" "$pkg" "/" "$vol" >"$work/post.log" 2>&1
check "postinstall leaves an unrelated cua-spaces alone" \
    sh -c "[ ! -L '$vol/usr/local/bin/cua-spaces' ] && grep -q 'leaving the existing .*cua-spaces' '$work/post.log'"

echo
echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
