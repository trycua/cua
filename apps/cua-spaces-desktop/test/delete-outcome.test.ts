// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// `spaces.delete`: a page that asks to wait hears how the delete ended. The
// host has nowhere else to say that one failed (the page draws no banner), so
// an answer given before the end read as "Deleted" for a Space still running.
// No native layer here.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BridgeContext } from "../src/bridge/context";
import { BridgeRegistry } from "../src/bridge/host";
import { spacesMethods } from "../src/bridge/spaces";
import { AppModel } from "../src/model/app-model";
import type { Native } from "../src/native/load";

const action = (type: string) =>
  class {
    type = type;
    constructor(public inner: { id: string }) {}
  };
/** The core's rules a delete goes through. */
const core = {
  AppCreateAction: {
    Dismiss: action("dismiss"),
    DeleteStart: action("delete-start"),
    DeleteDone: action("delete-done"),
    DeleteFail: action("delete-fail"),
  },
  appCreatesIsPending: (id: string) => id.startsWith("pending:"),
  appCreatesIsDeleting: (c: { deleting: { id: string }[] }, id: string) => c.deleting.some((d) => d.id === id),
  appSpaceDetail: () => ({ removeOnly: false }),
  appDeleteFailedText: (name: string, error: string) => `Couldn't delete ${name}: ${error}`,
} as unknown as Native;

const CLOUD = "relay:m1/sandbox";

/** The bridge's `spaces.delete` over a model with only the Space list's parts, whose SDK delete ends when the test says. */
function host() {
  const ends: { resolve(): void; reject(e: Error): void }[] = [];
  const removed: [string, boolean][] = [];
  const sent: string[] = [];
  const refresh = vi.fn(async () => {});
  const model = Object.create(AppModel.prototype) as AppModel;
  Object.assign(model, {
    native: core,
    backend: {
      remove: (id: string, removeOnly: boolean) => {
        removed.push([id, removeOnly]);
        return new Promise<void>((resolve, reject) => ends.push({ resolve, reject }));
      },
    },
    creates: { pending: [], deleting: [], powering: [], streaks: [] },
    roster: {
      spaces: [
        { id: CLOUD, name: "sandbox" },
        { id: "pending:1", name: "new" },
      ],
    },
    usage: new Map(),
    thumbnails: { remove: () => {} },
    recordFeature: () => {},
    detail: () => ({}),
    refresh,
    sendCreate: (a: { type: string; inner: { id: string } }) => {
      sent.push(a.type);
      const others = model.creates.deleting.filter((d) => d.id !== a.inner.id);
      model.creates = { ...model.creates, deleting: a.type === "delete-start" ? [...others, a.inner as (typeof others)[number]] : others };
    },
  });
  Object.defineProperty(model, "sidebar", { value: {} });
  Object.defineProperty(model, "statusLine", { value: "" });
  const registry = new BridgeRegistry();
  registry.register(spacesMethods({ model, ui: {}, events: {} } as unknown as BridgeContext));
  const ask = (args: Record<string, unknown>) => {
    const answer = registry.dispatch({ id: "d", method: "spaces.delete", args });
    let answered = false;
    void answer.then(() => (answered = true));
    return { answer, answered: () => answered };
  };
  return { model, ends, removed, sent, refresh, ask };
}
const flush = () => new Promise((r) => setTimeout(r, 0));

beforeEach(() => void vi.spyOn(console, "warn").mockImplementation(() => {}));
afterEach(() => void vi.restoreAllMocks());

describe("a page that waits for a delete", () => {
  it("hears why it failed, with the Space back in the list", async () => {
    const h = host();
    const { answer, answered } = h.ask({ id: CLOUD, wait: true });
    await flush();
    // The row says Deleting meanwhile.
    expect(h.model.isDeleting(CLOUD)).toBe(true);
    expect(answered()).toBe(false);
    h.ends[0]!.reject(new Error("the cloud refused: credentials expired"));
    expect(await answer).toEqual({ id: "d", ok: false, error: { code: "failed", message: "the cloud refused: credentials expired" } });
    expect(h.model.isDeleting(CLOUD)).toBe(false);
  });

  it("is answered once the Space is gone", async () => {
    const h = host();
    const { answer, answered } = h.ask({ id: CLOUD, removeOnly: true, wait: true });
    await flush();
    expect(answered()).toBe(false);
    h.ends[0]!.resolve();
    expect(await answer).toMatchObject({ ok: true });
    expect(h.removed).toEqual([[CLOUD, true]]);
    expect(h.sent).toEqual(["delete-start", "delete-done"]);
  });

  it("is not told a deleted Space is still there when only the list could not be read after it", async () => {
    const h = host();
    h.refresh.mockRejectedValue(new Error("the daemon restarted"));
    const { answer } = h.ask({ id: CLOUD, wait: true });
    await flush();
    h.ends[0]!.resolve();
    expect(await answer).toMatchObject({ ok: true });
    expect(h.sent).toEqual(["delete-start", "delete-done"]);
  });

  it("is not told a Space is deleted while an earlier delete of it still runs", async () => {
    const h = host();
    const first = h.ask({ id: CLOUD, wait: true });
    await flush();
    expect(await h.ask({ id: CLOUD, wait: true }).answer).toMatchObject({ ok: false, error: { message: "sandbox is already going." } });
    expect(h.removed).toHaveLength(1);
    h.ends[0]!.resolve();
    expect(await first.answer).toMatchObject({ ok: true });
  });

  it("is answered at once for a failed create, which only leaves the list", async () => {
    const h = host();
    expect(await h.ask({ id: "pending:1", wait: true }).answer).toMatchObject({ ok: true });
    expect(h.sent).toEqual(["dismiss"]);
    expect(h.removed).toEqual([]);
  });
});

describe("a caller that does not wait", () => {
  it("gets the list at once with the row deleting, and a failure restores the row", async () => {
    const h = host();
    const r = await h.ask({ id: CLOUD }).answer;
    expect(r).toMatchObject({ ok: true, result: { spaces: [{ deleting: true }, { deleting: false }] } });
    h.ends[0]!.reject(new Error("no answer"));
    await flush();
    expect(h.sent).toEqual(["delete-start", "delete-fail"]);
    expect(h.model.banner).toBe("Couldn't delete sandbox: no answer");
  });
});
