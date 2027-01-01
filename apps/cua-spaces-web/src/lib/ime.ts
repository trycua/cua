// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/** The `keyCode` of a key the input method took. */
const IME_KEY_CODE = 229;

/**
 * Whether a key press belongs to an input method (Japanese, Chinese, Korean):
 * it picks or confirms the text being composed, so it must not send, save or
 * close anything. WebKit, the Mac app's web view, ends the composition before
 * it reports the Enter that confirmed it, so that key says `isComposing:
 * false` and only its `keyCode` still tells.
 */
export function isImeKey(e: Pick<KeyboardEvent, "isComposing" | "keyCode">): boolean {
  return e.isComposing || e.keyCode === IME_KEY_CODE;
}
