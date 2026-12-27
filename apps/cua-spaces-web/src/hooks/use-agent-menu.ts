// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Which coding apps Home's agent menu shows. The rule (the defaults, the last
 * app that cannot be hidden, a connect that shows an app again) is the app
 * core's `agent_menu`; the choice is kept by the host with the rest of the
 * app's settings (`settings.get` answers `values.agentMenu`, `settings.set`
 * with key `agentMenu` saves it), so the web, SwiftUI and Electron apps
 * agree and it survives a restart. A host that keeps no core settings
 * refuses or ignores the save: the page then keeps the choice for this session.
 */

import { useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";

import {
  agentMenuChoose,
  agentMenuSync,
  agentMenuView,
  useBridge,
  useSettings,
  type AgentMenuChange,
  type AgentMenuPrefs,
  type AgentMenuSettings,
  type SettingsData,
} from "@/bridge";
import { BridgeContext } from "@/bridge/BridgeProvider";
import type { Connectors } from "@/hooks/use-connectors";

const NONE: AgentMenuPrefs = { shown: [], hidden: [], seen: [] };

const sameList = (a: readonly string[], b: readonly string[]) => a.length === b.length && a.every((item, i) => item === b[i]);

/** Compares two agent-menu preferences by field contents regardless of object key order. */
export function sameAgentMenuPrefs(a: AgentMenuPrefs, b: AgentMenuPrefs): boolean {
  return a === b || (sameList(a.shown, b.shown) && sameList(a.hidden, b.hidden) && sameList(a.seen, b.seen));
}

export interface AgentMenu {
  /** The choice now, with a connect since the last look already counted (null before the sign-ins are read: use `prefs`). */
  prefs: AgentMenuPrefs;
  /** The rows of the switches (the core's). */
  view: AgentMenuSettings | null;
  /** Switches an app on or off; answers the core's words when it was refused (the last app). */
  choose(app: string, on: boolean): Promise<string | null>;
}

/** The agent menu's choice and what changes it. */
export function useAgentMenu(c: Pick<Connectors, "input" | "keysReady">): AgentMenu {
  const { core } = useBridge();
  const bridge = useContext(BridgeContext);
  const store = bridge?.store ?? null;
  const bridgeReady = bridge?.ready ?? null;
  const settings = useSettings();
  const [session, setSession] = useState<AgentMenuPrefs | null>(null);
  const [saveGen, setSaveGen] = useState(0);
  const sessionRef = useRef<AgentMenuPrefs | null>(null);
  const pendingRef = useRef<AgentMenuPrefs | null>(null);
  const deferredSyncRef = useRef(false);
  const saveSeqRef = useRef(0);
  const stored = session ?? settings.data?.values.agentMenu ?? NONE;
  const ready = c.keysReady && Boolean(settings.data);
  // A hidden app that gained an account since the last look is shown again (not on every refresh).
  const prefs = useMemo(() => (ready ? (agentMenuSync(core, c.input, stored) ?? stored) : stored), [ready, core, c.input, stored]);
  const keepForSession = useCallback((next: AgentMenuPrefs) => {
    sessionRef.current = next;
    setSession(next);
  }, []);
  const save = useCallback(
    async (next: AgentMenuPrefs) => {
      if (sessionRef.current) {
        if (!sameAgentMenuPrefs(sessionRef.current, next)) keepForSession(next);
        return;
      }
      const seq = ++saveSeqRef.current;
      pendingRef.current = next;
      const finishPending = () => {
        pendingRef.current = null;
        if (deferredSyncRef.current) {
          deferredSyncRef.current = false;
          setSaveGen((n) => n + 1);
        }
      };
      const finishToSession = () => {
        if (saveSeqRef.current !== seq) return;
        keepForSession(next);
        finishPending();
      };
      try {
        const target = store ?? (bridgeReady ? await bridgeReady : null);
        if (!target) return finishToSession();
        await target.updateSetting("agentMenu", next);
        if (saveSeqRef.current !== seq) return;
        // Saved, but the host answered without keeping it (e.g. an older host that ignores unknown keys).
        const saved = target.get<SettingsData>("settings").data?.values.agentMenu;
        if (!saved || !sameAgentMenuPrefs(saved, next)) keepForSession(next);
        finishPending();
      } catch {
        finishToSession();
      }
    },
    [bridgeReady, keepForSession, store],
  );
  useEffect(() => {
    if (!ready || sameAgentMenuPrefs(prefs, stored)) return;
    if (sessionRef.current && sameAgentMenuPrefs(sessionRef.current, prefs)) return;
    if (pendingRef.current) {
      deferredSyncRef.current = true;
      return;
    }
    void save(prefs);
  }, [ready, prefs, stored, save, saveGen]);
  const view = useMemo(() => agentMenuView(core, c.input, prefs), [core, c.input, prefs]);
  const choose = useCallback(
    async (app: string, on: boolean): Promise<string | null> => {
      const r: AgentMenuChange | null = agentMenuChoose(core, c.input, prefs, app, on);
      if (!r) return null;
      if (r.refused) return r.refused;
      await save(r.prefs);
      return null;
    },
    [core, c.input, prefs, save],
  );
  return { prefs, view, choose };
}
