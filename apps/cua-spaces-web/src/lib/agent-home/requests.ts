// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The agent's requests for abilities, read from its home's thread. An agent
 * asks the way it asks for anything else: an approval entry whose action is
 * `ability:<id>` (see `prompt.ts`). The person answers it on the
 * standard approval card in the home Space's normal thread (`answer.ts`); an answer to "list all" or "use this machine" is remembered for
 * that agent (`grants.ts`) when they say so, and a remembered one is
 * answered at once.
 */

import type { ThreadEntry } from "@/bridge/ops/thread";

import type { AbilityId, AgentGrants } from "./abilities";
import { abilityOfAction } from "./prompt";

export interface AbilityRequest {
  /** The approval entry's seq: what an answer refers to. */
  seq: number;
  ability: AbilityId;
  /** The agent's own words for what it wants ("the Mac mini"). */
  detail: string;
  tsMs: number;
}

/** The ability requests nobody has answered yet, oldest first. */
export function openAbilityRequests(entries: readonly ThreadEntry[]): AbilityRequest[] {
  const answered = new Set(entries.filter((e) => e.kind === "answer" && e.answer).map((e) => e.answer!.approval));
  const out: AbilityRequest[] = [];
  for (const e of entries) {
    if (e.kind !== "approval" || !e.approval || answered.has(e.seq)) continue;
    const ability = abilityOfAction(e.approval.action);
    if (ability) out.push({ seq: e.seq, ability, detail: e.approval.details.trim(), tsMs: e.tsMs });
  }
  return out.sort((a, b) => a.seq - b.seq);
}

/**
 * The machine the request names (by its name or id, as the agent wrote it), from `machines`. The
 * longest matching name or id wins, so "mac mini" does not claim a request for "mac minion", and a
 * grant for "mbp" does not wave a request for "mbp-work" through. Matches must sit at token edges
 * (alphanumerics and hyphens count as one token), so a short name is never a silent prefix of a
 * longer one that the person does not have.
 */
export function namedMachine(detail: string, machines: ReadonlyMap<string, string>): { id: string; name: string } | null {
  const named = detail.toLowerCase();
  const joinsToken = (c: string | undefined) => c !== undefined && /[a-z0-9-]/.test(c);
  let best: { id: string; name: string; length: number } | null = null;
  for (const [id, name] of machines) {
    for (const candidate of [name, id]) {
      const lc = candidate.toLowerCase();
      if (lc.length === 0) continue;
      for (let start = 0; ; ) {
        const idx = named.indexOf(lc, start);
        if (idx < 0) break;
        if (!joinsToken(named[idx - 1]) && !joinsToken(named[idx + lc.length])) {
          if (!best || lc.length > best.length) best = { id, name, length: lc.length };
          break;
        }
        start = idx + 1;
      }
    }
  }
  return best ? { id: best.id, name: best.name } : null;
}

/** Whether what the agent holds already covers this request (so no question is needed). */
export function covered(req: AbilityRequest, grants: AgentGrants, machineIds: ReadonlyMap<string, string>): boolean {
  if (req.ability === "spaces.spawn") return true;
  if (req.ability === "spaces.list") return grants.listAll;
  // `machines.use`: the one the agent named must be granted, not a shorter-named one that is only
  // a substring of it.
  const m = namedMachine(req.detail, machineIds);
  return m !== null && grants.machines.includes(m.id);
}

/** The question the person is asked, in plain words. */
export function askText(req: AbilityRequest, machineName: string | null): { title: string; detail: string; allow: string } {
  switch (req.ability) {
    case "spaces.list":
      return {
        title: "Let this agent see all your Spaces?",
        detail: "Until you say yes it only sees the Spaces you @mention. It can look at them, not change them.",
        allow: "Allow",
      };
    case "machines.use":
      return {
        title: machineName ? `Let this agent use ${machineName}?` : "Let this agent use this computer?",
        detail: req.detail || "It will put work on that computer.",
        allow: "Allow",
      };
    default:
      return { title: "Let this agent make a Space?", detail: req.detail, allow: "Allow" };
  }
}
