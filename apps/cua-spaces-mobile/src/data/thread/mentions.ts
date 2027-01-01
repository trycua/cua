// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The `@name`s in a message, by the daemon's rule (`parse_mentions`), so the phone never takes for a mention what the
 * daemon will not: an `@` inside a word starts none (`me@example.com`), and a `.` or `-` at the end is the sentence's.
 */

import type { AgentMember, LiveAgent } from "./protocol";

const NAME = /@([A-Za-z0-9][A-Za-z0-9._-]*)/g;
const WORD = /[\p{Alphabetic}\p{N}_]/u;

/** The whole character before `at` (one outside the BMP is two units long). */
const charBefore = (text: string, at: number): string => [...text.slice(Math.max(0, at - 2), at)].pop() ?? "";

/** A run of a message's text: plain, or one mention with its `@`. */
export interface MentionRun {
  text: string;
  mention: boolean;
}

/** Whether the `@` at `at` can start a mention: it is not inside a word. */
export const startsMention = (text: string, at: number): boolean => !WORD.test(charBefore(text, at));

/** `text` cut into plain runs and mentions, in order. */
export function mentionRuns(text: string): MentionRun[] {
  const out: MentionRun[] = [];
  let last = 0;
  for (const m of text.matchAll(NAME)) {
    if (!startsMention(text, m.index)) continue;
    if (m.index > last) out.push({ text: text.slice(last, m.index), mention: false });
    const name = m[0].replace(/[.-]+$/, "");
    out.push({ text: name, mention: true });
    last = m.index + name.length;
  }
  if (last < text.length) out.push({ text: text.slice(last), mention: false });
  return out;
}

/** The first name `text` mentions, without its `@`, or null when it mentions no one. */
export const firstMention = (text: string): string | null =>
  mentionRuns(text)
    .find((r) => r.mention)
    ?.text.slice(1) ?? null;

/** What the Space calls an agent (`claude`); `name` is its key on the computer (`claude-2` for a second Space's `claude`). */
export const handleOf = (m: AgentMember): string => m.handle ?? m.name;

/** The member `@handle` means, by the daemon's rule (`member_named`): its handle here, else its key on the computer. */
export function memberNamed(members: readonly AgentMember[], handle: string): AgentMember | null {
  const h = handle.replace(/^@/, "").toLowerCase();
  return members.find((m) => handleOf(m).toLowerCase() === h) ?? members.find((m) => m.name.toLowerCase() === h) ?? null;
}

/** The agents at work now, by the key the daemon's agent tools take. A live row says the handle. */
export function runningAgents(members: readonly AgentMember[], live: readonly LiveAgent[]): string[] {
  const known = live.map((l) => memberNamed(members, l.agent)?.name ?? l.agent.replace(/^@/, ""));
  return [...new Set([...known, ...members.filter((m) => m.status === "working").map((m) => m.name)])];
}

/**
 * The one running agent a queued or steered message goes to (`agent_message` reaches that agent alone, whoever the text
 * names), or null when it belongs in the thread, where the daemon gives it to everyone it names: it names an agent that is
 * not running, or several. A message that names no agent answers `repliesTo` (an author id), else goes to the first one running.
 */
export function runningAgentFor(text: string, members: readonly AgentMember[], live: readonly LiveAgent[], repliesTo: string | null = null): string | null {
  const running = runningAgents(members, live);
  const typed = mentionRuns(text).flatMap((r) => (r.mention ? [r.text.slice(1)] : []));
  // Who the names are is not known yet: the daemon knows.
  if (typed.length && !members.length) return null;
  const named = new Set(typed.flatMap((h) => memberNamed(members, h)?.name ?? []));
  if (typed.some((h) => h.toLowerCase() === "everyone" && !memberNamed(members, h))) return null;
  const replied = named.size ? undefined : members.find((m) => `agent:${m.name}` === repliesTo);
  if (replied) named.add(replied.name);
  if (!named.size) return running[0] ?? null;
  const [only] = named;
  return named.size === 1 && running.includes(only!) ? only! : null;
}
