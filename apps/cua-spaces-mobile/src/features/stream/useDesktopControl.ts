// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useCallback, useEffect, useRef, useState } from "react";

import { ensureUnlocked } from "../../auth/lock";
import { useBackend } from "../../state/backend";
import { usePrefs } from "../../state/prefs";

/**
 * Who has the desktop of `spaceId`: the person here, or its agents. The one way every layout takes control, so each asks
 * for an unlock no older than five minutes first. Control is of one Space: showing another one never carries it over.
 */
export function useDesktopControl(spaceId: string | null): { controlled: boolean; toggle(on: boolean): Promise<void> } {
  const backend = useBackend();
  const [held, setHeld] = useState<string | null>(null);
  // Counts what was asked for, so a slow unlock or answer does not undo a newer press.
  const asked = useRef(0);
  useEffect(
    () => () => {
      asked.current++;
      setHeld(null);
    },
    [spaceId],
  );
  const toggle = useCallback(
    async (on: boolean) => {
      if (!spaceId) return;
      const mine = ++asked.current;
      if (on && !(await ensureUnlocked("Take control of this computer", usePrefs.getState().requireUnlock && !backend.capabilities.sample))) return;
      if (mine !== asked.current) return;
      setHeld(on ? spaceId : null);
      await backend.takeControl(spaceId, on).catch(() => {
        if (mine === asked.current) setHeld(on ? null : spaceId);
      });
    },
    [backend, spaceId],
  );
  return { controlled: held !== null && held === spaceId, toggle };
}
