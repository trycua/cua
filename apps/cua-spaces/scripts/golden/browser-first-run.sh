#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# browser-first-run.sh — make a Chromium-family browser usable the first time an
# agent launches it in a Space, with no human-only step in front of it.
#
# A fresh profile on a stock browser puts up, in this order: a "Welcome" dialog
# (make-default + usage-statistics checkboxes), a macOS "change your default web
# browser?" sheet, a "Sign in to Chrome/Edge" first-run page, a Keychain
# "wants to use your confidential information stored in '<Browser> Safe
# Storage'" panel, and (Brave) a three-step welcome flow. None of them is a
# permission the harness's Accessibility / Screen Recording grant can answer,
# and cua-driver's browser_prepare refuses to attach while they cover the
# window ("no exact New Tab button").
#
# Everything here is a documented, per-machine browser policy or an ordinary
# Keychain item. The wrapper flags install-chrome.sh adds (--no-first-run ...)
# do not survive a browser self-update (Chrome replaces the bundle executable),
# so policy is the durable switch. Disposable single-user Space only.
#
# Idempotent. Run per boot (prepare-space.sh) and at build time.
set -u
sudo_run() { printf '%s\n' "${CUA_SUDO_PW:-lume}" | sudo -S -p '' "$@"; }
MP="/Library/Managed Preferences"
sudo_run mkdir -p "$MP"

# --- 1. First-run / nag policy (read by the browser at launch) -------------
# A plist per browser domain under /Library/Managed Preferences is how macOS
# delivers machine policy to Chromium-family browsers (the same file an MDM
# profile produces). Written with plistlib (`defaults write` refuses this path).
POLICY_TMP="$(mktemp -d)"
/usr/bin/python3 - "$POLICY_TMP" <<'PY'
import plistlib, sys, os
out = sys.argv[1]
common = {
    "DefaultBrowserSettingEnabled": False,   # no make-default prompt
    "MetricsReportingEnabled": False,        # no usage-stats checkbox
    "BrowserSignin": 0,                      # no "Sign in" nag / first-run sign-in page
    "SyncDisabled": True,
    "PromotionalTabsEnabled": False,         # no welcome / what's-new tabs
    "HardwareAccelerationModeEnabled": False,  # GPU-less guest renders black otherwise
    "EnableMediaRouter": False,              # Cast discovery raises macOS "find devices on local networks?"
}
domains = {
    "com.google.Chrome": dict(common),
    "com.microsoft.Edge": dict(common, HideFirstRunExperience=True, StartupBoostEnabled=False),
    "com.brave.Browser": dict(common, BraveRewardsDisabled=True, BraveWalletDisabled=True,
                              BraveVPNDisabled=True, BraveAIChatEnabled=False),
}
for dom, pol in domains.items():
    with open(os.path.join(out, dom + ".plist"), "wb") as f:
        plistlib.dump(pol, f)
PY
for f in "$POLICY_TMP"/*.plist; do
  sudo_run /usr/bin/install -m 644 -o root -g wheel "$f" "$MP/$(basename "$f")"
done
rm -rf "$POLICY_TMP"
/usr/bin/killall cfprefsd 2>/dev/null

# --- 1b. "First Run" sentinel ------------------------------------------------
# Chromium treats a profile directory without this empty file as a first run and
# puts up the Welcome dialog even when policy is set. A Space's profile is
# created empty at boot, so the sentinel is created with it (never in an
# existing profile: a directory that already holds data is left untouched).
for dir in "Google/Chrome" "Microsoft Edge" "BraveSoftware/Brave-Browser"; do
  ud="$HOME/Library/Application Support/$dir"
  if [ ! -e "$ud/Local State" ]; then
    /bin/mkdir -p "$ud" && /usr/bin/touch "$ud/First Run"
  fi
done

# --- 2. "<Browser> Safe Storage" Keychain item -----------------------------
# The browser reads (or creates) this item for its cookie/password key. When the
# item's access list does not match the running binary — always true for the
# ad-hoc re-signed Chrome in the golden — macOS raises a SecurityAgent password
# panel that no TCC grant answers. Pre-create it with an any-app access list so
# the first read never prompts. The secret is random per Space and encrypts only
# this Space's own (initially empty) profile; teleport re-keys against it.
KC="$HOME/Library/Keychains/login.keychain-db"
/usr/bin/security unlock-keychain -p "${CUA_KEYCHAIN_PW:-lume}" "$KC" >/dev/null 2>&1
for pair in "Chrome Safe Storage:Chrome" "Microsoft Edge Safe Storage:Microsoft Edge" "Brave Safe Storage:Brave"; do
  svc="${pair%%:*}"; acct="${pair##*:}"
  /usr/bin/security find-generic-password -s "$svc" "$KC" >/dev/null 2>&1 && continue
  /usr/bin/security add-generic-password -a "$acct" -s "$svc" -w "$(/usr/bin/openssl rand -base64 18)" -A "$KC" >/dev/null 2>&1 \
    && echo "  seeded keychain item: $svc"
  # Keychain partitions are checked in addition to the access list: without the
  # partition list an app that is not an Apple tool still gets the panel.
  /usr/bin/security set-generic-password-partition-list -S "apple-tool:,apple:,unsigned:,teamid:EQHXZ8M8AV,teamid:UBF8T346G9,teamid:KL8N8XSYF4" \
    -a "$acct" -s "$svc" -k "${CUA_KEYCHAIN_PW:-lume}" "$KC" >/dev/null 2>&1
done

# --- 3. Tell cua-driver nobody else is using this display -------------------
# browser_prepare / browser_click on macOS Chromium must bring the browser to
# the front (Chrome's own "Allow remote debugging?" activation). The driver
# refuses that by default so it never steals a person's screen. A Space's
# display belongs to the agent; the operator-only daemon variable below makes
# an omitted delivery_mode mean "foreground". An explicit
# delivery_mode:"background" is still honoured.
/bin/launchctl setenv CUA_DRIVER_DISPLAY_UNATTENDED 1
echo "browser-first-run: policies written, keychain items seeded, CUA_DRIVER_DISPLAY_UNATTENDED=1"
