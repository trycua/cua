// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * What the page keeps on this device for the account signed in: the tasks and their conversations, what each agent
 * was allowed, and the rest of what one person must not find from another on a shared computer. Every entry is under
 * the account's own prefix, so another account never reads it, and signing out removes the whole prefix, whichever
 * modules this page loaded.
 *
 * - The bridge store says who is signed in (`setStorageAccount`) after each session read. Until the first one, a
 *   store reads as empty and what is written is kept in memory, then applied to the account's own entry.
 * - Work done signed out goes to the account that signs in next, like a cart. An approval never does: it is asked
 *   again (`CARRIED`).
 * - Entries from before they were kept per account have no owner on record. Work goes to the account in use when the
 *   app is first opened after the update; approvals are dropped. When nobody is signed in then, the work may be that
 *   of someone who signed out earlier: it stays with "signed out" and no later account takes it.
 *
 * Preferences of the device itself (theme, layout, which coding app was picked last) do not belong here.
 */

import { useSyncExternalStore } from "react";

/** Every per-account entry, and whether one with no account goes to the account that signs in (approvals do not). */
const CARRIED = {
  "cua.agentHome.grants": false,
  "cua.agentHome.spaces": true,
  "cua.agents.lastKnown.v1": false,
  "cua.askFirst.repos": true,
  "cua.askFirst.tasks": true,
  "cua.askFirst.thisMacOk": false,
  "cua.thread.addressing": true,
  "cua.thread.wakeNotes": true,
  "cua-spaces:notifications-local": true,
} as const;

export type AccountEntry = keyof typeof CARRIED;

const PREFIX = "cua.account/";
/** The account the page last ran with, to notice one that changed while the app was closed. */
const LAST_KEY = "cua.accountInUse";
/** Set when the signed-out entries hold work of an unknown owner. */
const UNOWNED_KEY = "cua.accountUnowned";
export const SIGNED_OUT = "signed-out";

/** Who is signed in; undefined until the session is read. */
let account: string | undefined;
/** How many times an account was left (signed out of, or switched from). */
let departures = 0;

const prefixOf = (who: string) => `${PREFIX}${encodeURIComponent(who)}/`;
const isAccount = (who: string | null | undefined): who is string => Boolean(who) && who !== SIGNED_OUT;

/** Who a session read says is signed in: the account's identity (its kind of sign-in when it has none). */
export const accountOf = (a: { configured: boolean; authMode: string; identity?: string | null }): string =>
  a.authMode === "none" || !a.configured ? SIGNED_OUT : a.identity || a.authMode;

/** The storage key of `entry` for `who` (tests, and other windows' changes). */
export const accountKey = (entry: AccountEntry, who: string): string => prefixOf(who) + entry;

/** Runs `f` on the storage; storage that is off or full loses only what outlives this page. */
function withStorage<T>(f: (s: Storage) => T): T | undefined {
  try {
    return globalThis.localStorage ? f(globalThis.localStorage) : undefined;
  } catch {
    return undefined;
  }
}

function parseJson(raw: string | null | undefined): unknown {
  if (!raw) return undefined;
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return undefined;
  }
}

export interface AccountStore<T> {
  /** The account's value (the same object until it changes). */
  get(): T;
  /** Replaces the value by `change` of it. `change` must be pure: before the session is read it is applied again to the account's own value. */
  update(change: (now: T) => T): void;
  subscribe(listener: () => void): () => void;
  /** For tests: forget what is in memory. */
  reset(): void;
}

interface Reader {
  key: AccountEntry;
  /** The account changed, or its entry did. */
  reread(): void;
  reset(): void;
}
const readers = new Set<Reader>();

/** One entry of the account's, kept as JSON. `parse` takes whatever was stored (undefined: nothing) and makes it valid. */
export function accountStore<T>(key: AccountEntry, parse: (stored: unknown) => T): AccountStore<T> {
  let value: { now: T } | null = null;
  let early: ((now: T) => T)[] = [];
  const listeners = new Set<() => void>();

  const get = (): T => {
    if (!value) {
      const who = account;
      value = { now: parse(who === undefined ? undefined : parseJson(withStorage((s) => s.getItem(accountKey(key, who))))) };
    }
    return value.now;
  };
  const notify = () => {
    for (const l of [...listeners]) l();
  };
  const update = (change: (now: T) => T) => {
    const before = get();
    const next = change(before);
    if (next === before) return;
    value = { now: next };
    const who = account;
    if (who === undefined) early.push(change);
    else withStorage((s) => s.setItem(accountKey(key, who), JSON.stringify(next)));
    notify();
  };
  const reset = () => {
    value = null;
    early = [];
    notify();
  };
  const reread = () => {
    value = null;
    const waiting = early;
    if (account !== undefined) early = [];
    if (account !== undefined && waiting.length) update((now) => waiting.reduce((v, change) => change(v), now));
    notify();
  };
  readers.add({ key, reread, reset });
  return {
    get,
    update,
    reset,
    subscribe: (l) => {
      listeners.add(l);
      return () => listeners.delete(l);
    },
  };
}

/** The desktops an account hid from Home (`hidden-desktops.ts`), kept per account under its own key since before this module. */
export const hiddenDesktopsKey = (who: string): string => `cua.hiddenDesktops:${who}`;

/** `extra` put with `own`: lists one after the other, records key by key. */
function join(extra: unknown, own: unknown): unknown {
  if (Array.isArray(extra) && Array.isArray(own)) return [...new Set([...(extra as unknown[]), ...(own as unknown[])])];
  if (extra && own && typeof extra === "object" && typeof own === "object" && !Array.isArray(extra) && !Array.isArray(own)) {
    const out: Record<string, unknown> = { ...own };
    for (const [k, v] of Object.entries(extra)) out[k] = Object.hasOwn(out, k) ? join(v, out[k]) : v;
    return out;
  }
  return extra ?? own;
}

/** Moves entries that belong to no account to `who`, or drops them. */
function takeOver(who: string): void {
  const fromSignedOut = isAccount(who) && !withStorage((s) => s.getItem(UNOWNED_KEY));
  for (const [entry, carried] of Object.entries(CARRIED) as [AccountEntry, boolean][]) {
    for (const from of fromSignedOut ? [entry, accountKey(entry, SIGNED_OUT)] : [entry])
      withStorage((s) => {
        const stored = parseJson(s.getItem(from));
        if (carried && stored !== undefined) {
          if (!isAccount(who)) s.setItem(UNOWNED_KEY, "1");
          const key = accountKey(entry, who);
          s.setItem(key, JSON.stringify(join(stored, parseJson(s.getItem(key)))));
        }
        s.removeItem(from);
      });
  }
}

const accountListeners = new Set<() => void>();
const leaveListeners = new Set<(who: string) => void>();

/** Calls `f` with the account that was signed out of or switched from, for what is kept about it elsewhere. */
export function onAccountLeft(f: (who: string) => void): () => void {
  leaveListeners.add(f);
  return () => leaveListeners.delete(f);
}

/** The account signed in now (`SIGNED_OUT`: none), as the session read says. */
export function setStorageAccount(who: string): void {
  if (who === account) return;
  const before = account ?? withStorage((s) => s.getItem(LAST_KEY));
  account = who;
  withStorage((s) => s.setItem(LAST_KEY, who));
  takeOver(who);
  if (isAccount(before) && before !== who) {
    departures++;
    for (const l of [...leaveListeners]) l(before);
  }
  for (const r of [...readers]) r.reread();
  for (const l of [...accountListeners]) l();
}

/** The person signed out: everything kept for that account leaves this device. Signed out already, nothing changes. */
export function signOutStorage(): void {
  if (account === SIGNED_OUT) return;
  const who = account ?? withStorage((s) => s.getItem(LAST_KEY));
  if (isAccount(who))
    withStorage((s) => {
      const keys = Array.from({ length: s.length }, (_, i) => s.key(i));
      for (const k of keys) if (k?.startsWith(prefixOf(who))) s.removeItem(k);
      s.removeItem(hiddenDesktopsKey(who));
    });
  if (account === undefined) {
    // The session was never read: what has no owner on record, and what waits in memory, is this account's.
    for (const entry of Object.keys(CARRIED)) withStorage((s) => s.removeItem(entry));
    for (const r of [...readers]) r.reset();
  }
  setStorageAccount(SIGNED_OUT);
}

/** Work that outlives a wait asks this before it goes on: whether the account it was started for was left meanwhile. */
export function accountWatch(): () => boolean {
  const at = departures;
  return () => departures !== at;
}

/** The account the page's entries are kept for (undefined until the session is read). */
export function useStorageAccount(): string | undefined {
  return useSyncExternalStore(
    (l) => {
      accountListeners.add(l);
      return () => accountListeners.delete(l);
    },
    () => account,
    () => undefined,
  );
}

/** For tests: as a page just opened, before the session is read. */
export function resetAccountStorage(): void {
  account = undefined;
  for (const r of [...readers]) r.reset();
}

// Another window changed an entry of this account.
globalThis.addEventListener?.("storage", (e) => {
  if (account === undefined) return;
  for (const r of [...readers]) if (e.key === null || e.key === accountKey(r.key, account)) r.reread();
});
