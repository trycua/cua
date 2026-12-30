// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Transfers the local clipboard text to a Space right before a paste shortcut
 * reaches its interactive viewer, honoring the Space's current clipboard
 * policy (`viewing`, `ask`, or `off`).
 */

import type { SpacesBridge } from "../native/spacesBridge";

/** Maximum clipboard text size accepted by `ComputerService.SetClipboard` (1 MiB UTF-8). */
export const MAX_CLIPBOARD_TEXT_BYTES = 1024 * 1024;

/**
 * Whether a paste sends this computer's clipboard under the Space's clipboard
 * setting (empty is the default, `viewing`). `off` sends nothing and `ask`
 * requires a prompt this viewer does not have yet.
 */
export function pasteSendsClipboard(setting: string): boolean {
  const word = setting.trim().toLowerCase();
  return word === "" || word === "viewing";
}

/** Reads plain text from the webview clipboard, or null when unavailable or denied. */
export async function readLocalClipboard(): Promise<string | null> {
  try {
    if (typeof navigator === "undefined" || typeof navigator.clipboard?.readText !== "function") return null;
    return await navigator.clipboard.readText();
  } catch {
    return null;
  }
}

/**
 * Checks the Space's clipboard policy first so `off` and `ask` never read the
 * local clipboard, then sends non-empty text via `ComputerService.SetClipboard`.
 */
export async function syncClipboardOnPaste(
  bridge: Pick<SpacesBridge, "clipboardSetting" | "setClipboard">,
  spaceId: string,
  readText: () => Promise<string | null> = readLocalClipboard,
): Promise<boolean> {
  if (!bridge.clipboardSetting || !bridge.setClipboard) return false;
  try {
    const setting = await bridge.clipboardSetting(spaceId);
    if (!pasteSendsClipboard(setting)) return false;
    const text = await readText();
    if (!text || new TextEncoder().encode(text).byteLength > MAX_CLIPBOARD_TEXT_BYTES) return false;
    return await bridge.setClipboard(spaceId, text);
  } catch {
    return false;
  }
}
