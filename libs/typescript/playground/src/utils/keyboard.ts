import type { KeyboardEvent } from 'react';

/** Enter sends, except with Shift or when it confirms text in an input method (Japanese, Chinese). */
export const isSendKey = (e: KeyboardEvent): boolean =>
  e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing;
