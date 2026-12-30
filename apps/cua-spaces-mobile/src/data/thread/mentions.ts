// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The `@name`s in a message, by the daemon's rule (`parse_mentions`), so the phone never takes for a mention what the
 * daemon will not: an `@` inside a word starts none (`me@example.com`), and a `.` or `-` at the end is the sentence's.
 */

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
