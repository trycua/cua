// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The outbox driver: writes down what the person sends before anything is posted, keeps it sealed on disk, and does
 * what the app core's outbox state machine says (`outbox.reduce`, `libs/cua/crates/cua-spaces-app-core/src/phone/outbox.rs`):
 * post a claimed message, look for one found after a quit, wake for a retry. The rules (exactly once, in order per
 * Space, back off on a lost connection, give up loudly after five real failures) are the core's, the same ones the
 * Mac and web apps use to keep an onboarding message; this file runs the clock and the network.
 *
 * Where the core is not linked there is no state machine to ask: a send then goes straight to the backend and a failure
 * is the caller's (no queue is faked).
 */

import * as Crypto from "expo-crypto";

import { core } from "../core";
import {
  outboxFound,
  outboxInitial,
  outboxReduce,
  outboxView,
  type EntryLite,
  type OutboxAction,
  type OutboxEffect,
  type OutboxState,
  type OutboxView,
  type OutMessage,
} from "../core/phone";
import type { Backend, TaskResult, ThreadEntry } from "../data/types";
import { errorText, isNetworkError } from "./network";
import { readPatiently, type SealedStore } from "./sealed";

const SLOT = "outbox";
/** How many of a thread's newest entries are read to find a message or an answer in it. */
const LOOK_BACK = 80;

export interface SendInput {
  space: string;
  kind?: "post" | "answer" | "task";
  text?: string;
  replyTo?: number | null;
  mode?: "send" | "queue" | "steer";
  /** What posting needs beyond the text: the view, the steered agent, the answer, the task request. */
  extra?: Record<string, unknown> | null;
}

export interface Delivered {
  id: string;
  space: string;
  kind: string;
  entry: ThreadEntry | null;
  task: TaskResult | null;
}

export interface OutboxDeps {
  store: SealedStore;
  backend(): Backend | null;
  me(): string | null;
  now?(): number;
  newId?(): string;
}

const EMPTY_VIEW: OutboxView = { rows: [], banner: null, waiting: 0, failed: 0 };

export const randomId = (): string => {
  try {
    const id = Crypto.randomUUID?.();
    if (id) return id;
  } catch {
    /* fall through */
  }
  return `m${Date.now().toString(36)}${Math.random().toString(36).slice(2, 10)}`;
};

export class OutboxDriver {
  private state: OutboxState | null = outboxInitial();
  private version = 0;
  private readonly listeners = new Set<() => void>();
  private readonly deliveredListeners = new Set<(d: Delivered) => void>();
  private readonly waiters = new Map<string, { resolve(d: Delivered): void; reject(e: Error): void }>();
  /** This driver is finished (sign-out, another account): it posts, saves and wakes nothing any more. */
  private closed = false;
  /** The saved outbox could not be read, so it is left as it is for the next launch rather than written over. */
  private unread = false;
  private persisting: Promise<void> = Promise.resolve();
  private timer: ReturnType<typeof setTimeout> | null = null;
  private timerAt = 0;
  /**
   * Messages an earlier launch may have posted without hearing back, by id, with when it claimed them (the core moves
   * that time with each claim). Each is looked for in its thread before it is posted.
   */
  private readonly unverified = new Map<string, number>();
  readonly ready: Promise<void>;
  private readonly now: () => number;
  private readonly newId: () => string;

  constructor(private readonly deps: OutboxDeps) {
    this.now = deps.now ?? Date.now;
    this.newId = deps.newId ?? randomId;
    this.ready = this.load();
  }

  /* ---- reading ---- */

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };
  getVersion = (): number => this.version;

  /** What the thread (or Home, with no Space) draws. */
  view(space?: string | null): OutboxView {
    if (!this.state) return EMPTY_VIEW;
    return outboxView(this.state, space) ?? EMPTY_VIEW;
  }

  message(id: string): OutMessage | undefined {
    return this.state?.messages.find((m) => m.id === id);
  }

  /** Messages that wait, sending or failed, for a Space (for the composer's "1 queued" and Home's count). */
  pendingCount(space?: string | null): number {
    return this.state ? this.state.messages.filter((m) => m.state !== "delivered" && (!space || m.space === space)).length : 0;
  }

  /** Called with each message the daemon took, so the thread shows its entry at once. */
  onDelivered(fn: (d: Delivered) => void): () => void {
    this.deliveredListeners.add(fn);
    return () => this.deliveredListeners.delete(fn);
  }

  /* ---- sending ---- */

  /** Writes it down and sends it; `done` settles when the daemon has it (or it gave up). */
  async send(input: SendInput): Promise<{ id: string; done: Promise<Delivered> }> {
    await this.ready;
    const id = this.newId();
    const kind = input.kind ?? "post";
    const done = new Promise<Delivered>((resolve, reject) => this.waiters.set(id, { resolve, reject }));
    // A caller that never awaits `done` must not raise an unhandled rejection when the message is later deleted.
    done.catch(() => {});
    if (this.closed) {
      this.waiters.get(id)!.reject(new Error("Signed out."));
      this.waiters.delete(id);
      return { id, done };
    }
    if (!this.state) {
      // No state machine: straight to the backend.
      void this.deliverDirect(id, { ...input, kind });
      return { id, done };
    }
    this.apply({
      type: "send",
      nowMs: this.now(),
      id,
      space: input.space,
      kind,
      text: input.text ?? "",
      replyTo: input.replyTo ?? null,
      mode: input.mode ?? "send",
      extra: input.extra ?? null,
    });
    return { id, done };
  }

  retry(id: string): void {
    this.apply({ type: "retry", nowMs: this.now(), id });
  }

  discard(id: string, why = "Deleted before it was sent."): void {
    this.apply({ type: "discard", nowMs: this.now(), id });
    this.waiters.get(id)?.reject(new Error(why));
    this.waiters.delete(id);
  }

  /**
   * Drops the answers waiting here for requests that `entries` (of `space`'s thread) show as answered, by whoever it
   * was: the daemon takes one answer per request, so they can only be refused, and would hold every message behind them.
   */
  dropAnswered(space: string, entries: readonly ThreadEntry[]): void {
    if (!this.state) return;
    const answered = new Set(entries.flatMap((e) => (e.answer ? [e.answer.approval] : [])));
    for (const m of this.state.messages)
      if (m.space === space && m.kind === "answer" && (m.state === "queued" || m.state === "failed") && answered.has(m.extra?.approval as number))
        this.discard(m.id, "That request was already answered.");
  }

  /** The reachability the app saw: a poll that failed on the connection, or any call that worked. */
  setOnline(online: boolean): void {
    if (this.state && this.state.online === online) return;
    this.apply({ type: "online", nowMs: this.now(), online });
  }

  /** The app came to the foreground or a timer fired: retry what is due. */
  tick(): void {
    this.apply({ type: "tick", nowMs: this.now() });
  }

  /**
   * The account (or the screen tree) this driver belongs to is gone. What it was posting is not taken back, but nothing
   * else is sent, no timer fires and nothing is saved: the messages were this account's, never the next one's.
   */
  close(): void {
    if (this.closed) return;
    this.closed = true;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    for (const w of this.waiters.values()) w.reject(new Error("Signed out."));
    this.waiters.clear();
  }

  /* ---- the state machine ---- */

  private async load(): Promise<void> {
    if (!this.state) return;
    try {
      const raw = await readPatiently(this.deps.store, SLOT).catch(() => {
        this.unread = true;
        return null;
      });
      if (raw) {
        const saved = JSON.parse(raw) as OutboxState;
        if (saved && saved.schema === this.state.schema && Array.isArray(saved.messages)) this.state = { ...saved, online: true, lost: 0 };
      }
    } catch {
      /* a saved outbox that makes no sense is dropped; nothing is posted from a guess */
    }
    if (this.closed) return;
    // A task has no thread yet to look in; the daemon takes the same client id as the same task, so it just goes again.
    for (const m of this.state.messages) if (m.kind !== "task" && m.state !== "delivered" && m.claimedMs != null) this.unverified.set(m.id, m.claimedMs);
    // Whatever was being posted when the app quit is looked for in its thread, never posted blindly.
    this.apply({ type: "resume", nowMs: this.now() });
    // A new launch is a fresh chance: what waited out a lost connection last time (and its backoff) goes now.
    this.apply({ type: "online", nowMs: this.now(), online: true });
  }

  private apply(action: OutboxAction): void {
    if (!this.state || this.closed) return;
    const r = outboxReduce(this.state, action);
    if (!r) return;
    this.state = r.state;
    this.persist();
    this.bump();
    for (const e of r.effects) void this.run(e);
    this.settleFailed();
  }

  private persist(): void {
    if (this.unread) return;
    const snapshot = JSON.stringify(this.state);
    this.persisting = this.persisting.then(() => this.deps.store.set(SLOT, snapshot)).catch(() => {});
  }

  private bump(): void {
    this.version++;
    for (const l of this.listeners) l();
  }

  /** A message that gave up rejects whoever waits on it. */
  private settleFailed(): void {
    if (!this.state) return;
    for (const m of this.state.messages) {
      if (m.state === "failed" && this.waiters.has(m.id)) {
        this.waiters.get(m.id)!.reject(new Error(m.error ?? "The computer did not take it."));
        this.waiters.delete(m.id);
      }
    }
  }

  private async run(e: OutboxEffect): Promise<void> {
    if (e.type === "wakeAt") return this.wake(e.atMs);
    if (e.type === "verifyDelivery") return this.verify(e.id);
    // The claim is on disk before the post leaves, so a quit in between is looked up in the thread, not posted blindly.
    await this.persisting;
    if (this.closed) return;
    return this.deliver(e.id);
  }

  private wake(atMs: number): void {
    if (this.timer && this.timerAt <= atMs) return;
    if (this.timer) clearTimeout(this.timer);
    this.timerAt = atMs;
    this.timer = setTimeout(
      () => {
        this.timer = null;
        this.tick();
      },
      Math.max(0, atMs - this.now()),
    );
  }

  private async post(
    backend: Backend,
    m: { space: string; kind: string; text: string; replyTo: number | null; mode: string; extra: Record<string, unknown> | null; id: string },
  ): Promise<Delivered> {
    const extra = m.extra ?? {};
    if (m.kind === "task") {
      if (!backend.startTask) throw new Error(backend.capabilities.why.startTask ?? "This account cannot start a task from the phone yet.");
      const task = await (typeof extra.host === "string"
        ? backend.startTask(extra.request as never, { host: extra.host })
        : backend.startTask(extra.request as never));
      return { id: m.id, space: task.space, kind: m.kind, entry: null, task };
    }
    if (m.kind === "answer") {
      const entry = await backend.answer(m.space, extra.approval as number, extra.approve === true, {
        scope: (extra.scope as "once" | "space" | undefined) ?? undefined,
        clientId: m.id,
      });
      return { id: m.id, space: m.space, kind: m.kind, entry, task: null };
    }
    const entry = await backend.post(m.space, m.text, {
      replyTo: m.replyTo,
      view: (extra.view as never) ?? null,
      clientId: m.id,
      mode: (m.mode as "send" | "queue" | "steer") ?? "send",
      agent: (extra.agent as string | undefined) ?? null,
    });
    return { id: m.id, space: m.space, kind: m.kind, entry, task: null };
  }

  private async deliver(id: string): Promise<void> {
    const m = this.message(id);
    if (!m) return;
    const backend = this.deps.backend();
    if (!backend) return this.apply({ type: "deliveryFailed", nowMs: this.now(), id, network: true, error: "" });
    try {
      if (this.unverified.has(id)) {
        const found = await this.inThread(backend, m);
        if (this.closed) return;
        this.unverified.delete(id);
        if (found) return this.apply({ type: "threadHas", nowMs: this.now(), id, found });
      }
      const d = await this.post(backend, m);
      this.apply({ type: "delivered", nowMs: this.now(), id });
      for (const l of this.deliveredListeners) l(d);
      this.waiters.get(id)?.resolve(d);
      this.waiters.delete(id);
    } catch (e) {
      // An answer the computer refused may be too late: the thread says whether the request has one.
      const page = m.kind === "answer" && !isNetworkError(e) ? await backend.readThread(m.space, { limit: LOOK_BACK }).catch(() => null) : null;
      this.failed(id, e);
      if (page) this.dropAnswered(m.space, page.entries);
    }
  }

  private failed(id: string, e: unknown): void {
    const network = isNetworkError(e);
    this.apply({ type: "deliveryFailed", nowMs: this.now(), id, network, error: errorText(e) });
    // A delivery that fails on the connection is the app's first news that it is offline.
    if (network) this.setOnline(false);
  }

  /** Without a state machine: one try, the failure is the caller's. */
  private async deliverDirect(id: string, input: SendInput & { kind: string }): Promise<void> {
    const backend = this.deps.backend();
    try {
      if (!backend) throw new Error("Not connected.");
      const d = await this.post(backend, {
        id,
        space: input.space,
        kind: input.kind,
        text: input.text ?? "",
        replyTo: input.replyTo ?? null,
        mode: input.mode ?? "send",
        extra: input.extra ?? null,
      });
      for (const l of this.deliveredListeners) l(d);
      this.waiters.get(id)?.resolve(d);
    } catch (e) {
      this.waiters.get(id)?.reject(e instanceof Error ? e : new Error(errorText(e)));
    }
    this.waiters.delete(id);
  }

  /** A message that was being posted when the app quit: is it already in the thread? */
  private async verify(id: string): Promise<void> {
    const m = this.message(id);
    if (!m) return;
    if (!this.unverified.has(id)) return this.apply({ type: "threadHas", nowMs: this.now(), id, found: false });
    const backend = this.deps.backend();
    if (!backend) return this.apply({ type: "deliveryFailed", nowMs: this.now(), id, network: true, error: "" });
    try {
      const found = await this.inThread(backend, m);
      this.unverified.delete(id);
      this.apply({ type: "threadHas", nowMs: this.now(), id, found });
    } catch (e) {
      // Cannot tell yet. It counts like a post that failed (tried again later, given up on after five refusals), and as it
      // is still unverified the next try looks again first: nothing is posted twice.
      this.failed(id, e);
    }
  }

  /** Whether `m` is in its Space's thread already, as of when it was first claimed. */
  private async inThread(backend: Backend, m: OutMessage): Promise<boolean> {
    const page = await backend.readThread(m.space, { limit: LOOK_BACK });
    const lite: EntryLite[] = page.entries.map((e) => ({
      id: e.id,
      clientId: e.clientId ?? e.answer?.clientId ?? null,
      authorId: e.author.id,
      text: e.text,
      tsMs: e.tsMs,
    }));
    return outboxFound({ ...m, claimedMs: this.unverified.get(m.id) ?? m.claimedMs }, lite, this.deps.me() ?? page.me ?? "") ?? false;
  }
}

/** Whether the outbox can hold messages at all here (the app core is linked). */
export const outboxAvailable = (): boolean => core.available && outboxInitial() !== null;
