import type { KeyboardEvent as ReactKeyboardEvent } from 'react';

/** The `keyCode` of a key the input method took. */
const IME_KEY_CODE = 229;

/**
 * Whether a key press belongs to an input method (Japanese, Chinese, Korean), so it must not send or close anything.
 * WebKit ends the composition before it reports the Enter that confirmed it: `isComposing` is false by then, and only
 * `keyCode` still tells.
 */
export const isImeKey = (e: Pick<KeyboardEvent, 'isComposing' | 'keyCode'>): boolean =>
  e.isComposing || e.keyCode === IME_KEY_CODE;

/** Enter sends, except with Shift or when it confirms text in an input method. */
export const isSendKey = (e: ReactKeyboardEvent): boolean =>
  e.key === 'Enter' && !e.shiftKey && !isImeKey(e.nativeEvent);
