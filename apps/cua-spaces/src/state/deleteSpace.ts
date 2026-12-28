// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useCallback, useMemo, useRef, useState } from "react";

import type { Space } from "../model/types";
import { deleteFailedText, spaceDetail, type SpaceDetailView } from "../model/window";
import type { SpacesSync } from "./cloud";

/** A Space the user asked to delete, and the core's question about it. */
export interface DeleteAsk {
  space: Space;
  confirm: SpaceDetailView["confirm"];
}

export interface DeleteSpaceFlow {
  /** The open question; null when nothing was asked or the Space is gone. */
  asking: DeleteAsk | null;
  /** A Delete button: asks, never deletes. */
  ask: (space: Space) => void;
  cancel: () => void;
  /** The question's answer: Delete, or with `removeOnly` Remove from List. */
  confirm: (removeOnly?: boolean) => void;
}

/**
 * Deleting a Space, the only way every window does it: the app core's
 * question first (`sidebar::delete_confirm`), then the delete, and
 * `onError` with the core's words when it fails.
 */
export function useDeleteSpace(
  spaces: readonly Space[],
  { deleteSpace, hostArch }: Pick<SpacesSync, "deleteSpace" | "hostArch">,
  onError: (text: string) => void,
): DeleteSpaceFlow {
  const [askedId, setAskedId] = useState<string | null>(null);
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const asking = useMemo(() => {
    const space = askedId === null ? undefined : spaces.find((s) => s.id === askedId);
    if (!space || space.status === "deleting") return null;
    return { space, confirm: spaceDetail(space, null, hostArch).confirm };
  }, [askedId, spaces, hostArch]);

  const ask = useCallback((space: Space) => setAskedId(space.id), []);
  const cancel = useCallback(() => setAskedId(null), []);
  const confirm = useCallback(
    (removeOnly = false) => {
      if (!asking || (!removeOnly && !asking.confirm.confirmEnabled)) return;
      const { space } = asking;
      setAskedId(null);
      deleteSpace(space, removeOnly).catch((error: unknown) => {
        onErrorRef.current(deleteFailedText(space.name, error instanceof Error ? error.message : String(error)));
      });
    },
    [asking, deleteSpace],
  );

  return { asking, ask, cancel, confirm };
}
