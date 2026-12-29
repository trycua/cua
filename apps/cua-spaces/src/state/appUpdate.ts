// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useCallback, useEffect, useState } from "react";

import { UPDATE_QUERY_EVENT, UPDATE_RESTART_EVENT, UPDATE_STATUS_EVENT, type AppUpdate } from "../native/updater";

/**
 * The downloaded update, as the portal reports it (`native/updater.ts`), and
 * the user's Restart to update. Null while there is none.
 */
export function useAppUpdate(): { update: AppUpdate | null; restart: () => void } {
  const [update, setUpdate] = useState<AppUpdate | null>(null);
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    void import("@tauri-apps/api/event")
      .then(async ({ emit, listen }) => {
        const stop = await listen<AppUpdate>(UPDATE_STATUS_EVENT, (event) => setUpdate(event.payload));
        if (cancelled) {
          stop();
          return;
        }
        unlisten = stop;
        // The download may have finished before this window opened.
        await emit(UPDATE_QUERY_EVENT);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);
  const restart = useCallback(() => {
    void import("@tauri-apps/api/event")
      .then(({ emit }) => emit(UPDATE_RESTART_EVENT))
      .catch((error: unknown) => console.error("[Cua Spaces] restart to update failed", error));
  }, []);
  return { update, restart };
}
