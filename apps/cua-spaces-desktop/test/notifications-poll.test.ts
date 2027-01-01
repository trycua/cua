// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The notifications poll is the only thing that posts an agent's
// notification while the page is closed: a daemon call that never returns,
// or a round that throws, must not end it. No native layer here.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AppModel } from "../src/model/app-model";
import { LiveSpacesBackend, type SpacesBackend } from "../src/model/backend";
import { NotificationsModel } from "../src/model/notifications";
import { LiveGate, PendingSpacesBackend, type LiveServices } from "../src/model/pending";
import type { Native } from "../src/native/load";

const never = () => new Promise<unknown>(() => {});

/** A poll over `tool`, with what it posted. */
function polling(tool: (name: string, args?: Record<string, unknown>, signal?: AbortSignal) => Promise<unknown>) {
  let seen = 0n;
  const posted: string[] = [];
  const native = {
    appNotificationsFromJson: (json: string) => JSON.parse(json),
    appNotificationsPlan: (feed: { id: string; atMs: number }[], seenMs: bigint) => {
      const post = feed.filter((n) => BigInt(n.atMs) > seenMs);
      return { post, seenMs: post.reduce((m, n) => (BigInt(n.atMs) > m ? BigInt(n.atMs) : m), seenMs) };
    },
    appDriveSyncFromJson: (json: string) => JSON.parse(json),
  } as unknown as Native;
  const model = new NotificationsModel(native, () => tool, { get: () => seen, set: (ms) => (seen = ms) });
  model.post = (note) => posted.push(note.id);
  return { model, posted };
}

/** A daemon that keeps every call until the test answers it. */
function hanging() {
  const calls: { name: string; signal?: AbortSignal; resolve(v: unknown): void; reject(e: Error): void }[] = [];
  const tool = (name: string, _args?: Record<string, unknown>, signal?: AbortSignal) =>
    new Promise<unknown>((resolve, reject) => calls.push({ name, signal, resolve, reject }));
  return { calls, tool, of: (name: string) => calls.filter((c) => c.name === name) };
}
const READS = ["notifications_list", "volume_storage", "volume_sync_status"];
const HOUR = 3_600_000;

describe("the notifications poll", () => {
  let stop = () => {};
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    stop();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it.each(["volume_storage", "volume_sync_status"])("goes on after a %s call that never returns", async (stuck) => {
    let hung = false;
    let entries: unknown[] = [];
    const { model, posted } = polling((name) => {
      if (name === stuck && !hung) {
        hung = true;
        return never();
      }
      return Promise.resolve(name === "notifications_list" ? { notifications: entries } : {});
    });
    stop = model.startPolling();
    await vi.advanceTimersByTimeAsync(0);
    expect(hung).toBe(true);
    // The agent asks for something after the call got stuck.
    entries = [{ id: "needs-you", at_ms: 5 }];
    await vi.advanceTimersByTimeAsync(60_000);
    expect(posted).toEqual(["needs-you"]);
  });

  it("has one call of each read out while the daemon answers none, for hours", async () => {
    const { calls, tool } = hanging();
    const { model } = polling(tool);
    stop = model.startPolling();
    await vi.advanceTimersByTimeAsync(3 * HOUR);
    expect(calls.map((c) => c.name).sort()).toEqual(READS);
    // Readers beside the timer (the page) share it too.
    const visits = Array.from({ length: 20 }, () => model.poll());
    await vi.advanceTimersByTimeAsync(11_000);
    await Promise.all(visits);
    expect(calls).toHaveLength(3);
    // The readers that gave up left nothing behind: only the loop's own timer.
    expect(vi.getTimerCount()).toBeLessThanOrEqual(2);
  });

  it("posts from an answer that came after the deadline", async () => {
    const { tool, of } = hanging();
    const { model, posted } = polling(tool);
    stop = model.startPolling();
    await vi.advanceTimersByTimeAsync(60_000);
    for (const name of READS) expect(of(name)).toHaveLength(1);
    of("notifications_list")[0]!.resolve({ notifications: [{ id: "late", at_ms: 5 }] });
    await vi.advanceTimersByTimeAsync(20_000);
    of("notifications_list")[1]!.resolve({ notifications: [{ id: "late", at_ms: 5 }] });
    await vi.advanceTimersByTimeAsync(20_000);
    expect(posted).toEqual(["late"]);
  });

  it("lets go of the old connection's calls on a reconnect, and reads the new one at once", async () => {
    const old = hanging();
    let tool = old.tool;
    const { model, posted } = polling((...a) => tool(...a));
    stop = model.startPolling();
    await vi.advanceTimersByTimeAsync(HOUR);
    const visit = model.poll();
    tool = async (name) => (name === "notifications_list" ? { notifications: [{ id: "needs-you", at_ms: 5 }] } : {});
    model.reconnected();
    await visit;
    expect(posted).toEqual(["needs-you"]);
    expect(old.calls).toHaveLength(3);
    expect(old.calls.every((c) => c.signal?.aborted)).toBe(true);
    // What the old connection still says is not heard.
    old.of("notifications_list")[0]!.resolve({ notifications: [{ id: "old", at_ms: 9 }] });
    await vi.advanceTimersByTimeAsync(0);
    expect(posted).toEqual(["needs-you"]);
  });

  it("stays bounded over many reconnects, each to a daemon that hangs", async () => {
    const { calls, tool } = hanging();
    const { model } = polling(tool);
    stop = model.startPolling();
    for (let i = 0; i < 20; i++) {
      await vi.advanceTimersByTimeAsync(60_000);
      model.reconnected();
    }
    await vi.advanceTimersByTimeAsync(60_000);
    expect(calls.filter((c) => !c.signal?.aborted)).toHaveLength(3);
  });

  it("reads after every change, with at most two reads out however many changes are made", async () => {
    const { calls, tool, of } = hanging();
    const { model } = polling((name, args, signal) => (name === "notifications_delete" ? Promise.resolve({}) : tool(name, args, signal)));
    const poll = model.poll();
    const changes = Array.from({ length: 10 }, (_, i) => model.deleteEntries([`n${i}`]));
    await vi.advanceTimersByTimeAsync(0);
    expect(calls).toHaveLength(2);
    // Answers from before the last change end; one read made after it answers every change.
    of("notifications_list")[0]!.resolve({
      notifications: [
        { id: "n1", at_ms: 1 },
        { id: "n9", at_ms: 1 },
      ],
    });
    await poll;
    await vi.advanceTimersByTimeAsync(0);
    expect(calls).toHaveLength(3);
    calls[2]!.resolve({ notifications: [] });
    await vi.advanceTimersByTimeAsync(0);
    calls[1]!.resolve({ notifications: [{ id: "n9", at_ms: 1 }] });
    await Promise.all(changes);
    expect(model.feed).toEqual([]);
  });

  it("ends a change, and keeps to two reads, when every read hangs", async () => {
    const { calls, tool } = hanging();
    const { model } = polling((name, args, signal) => (name === "notifications_ack" ? Promise.resolve({}) : tool(name, args, signal)));
    stop = model.startPolling();
    for (let i = 0; i < 30; i++) {
      const change = model.markRead(["n1"]);
      await vi.advanceTimersByTimeAsync(11_000);
      await change;
    }
    expect(calls.filter((c) => c.name === "notifications_list")).toHaveLength(2);
    expect(calls).toHaveLength(4);
  });

  it.each([
    ["the feed", false],
    ["the Volume", true],
  ])("does nothing more when stopped while %s is being read", async (_, answered) => {
    const { calls, tool } = hanging();
    const { model, posted } = polling((name, args, signal) =>
      answered && name === "notifications_list" ? Promise.resolve({ notifications: [] }) : tool(name, args, signal),
    );
    let told = 0;
    model.onChange = () => told++;
    const end = model.startPolling();
    await vi.advanceTimersByTimeAsync(1000);
    const [asked, toldBefore] = [calls.length, told];
    expect(asked).toBe(answered ? 2 : 1);
    end();
    expect(vi.getTimerCount()).toBe(0);
    expect(calls.every((c) => c.signal?.aborted)).toBe(true);
    for (const c of calls) c.resolve({ backend: "s3", notifications: [{ id: "after", at_ms: 5 }] });
    await vi.advanceTimersByTimeAsync(HOUR);
    await model.poll();
    expect(calls).toHaveLength(asked);
    expect(told).toBe(toldBefore);
    expect(posted).toEqual([]);
    expect(model.driveBackend).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("does nothing more when stopped with an answer already on its way, or between rounds", async () => {
    const { calls, tool } = hanging();
    const { model, posted } = polling(tool);
    const end = model.startPolling();
    calls[0]!.resolve({ notifications: [{ id: "after", at_ms: 5 }] });
    end();
    await vi.advanceTimersByTimeAsync(HOUR);
    expect(posted).toEqual([]);
    expect(calls).toHaveLength(1);

    let asked = 0;
    const idle = polling(async () => (asked++, {}));
    const endIdle = idle.model.startPolling();
    await vi.advanceTimersByTimeAsync(0);
    expect(asked).toBe(3);
    endIdle();
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(HOUR);
    expect(asked).toBe(3);
  });

  it("posts each entry once when one of them cannot be posted, or the marker cannot be saved", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const entries = ["a", "b", "c"].map((id, i) => ({ id, at_ms: i + 1 }));
    const { model } = polling(async (name) => (name === "notifications_list" ? { notifications: entries } : {}));
    const tried: string[] = [];
    model.post = (note) => {
      tried.push(note.id);
      if (note.id === "b") throw new Error("the system refused it");
    };
    model["seen"].set = () => {
      throw new Error("the disk is full");
    };
    stop = model.startPolling();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(tried).toEqual(["a", "b", "c"]);
  });

  it("goes on after a round that throws", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    let entries: unknown[] = [{ id: "first", at_ms: 1 }];
    const { model, posted } = polling((name) => Promise.resolve(name === "notifications_list" ? { notifications: entries } : {}));
    let broken = true;
    model.onChange = () => {
      if (broken) throw new Error("the menu could not be drawn");
    };
    stop = model.startPolling();
    await vi.advanceTimersByTimeAsync(0);
    broken = false;
    entries = [...entries, { id: "second", at_ms: 2 }];
    await vi.advanceTimersByTimeAsync(10_000);
    expect(posted).toEqual(["first", "second"]);
  });

  it("keeps the last sync line when the Volume does not answer in time, and clears it when it refuses", async () => {
    let answer: () => Promise<unknown> = () => Promise.resolve({ backend: "s3", pending: 1 });
    const { model } = polling(() => answer());
    await model.refreshSync();
    const stuck: ((e: Error) => void)[] = [];
    answer = () => new Promise((_, reject) => stuck.push(reject));
    const late = model.refreshSync();
    await vi.advanceTimersByTimeAsync(30_000);
    await late;
    expect(model.driveBackend).toBe("s3");
    expect(model.driveSync).toMatchObject({ pending: 1 });
    const refused = model.refreshSync();
    expect(stuck).toHaveLength(2);
    for (const reject of stuck) reject(new Error("no Volume"));
    await refused;
    expect(model.driveBackend).toBeNull();
    expect(model.driveSync).toBeNull();
  });
});

describe("the poll's way to the SDK", () => {
  it("hands the signal to the SDK call", async () => {
    const seen: unknown[] = [];
    const live = Object.create(LiveSpacesBackend.prototype) as LiveSpacesBackend;
    Object.assign(live, {
      cua: { spaces: () => ({ callToolJson: async (...args: unknown[]) => (seen.push(args), { isError: false, text: "{}" }) }) },
    });
    const pending = new PendingSpacesBackend(new LiveGate<LiveServices>());
    pending.replace(live as SpacesBackend);
    const { signal } = new AbortController();
    await pending.tool("notifications_list", {}, signal);
    await pending.tool("notifications_ack", { ids: [] });
    expect(seen).toEqual([
      ["notifications_list", "{}", { signal }],
      ["notifications_ack", '{"ids":[]}', undefined],
    ]);
  });

  it("is told of every new connection", () => {
    const model = Object.create(AppModel.prototype) as AppModel;
    const reconnected = vi.fn();
    Object.assign(model, {
      onAttached: [reconnected],
      account: null,
      identity: null,
      changed: () => {},
      refresh: async () => {},
      keyvault: { refresh: async () => {} },
      devices: { refresh: async () => {} },
    });
    model.attachLive();
    expect(reconnected).toHaveBeenCalledOnce();
  });
});
