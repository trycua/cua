// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useCallback, useEffect, useRef, useState } from "react";

/** Writes `text` to the clipboard; false when it did not get there (no clipboard on this page, or the browser refused). */
async function writeClipboard(text: string): Promise<boolean> {
  try {
    if (!navigator.clipboard) return false;
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/**
 * Copy, and whether to say "Copied": only once the text is on the clipboard,
 * for `ms` (null: until the view goes). `copy` answers whether it got there.
 */
export function useCopy(ms: number | null = 1200) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);
  /** Says "Copied" (also for a copy the person made by hand). */
  const say = useCallback(() => {
    setCopied(true);
    clearTimeout(timer.current);
    if (ms !== null) timer.current = setTimeout(() => setCopied(false), ms);
  }, [ms]);
  const copy = useCallback(
    async (text: string) => {
      const ok = await writeClipboard(text);
      if (ok) say();
      return ok;
    },
    [say],
  );
  return { copied, copy, say };
}
