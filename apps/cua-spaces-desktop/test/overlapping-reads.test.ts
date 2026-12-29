// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Reads of the daemon that overlap (a poll, and one after each change): an
// older answer, arriving last, never replaces a newer one, and a change this
// app made is read back by a read asked after it. No native layer here.
import { describe, expect, it, vi } from "vitest";
import { AppModel } from "../src/model/app-model";
import type { ListRead } from "../src/model/backend";
import { KeyvaultModel, unavailableOverview } from "../src/model/keyvault";
import { NotificationsModel } from "../src/model/notifications";
import type { Native } from "../src/native/load";
import type { AppSpace, KeyvaultClientLike, KeyvaultOverview } from "../src/native/generated/index";

/** Asks that answer when the test says, in any order. */
function held<T>() {
  const asks: { resolve(v: T): void; reject(e: Error): void }[] = [];
  return { asks, ask: () => new Promise<T>((resolve, reject) => asks.push({ resolve, reject })) };
}
const flush = () => new Promise((r) => setTimeout(r, 0));

const listOf = (...ids: string[]) =>
  ({ rows: ids.map((id) => ({ id, provider: id.split(":")[0] })), incomplete: false, reaching: 0, stale: false, notice: "" }) as unknown as ListRead;

const action = (type: string) =>
  class {
    type = type;
    constructor(public inner: unknown) {}
  };
const core = {
  appRowsToSpaces: (rows: unknown) => rows,
  appCreatesSettle: (creates: unknown) => creates,
  AppChecklistStep: { RunAgent: 0 },
  AppCreateAction: {
    Finish: action("finish"),
    Dismiss: action("dismiss"),
    DeleteStart: action("delete-start"),
    DeleteDone: action("delete-done"),
    DeleteFail: action("delete-fail"),
  },
  appCreatesIsPending: () => false,
  appCreatesIsDeleting: () => false,
  appSpaceDetail: () => ({ removeOnly: false }),
} as unknown as Native;

/** An AppModel with only the Space list's parts, over a daemon whose list reads the test answers. */
function listing(backend: Record<string, unknown> = {}) {
  const reads = held<ListRead>();
  const model = Object.create(AppModel.prototype) as AppModel;
  const sent: string[] = [];
  Object.assign(model, {
    native: core,
    backend: { loggedIn: async () => true, listRead: reads.ask, ...backend },
    registrySpaces: [],
    creates: { pending: [], deleting: [], powering: [], streaks: [] },
    roster: { spaces: [] },
    usage: new Map(),
    thumbnails: { retain: () => {}, warm: async () => {}, remove: () => {} },
    listeners: new Set(),
    selectedSpaceId: "local:a",
    listTimeout: 20,
    createAcceptTimeout: 30,
    rowsInFlight: null,
    rowsReads: 0,
    rowsInFlightRead: 0,
    rowsShownRead: 0,
    checklistReadAgents: true,
    rosterError: null,
    loaded: false,
    refreshHost: async () => {},
    recompose: () => {},
    recordFeature: () => {},
    observeChecklist: () => {},
    sendCreate: (a: { type: string }) => sent.push(a.type),
  });
  Object.defineProperty(model, "streamableSpaceIds", { value: [] });
  const ids = () => model.registrySpaces.map((s) => s.id);
  return { model, reads: reads.asks, sent, ids };
}
const space = (id: string) => ({ id, name: id, provider: "local" }) as unknown as AppSpace;

describe("the Space list", () => {
  it("reads again after a delete, though a read from before it is on its way", async () => {
    const { model, reads, ids } = listing({ remove: async () => {} });
    const poll = model.refresh();
    model.delete(space("local:b"));
    await flush();
    expect(reads).toHaveLength(2);
    reads[1]!.resolve(listOf("local:a"));
    await flush();
    // The poll's answer still lists it.
    reads[0]!.resolve(listOf("local:a", "local:b"));
    await poll;
    expect(ids()).toEqual(["local:a"]);
  });

  it.each([
    ["a rename", (m: AppModel) => m.rename(space("local:a"), "studio")],
    ["a Space added by address", (m: AppModel) => m.addByAddress("https://10.0.0.5", null, null)],
  ])("reads again after %s", async (_, change) => {
    const { model, reads } = listing({ rename: async () => {}, add: async () => {} });
    const poll = model.refresh();
    const done = change(model);
    await flush();
    expect(reads).toHaveLength(2);
    for (const r of reads) r.resolve(listOf("local:a"));
    await Promise.all([poll, done]);
  });

  it("does not say the list failed when only an older read did", async () => {
    const { model, reads } = listing();
    const older = model.refresh();
    model["rowsInFlight"] = null;
    const newer = model.refresh();
    reads[1]!.resolve(listOf("local:a"));
    await newer;
    reads[0]!.reject(new Error("connection closed"));
    await older;
    expect(model.rosterError).toBeNull();
  });

  it("keeps a created Space's row until a read lists it", async () => {
    const { model, reads, sent } = listing({ create: async () => "local:new" });
    const follow = (model as unknown as { followCreate(args: object, id: string): Promise<string> }).followCreate({}, "pending:1");
    await flush();
    vi.spyOn(console, "warn").mockImplementation(() => {});
    reads[0]!.reject(new Error("the daemon restarted"));
    await follow;
    expect(sent).toEqual(["finish"]);
  });
});

describe("the Keyvault", () => {
  it("keeps the newer overview when an older read answers last", async () => {
    const reads = held<KeyvaultOverview>();
    const kv = new KeyvaultModel(
      { KvSelection: { Category: class {} }, KvCategory: { All: 0 }, kvSharingLabel: () => undefined } as unknown as Native,
      { overview: reads.ask } as unknown as KeyvaultClientLike,
    );
    const poll = kv.refresh();
    const afterLock = kv.refresh();
    reads.asks[1]!.resolve({ ...unavailableOverview(), availability: "locked" });
    await afterLock;
    reads.asks[0]!.resolve({ ...unavailableOverview(), itemsTotal: 3 });
    await poll;
    expect(kv.overview).toMatchObject({ availability: "locked", itemsTotal: 0 });
  });
});

describe("notifications", () => {
  const feed = (tool: (name: string) => Promise<unknown>) =>
    new NotificationsModel(
      {
        appNotificationsFromJson: (json: string) => JSON.parse(json),
        appNotificationsPlan: (_: unknown, seenMs: bigint) => ({ post: [], seenMs }),
      } as unknown as Native,
      () => tool,
      { get: () => 0n, set: () => {} },
    );

  it("does not bring a deleted entry back from an older poll", async () => {
    const polls = held<unknown>();
    const n = feed((name) => (name === "notifications_list" ? polls.ask() : Promise.resolve({})));
    const poll = n.poll();
    const gone = n.deleteEntries(["n1"]);
    await flush();
    polls.asks[1]!.resolve({ notifications: [] });
    await gone;
    polls.asks[0]!.resolve({ notifications: [{ id: "n1", at_ms: 1 }] });
    await poll;
    expect(n.feed).toEqual([]);
  });

  it("says so when the daemon refuses to mark entries read", async () => {
    const n = feed(async (name) => {
      if (name === "notifications_ack") throw new Error("the feed is read-only");
      return { notifications: [] };
    });
    await expect(n.markAllRead()).rejects.toThrow("the feed is read-only");
    await expect(n.markRead(["n1"])).rejects.toThrow("the feed is read-only");
  });
});
