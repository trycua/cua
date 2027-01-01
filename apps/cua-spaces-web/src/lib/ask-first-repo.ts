// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The repo chip's data: what a pasted link or `owner/name` means, and the
 * repos used lately (kept on this computer for the account signed in). Only the shape is checked here;
 * whether the repo can be read is the host's to say once a GitHub
 * connection holds the access (a private repo cannot be probed without it).
 */

import { useSyncExternalStore } from "react";

import { accountStore } from "./account-storage";

/** A repo a task starts from. */
export interface AskRepo {
  /** The clone URL, always https. */
  url: string;
  /** What the chip shows: `owner/name`. */
  label: string;
}

const NAME = "[A-Za-z0-9_.-]+";

/**
 * A repo from what was typed: `owner/name`, `github.com/owner/name`, an
 * https link to a repo or to one of its pages (an issue, a pull request, a
 * folder), or an ssh link. Null for anything else.
 */
export function parseRepo(input: string): AskRepo | null {
  const t = input.trim();
  if (!t || /\s/.test(t)) return null;
  const short = new RegExp(`^(${NAME})/(${NAME})$`).exec(t);
  if (short) return repo("github.com", short[1]!, short[2]!);
  const ssh = new RegExp(`^git@([A-Za-z0-9.-]+):(${NAME})/(${NAME})$`).exec(t);
  if (ssh) return repo(ssh[1]!, ssh[2]!, ssh[3]!);
  const web = new RegExp(`^(?:https?://)?([A-Za-z0-9.-]+\\.[A-Za-z]{2,})/(${NAME})/(${NAME})(?:[/?#].*)?$`).exec(t);
  if (web) return repo(web[1]!.toLowerCase(), web[2]!, web[3]!);
  return null;
}

function repo(host: string, owner: string, name: string): AskRepo | null {
  const clean = name.replace(/\.git$/, "");
  // A `.` or `..` segment in the owner or name walks the host's path instead of naming a repo: the chip would
  // read as a folder-walk and the clone url would point somewhere else.
  if (!owner || !clean || owner === "." || clean === "." || owner.includes("..") || clean.includes("..")) return null;
  return { url: `https://${host}/${owner}/${clean}`, label: `${owner}/${clean}` };
}

/* ---- the repo of the next task, and the ones used lately ---- */

const RECENT = 5;

interface Saved {
  /** The repo the next task starts from (kept until removed). */
  current: AskRepo | null;
  recent: AskRepo[];
}

const isRepo = (r: unknown): r is AskRepo => !!r && typeof (r as AskRepo).url === "string" && typeof (r as AskRepo).label === "string";
const once = (repos: AskRepo[]) => repos.filter((r, i) => repos.findIndex((x) => x.url === r.url) === i).slice(0, RECENT);

const store = accountStore<Saved>("cua.askFirst.repos", (stored) => {
  const v = (stored ?? {}) as Partial<Saved>;
  return { current: isRepo(v.current) ? v.current : null, recent: once((Array.isArray(v.recent) ? v.recent : []).filter(isRepo)) };
});

/** Picks `r` for the next task and puts it first among the recent ones. */
export function chooseRepo(r: AskRepo): void {
  store.update((s) => ({ current: r, recent: once([r, ...s.recent]) }));
}

/** Takes the repo off the next task (it stays among the recent ones). */
export function clearRepo(): void {
  store.update((s) => ({ ...s, current: null }));
}

/** For tests: forget everything kept. */
export const resetRepos = store.reset;

const empty: Saved = { current: null, recent: [] };

/** The repo of the next task and the recent ones (re-renders when they change). */
export function useRepos(): Saved {
  return useSyncExternalStore(store.subscribe, store.get, () => empty);
}
