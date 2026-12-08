#!/bin/zsh
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# usage: assemble.sh <v47|v73> <version> <relsubdir> <skillsdir>
set -e
X=$1; VERSION=$2; REL=$3; SK=$4
W=~/bench-work; D=$W/main-$X
T=$W/$REL/CuaDriver.app
rm -rf $D; mkdir -p $D/cua-main $D/cua-script
A=$D/cua-main/CuaDriverBenchMain.app
mkdir -p $A/Contents/MacOS $A/Contents/Resources
cp $W/$REL/cua-driver $A/Contents/MacOS/cua-driver
cp $W/$REL/cua-cursor-theme $A/Contents/MacOS/cua-cursor-theme
cp $T/Contents/Resources/AppIcon.icns $A/Contents/Resources/ 2>/dev/null || true
cp $T/Contents/Info.plist $A/Contents/Info.plist
plutil -replace CFBundleExecutable -string cua-driver $A/Contents/Info.plist
plutil -replace CFBundleIdentifier -string com.trycua.driver.benchmain $A/Contents/Info.plist
plutil -replace CFBundleName -string "Cua Driver Bench Main" $A/Contents/Info.plist
plutil -replace CFBundleDisplayName -string "Cua Driver Bench Main" $A/Contents/Info.plist
plutil -replace CFBundleShortVersionString -string "$VERSION" $A/Contents/Info.plist
plutil -replace CFBundleVersion -string "$VERSION" $A/Contents/Info.plist
cat > $D/ent.plist <<PL
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.automation.apple-events</key><true/>
<key>com.apple.security.device.screen-capture</key><true/>
</dict></plist>
PL
codesign --force --sign - --identifier com.trycua.driver.benchmain --options runtime --entitlements $D/ent.plist $A/Contents/MacOS/cua-cursor-theme
codesign --force --sign - --identifier com.trycua.driver.benchmain --options runtime --entitlements $D/ent.plist $A
S=$D/cua-script/CuaDriverBenchScript.app
cp -R $A $S
plutil -replace CFBundleIdentifier -string com.trycua.driver.benchscript $S/Contents/Info.plist
plutil -replace CFBundleName -string "Cua Driver Bench Script" $S/Contents/Info.plist
plutil -replace CFBundleDisplayName -string "Cua Driver Bench Script" $S/Contents/Info.plist
codesign --force --sign - --identifier com.trycua.driver.benchscript --options runtime --entitlements $D/ent.plist $S/Contents/MacOS/cua-cursor-theme
codesign --force --sign - --identifier com.trycua.driver.benchscript --options runtime --entitlements $D/ent.plist $S
mkdir -p $D/cua-main/skills; rm -rf $D/cua-main/skills/cua-driver; cp -R $W/$SK $D/cua-main/skills/cua-driver
$A/Contents/MacOS/cua-driver --version
echo main_bin $(shasum -a 256 $A/Contents/MacOS/cua-driver | cut -d' ' -f1)
echo script_bin $(shasum -a 256 $S/Contents/MacOS/cua-driver | cut -d' ' -f1)
for PAIR in "$A com.trycua.driver.benchmain" "$S com.trycua.driver.benchscript"; do
 set -- ${=PAIR}; APP=$1; ID=$2
 REQ=$(codesign -d -r- $APP 2>&1 | sed -n 's/^# *designated => //p')
 echo "$REQ" | csreq -r- -b /tmp/$ID.csreq
 HEX=$(xxd -p /tmp/$ID.csreq | tr -d '\n')
 SYS="/Library/Application Support/com.apple.TCC/TCC.db"
 for SV in kTCCServiceAccessibility kTCCServiceScreenCapture; do
  echo lume | sudo -S sqlite3 "$SYS" "INSERT OR REPLACE INTO access (service, client, client_type, auth_value, auth_reason, auth_version, csreq, policy_id, indirect_object_identifier_type, indirect_object_identifier, indirect_object_code_identity, flags, last_modified, pid, pid_version, boot_uuid, last_reminded) VALUES ('$SV', '$ID', 0, 2, 4, 1, X'$HEX', NULL, 0, 'UNUSED', NULL, 0, CAST(strftime('%s','now') AS INTEGER), NULL, NULL, 'UNUSED', CAST(strftime('%s','now') AS INTEGER));" 2>&1 | grep -v Password || true
 done
done
for P in $(pgrep -x tccd); do echo lume | sudo -S kill $P 2>/dev/null || true; done
echo assembled $X
