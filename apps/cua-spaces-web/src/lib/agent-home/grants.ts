// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * What the person has approved for each agent, remembered per agent for the
 * account signed in on this device (`account-storage.ts`): "list all my Spaces"
 * once, "use this Mac" once per machine. A new home for the same agent is
 * made with them, so the agent is not asked again. Revoking takes effect for
 * the next home.
 */

import { useSyncExternalStore } from "react";

import { accountStore } from "../account-storage";
import { NO_GRANTS, type AgentGrants } from "./abilities";

type Store = Record<string, AgentGrants>;

const store = accountStore<Store>("cua.agentHome.grants", (stored) =>
  stored && typeof stored === "object" && !Array.isArray(stored) ? (stored as Store) : {},
);

const held = (g: AgentGrants | undefined): AgentGrants => ({ listAll: Boolean(g?.listAll), machines: Array.isArray(g?.machines) ? [...g.machines] : [] });

/** What `agent` (a harness id) may do. */
export const grantsFor = (agent: string): AgentGrants => held(store.get()[agent]);

export function allowListAll(agent: string, on = true): void {
  store.update((all) => ({ ...all, [agent]: { ...held(all[agent]), listAll: on } }));
}

export function allowMachine(agent: string, machine: string, on = true): void {
  store.update((all) => {
    const g = held(all[agent]);
    const others = g.machines.filter((m) => m !== machine);
    return { ...all, [agent]: { ...g, machines: on ? [...others, machine] : others } };
  });
}

/** For tests: forget the cached grants. */
export const resetGrants = store.reset;

export function useGrants(agent: string): AgentGrants {
  // The snapshot is the stored object itself, so it only changes when a grant does.
  const stored = useSyncExternalStore(
    store.subscribe,
    () => store.get()[agent],
    () => undefined,
  );
  return stored ? { listAll: Boolean(stored.listAll), machines: stored.machines ?? [] } : NO_GRANTS;
}

/**
 * What this machine's daemon is told when the person approves something
 * mid-run: every id and name of the machines the agent may use, so it
 * matches however the agent names one (`children/home.rs`).
 */
export function homeGrantsArg(g: AgentGrants, machines: ReadonlyMap<string, string>): { listAll: boolean; machines: string[] } {
  const out = new Set<string>();
  for (const id of g.machines) {
    out.add(id);
    const name = machines.get(id);
    if (name) out.add(name);
  }
  return { listAll: g.listAll, machines: [...out].sort() };
}

/**
 * What an @mention in a request to a home that already runs gives it: every
 * id and name of the Spaces and machines the person named, for the daemon to
 * match however the agent names one. An @mention counts as the grant, so no
 * approval card is asked for it (`children/home.rs`, `Grants.mentions`).
 */
export function homeMentionsArg(mentions: { spaces: readonly { id: string; name: string }[]; machines: readonly { id: string; name: string }[] }): string[] {
  return [...new Set([...mentions.spaces, ...mentions.machines].flatMap((m) => [m.id, m.name]).filter(Boolean))].sort();
}
