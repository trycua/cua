// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * "Enter a code" (Have a code? Enter it): sets this computer up with a one-time pairing code
 * (or the add-machine link) made on another device, the in-app way of
 * `cua host setup --pair <code>`. The host runs the bundled `cua`
 * (`host.joinWithCode`) and answers once the machine has joined.
 */

import { useCallback, useContext, useRef, useState } from "react";

import { isUnsupported } from "./adapter";
import { BridgeContext } from "./BridgeProvider";
import { useBridge } from "./hooks";
import { plainJoinError } from "./friendly-errors";
import { normalizePairingCode, pairingLinkRelay } from "./pairing-code";

export type JoinPhase = "idle" | "joining" | "joined" | "failed";

export interface JoinHook {
  phase: JoinPhase;
  /** Why it failed, in words for people. */
  error: string | null;
  /** Joins with `input` (a code or an add-machine link); `relay` overrides the link's own. Resolves to whether it worked. */
  join(input: string, relay?: string | null): Promise<boolean>;
  reset(): void;
}

/** What the page says for a failure: the host's own words, or a plain line. */
export function joinFailureText(e: unknown): string {
  if (isUnsupported(e)) return "This version of Cua Spaces can't join with a code. Update the app, or run the install command on this machine.";
  return plainJoinError(e);
}

export function useJoinWithCode({ onJoined }: { onJoined?: () => void } = {}): JoinHook {
  const { data: adapter } = useBridge();
  const [phase, setPhase] = useState<JoinPhase>("idle");
  const [error, setError] = useState<string | null>(null);
  /** The attempt shown: one that was reset, or followed by another, no longer says how it ended. */
  const attempt = useRef(0);
  const thisMachine = useContext(BridgeContext)?.store?.thisMachine;

  const join = useCallback(
    async (input: string, relay?: string | null) => {
      const mine = ++attempt.current;
      const code = normalizePairingCode(input);
      if (!code) {
        setPhase("failed");
        setError("That doesn't look like a code. It has 12 letters and digits, like K7QM-4XPB-2RHD.");
        return false;
      }
      if (!adapter) return false;
      setPhase("joining");
      setError(null);
      try {
        await adapter.call("host.joinWithCode", { code, relay: relay ?? pairingLinkRelay(input) });
        if (mine === attempt.current) setPhase("joined");
        // A setup refused for want of proof ("Use a code from another computer") is answered.
        thisMachine?.joinedWithCode();
        onJoined?.();
        return true;
      } catch (e) {
        if (mine === attempt.current) {
          setPhase("failed");
          setError(joinFailureText(e));
        }
        return false;
      }
    },
    [adapter, onJoined, thisMachine],
  );

  const reset = useCallback(() => {
    attempt.current++;
    setPhase("idle");
    setError(null);
  }, []);
  return { phase, error, join, reset };
}
