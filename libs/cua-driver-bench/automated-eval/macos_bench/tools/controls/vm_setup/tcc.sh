#!/bin/zsh
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# usage: tcc.sh <v47|v73>: (re)write the TCC rows for the two private driver apps of that build (cdhash differs per build)
X=$1; D=~/bench-work/main-$X
for PAIR in "$D/cua-main/CuaDriverBenchMain.app com.trycua.driver.benchmain" "$D/cua-script/CuaDriverBenchScript.app com.trycua.driver.benchscript"; do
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
sleep 1; echo granted $X
