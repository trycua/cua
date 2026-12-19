// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { hostOs, osOfPlatform, type HostOs } from "@/bridge/host-os";

import { t } from "@/i18n";

import { isMacPlatform } from "./utils";

export { hostOs, osOfPlatform, type HostOs };

/** What the app calls the computer it runs on: "This Mac", "This PC" on
 * Windows, "This computer" on Linux. `platform` is a platform word (see
 * {@link osOfPlatform}); without one, the host's. */
export function thisComputerLabel(platform?: string, translate: typeof t = t): string {
  const os = platform === undefined ? hostOs() : osOfPlatform(platform);
  return { macos: translate("common.host.this_mac"), windows: translate("common.host.this_pc"), linux: translate("common.host.this_computer") }[os];
}

/** {@link thisComputerLabel} mid-sentence: "this Mac", "this PC", "this computer". */
export function thisComputerText(platform?: string, translate: typeof t = t): string {
  const os = platform === undefined ? hostOs() : osOfPlatform(platform);
  return {
    macos: translate("common.host.this_mac_inline"),
    windows: translate("common.host.this_pc_inline"),
    linux: translate("common.host.this_computer_inline"),
  }[os];
}

/**
 * The menu bar switch belongs to the macOS app (the notch). The Windows and
 * Linux shells have a tray icon instead, so Settings leaves the row out there.
 */
export function showsMacShellSettings(platform?: string): boolean {
  return isMacPlatform(platform);
}

const osOf = (platform?: string): HostOs => (platform === undefined ? hostOs() : osOfPlatform(platform));

/** The core's line for a Space being created here ("This Mac · Downloading
 * image…"), naming this computer in the words of its system. */
export function creatingLine(detail: string, platform?: string, translate: typeof t = t): string {
  const label = thisComputerLabel(platform, translate);
  return label === "This Mac" ? detail : detail.replace(/^This Mac(?= \u00b7 )/, label);
}

/** The core's "12 MB leaves this Mac" review line, naming this computer in
 * the words of its system ("leaves this PC"). */
export function leavesLine(text: string, platform?: string, translate: typeof t = t): string {
  const match = /^(.+) leaves this Mac$/.exec(text);
  if (!match) return text;
  return translate("common.host.leaves_line", { size: match[1]!, computer: thisComputerText(platform, translate) });
}

/** What keeps the Keyvault's key besides a passphrase: "Touch ID",
 * "Windows Hello", "the system keyring" (Linux). */
export function keyvaultUnlockWay(platform?: string, translate: typeof t = t): string {
  return { macos: "Touch ID", windows: "Windows Hello", linux: translate("computers.status.keyring") }[osOf(platform)];
}

/** The line under Settings' "Global shortcut" row: none while the keys work
 * (the row's label says what they do); when the system refused them, why they
 * do nothing and how to fix it (the host tries again each time Settings opens). */
export function globalShortcutLine(shortcut: { label: string; registered: boolean }, translate: typeof t = t): string | null {
  return shortcut.registered ? null : translate("computers.status.shortcut_taken", { shortcut: shortcut.label });
}
