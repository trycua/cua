// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Answers that arrive after the page moved on: a read from before a change,
// another Space's thread, an earlier sign-in, a closed picker, another
// account's code. What shows is always what was asked for last.

import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { resetConnectState, useConnectors, useDeviceSignIn, closeDeviceSignIn, type ConnectOutcome } from "../../hooks/use-connectors";
import { resetAccountStorage, setStorageAccount } from "../../lib/account-storage";
import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import type { AgentChat } from "../agents-dm";
import { useAgentDm } from "../agents-dm";
import type { PairingCode } from "../contracts/devices";
import { unavailableCore, type CoreClient } from "../core";
import { useJoinWithCode } from "../join";
import { BridgeProvider } from "../index";
import { useLinks, useShareSettings, type ShareLink, type ShareSettings } from "../links";
import type { ThreadEntry, ThreadPage } from "../ops/thread";
import { usePairingCode } from "../pairing";
import type { ShareEntry, ShareInput, ShareSheetAction, ShareSheetState } from "../contracts/share";
import { createSettingsFeature, type NotificationsData } from "../settings-feature";
import { ShareStore } from "../share";
import { SpaceDetailStore, WINDOWS_REFRESH_MS } from "../space-detail";
import { BridgeStore, type SessionData } from "../store";
import { TeleportStore } from "../teleport";
import { useSpaceThread } from "../thread";
import { useVolume, VOLUME_SYNC_POLL_MS } from "../volume";
import { testCore, until, wasmBuilt } from "./testCore";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: Error) => void;
  const promise = new Promise<T>((a, b) => ((resolve = a), (reject = b)));
  return { promise, resolve, reject };
}

type Override = Record<string, (args: never) => Promise<unknown>>;

/** The demo host with some operations answered by the test, and no events of its own. */
function host(override: Override): DataAdapter {
  const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  return Object.assign(Object.create(demo) as DataAdapter, {
    subscribe: () => () => {},
    call: ((op: string, args: never) => (override[op] ? override[op](args) : demo.call(op as never, args))) as DataAdapter["call"],
  });
}

const core = () => unavailableCore("test: no core");
const flush = async () => {
  for (let i = 0; i < 40; i++) await Promise.resolve();
};
const wrap =
  (adapter: DataAdapter, c: CoreClient = core()) =>
  ({ children }: { children?: ReactNode }) => (
    <BridgeProvider adapter={adapter} core={c} storeOptions={{ tickMs: 60_000 }}>
      {children}
    </BridgeProvider>
  );

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("a refresh while a read is on its way", () => {
  it("reads again after it, once for all who asked, and answers with what is newer", async () => {
    const reads: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      "machines.list": () => {
        const d = deferred<unknown>();
        reads.push(d);
        return d.promise;
      },
      "clouds.status": async () => null,
    });
    const store = new BridgeStore(adapter, core());
    void store.refresh("machines");
    // The host changed after that read started.
    let done = 0;
    void store.refresh("machines").then(() => done++);
    void store.refresh("machines").then(() => done++);
    reads[0]!.resolve([]);
    await flush();
    expect(done).toBe(0);
    expect(reads).toHaveLength(2);
    reads[1]!.resolve([]);
    await flush();
    expect(done).toBe(2);
    expect(reads).toHaveLength(2);
    store.dispose();
  });

  it("does so for the settings pages too", async () => {
    const reads: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      "experiments.get": () => {
        const d = deferred<unknown>();
        reads.push(d);
        return d.promise;
      },
    });
    const store = createSettingsFeature({ adapter, core: core() } as never, Date.now);
    void store.refresh("experiments");
    let done = false;
    void store.refresh("experiments").then(() => (done = true));
    reads[0]!.resolve({});
    await flush();
    expect(done).toBe(false);
    expect(reads).toHaveLength(2);
  });
});

describe("a setting that could not be saved", () => {
  it("goes back alone: one saved meanwhile stays", async () => {
    const theme = deferred<unknown>();
    const demo = createDemoAdapter({ latencyMs: 0 });
    const adapter = host({
      "settings.get": () => demo.call("settings.get", {}),
      "settings.set": (a: { key: string; value: unknown }) => (a.key === "theme" ? theme.promise : demo.call("settings.set", a as never)),
    } as unknown as Override);
    const store = new BridgeStore(adapter, core());
    await store.refresh("settings");
    const values = () => (store.get("settings").data as { values: { theme: string; hotkey: string } }).values;
    const was = values().theme;
    const failing = store.updateSetting("theme", was === "dark" ? "light" : "dark").catch(() => "failed");
    await store.updateSetting("hotkey", "Alt+Space");
    theme.reject(new Error("disk full"));
    expect(await failing).toBe("failed");
    expect(values()).toMatchObject({ theme: was, hotkey: "Alt+Space" });
    store.dispose();
  });
});

describe("two settings changes under way", () => {
  /** A host whose answers to a change the test gives, each with all the settings as they were saved at that point. */
  async function changing() {
    const demo = createDemoAdapter({ latencyMs: 0 });
    const first = (await demo.call("settings.get", {})) as unknown as { values: Record<string, unknown> };
    const asked: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      "settings.get": async () => structuredClone(first),
      "settings.set": () => {
        const d = deferred<unknown>();
        asked.push(d);
        return d.promise;
      },
    });
    const store = new BridgeStore(adapter, core());
    await store.refresh("settings");
    const values = () => (store.get("settings").data as { values: Record<string, unknown> }).values;
    const answer = (n: number, saved: Record<string, unknown>) => asked[n]!.resolve({ ...first, values: { ...first.values, ...saved } });
    return { store, asked, values, answer, first: first.values };
  }

  it("the first one's answer does not undo the second", async () => {
    const { store, values, answer } = await changing();
    const a = store.updateSetting("theme", "dark");
    const b = store.updateSetting("hotkey", "Alt+Space");
    answer(0, { theme: "dark" });
    await a;
    expect(values()).toMatchObject({ theme: "dark", hotkey: "Alt+Space" });
    answer(1, { theme: "dark", hotkey: "Alt+Space" });
    await b;
    expect(values()).toMatchObject({ theme: "dark", hotkey: "Alt+Space" });
    store.dispose();
  });

  it("an answer that comes after a later one is not shown over it", async () => {
    const { store, values, answer } = await changing();
    const a = store.updateSetting("theme", "light");
    const b = store.updateSetting("theme", "dark");
    answer(1, { theme: "dark" });
    await b;
    answer(0, { theme: "light" });
    await a;
    expect(values().theme).toBe("dark");
    store.dispose();
  });

  it("one that fails goes back to what was saved, not to a choice that was not", async () => {
    const { store, asked, values, first } = await changing();
    const a = store.updateSetting("hotkey", "Alt+One").catch(() => "failed");
    const b = store.updateSetting("hotkey", "Alt+Two").catch(() => "failed");
    asked[0]!.reject(new Error("disk full"));
    asked[1]!.reject(new Error("disk full"));
    expect(await Promise.all([a, b])).toEqual(["failed", "failed"]);
    expect(values().hotkey).toBe(first.hotkey);
    store.dispose();
  });
});

describe("another account signed in", () => {
  beforeEach(() => {
    localStorage.clear();
    resetAccountStorage();
    setStorageAccount("ada");
  });
  afterEach(resetAccountStorage);

  type Reads = ReturnType<typeof deferred<unknown>>[];
  const asks = (reads: Reads) => () => {
    const d = deferred<unknown>();
    reads.push(d);
    return d.promise;
  };

  it("takes the Spaces and computers of the one before off the screen at once, and reads its own", async () => {
    const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
    const [adas, computers] = await Promise.all([demo.call("spaces.list", {}), demo.call("machines.list", {})]);
    const spaces: Reads = [];
    const machines: Reads = [];
    const store = new BridgeStore(host({ "spaces.list": asks(spaces), "machines.list": asks(machines), "clouds.status": async () => null }), core());
    store.ensure("spaces");
    store.ensure("machines");
    spaces[0]!.resolve(adas);
    machines[0]!.resolve(computers);
    await flush();
    expect(store.get<unknown[]>("spaces").data?.length).toBeGreaterThan(0);
    expect(store.get<unknown[]>("machines").data?.length).toBeGreaterThan(0);

    setStorageAccount("bob");
    expect(store.get("spaces")).toMatchObject({ data: undefined, isLoading: true });
    expect(store.get("machines")).toMatchObject({ data: undefined, isLoading: true });
    await flush();
    spaces.at(-1)!.resolve([]);
    machines.at(-1)!.resolve([]);
    await flush();
    expect(store.get("spaces")).toMatchObject({ data: [], isLoading: false });
    store.dispose();
  });

  it("never sees Spaces that were asked for before the switch", async () => {
    const adas = await createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true }).call("spaces.list", {});
    const spaces: Reads = [];
    const store = new BridgeStore(host({ "spaces.list": asks(spaces) }), core());
    store.ensure("spaces");
    setStorageAccount("bob");
    spaces[0]!.resolve(adas);
    await flush();
    expect(store.get("spaces").data).toBeUndefined();
    expect(spaces).toHaveLength(2);
    spaces[1]!.resolve([]);
    await flush();
    expect(store.get("spaces").data).toEqual([]);
    store.dispose();
  });

  it("does not see what an agent of the one before said", async () => {
    const said = {
      cursor: 1,
      status: "idle",
      phase: "",
      caught_up: true,
      events: [{ seq: 1, ts_ms: 1, type: "message", role: "assistant", text: "for ada only" }],
    };
    const events: Reads = [];
    const store = new BridgeStore(host({ "agents.events": asks(events) }), core());
    const ref = { spaceId: "a", runId: "r" } as unknown as Parameters<BridgeStore["watchTimeline"]>[0];
    const unwatch = store.watchTimeline(ref);
    events[0]!.resolve(said);
    await flush();
    expect(store.timeline(ref)).toMatchObject({ isLoading: false, status: "idle", lastEventMs: 1 });
    setStorageAccount("bob");
    expect(store.timeline(ref)).toMatchObject({ items: [], isLoading: true, status: null, lastEventMs: null });
    // Read again from the start, for the account here now.
    expect(events).toHaveLength(2);
    unwatch();
    store.dispose();
  });

  it("does not see the devices of the one before, in Settings", async () => {
    const devices: Reads = [];
    const settings = createSettingsFeature({ adapter: host({ "devices.get": asks(devices) }), core: core() } as never, Date.now);
    settings.ensure("devices");
    devices[0]!.resolve({ devices: [{ id: "adas-mac", name: "Ada's Mac", state: "enrolled" }] });
    await flush();
    expect(JSON.stringify(settings.get("devices").data)).toContain("adas-mac");
    void settings.refresh("devices");
    setStorageAccount("bob");
    expect(settings.get("devices").data).toBeUndefined();
    devices[1]!.resolve({ devices: [{ id: "adas-mac", name: "Ada's Mac", state: "enrolled" }] });
    await flush();
    expect(settings.get("devices").data).toBeUndefined();
    settings.dispose();
  });

  it("does not see the Spaces the one before was creating, or could not create", async () => {
    const creates: Reads = [];
    const store = new BridgeStore(host({ "spaces.list": async () => [], "spaces.create": asks(creates) }), core());
    store.ensure("spaces");
    await flush();
    const failed = store.createSpace({ name: "adas-failed", os: "linux" }, "pending:failed").catch(() => "failed");
    void store.createSpace({ name: "adas-running", os: "linux" }, "pending:running").catch(() => {});
    creates[0]!.reject(new Error("no room for adas-failed"));
    expect(await failed).toBe("failed");
    const names = () => (store.get<{ name: string }[]>("spaces").data ?? []).map((s) => s.name);
    expect(names()).toEqual(["adas-failed", "adas-running"]);
    expect(store.canRetryCreate("pending:failed")).toBe(true);

    setStorageAccount("bob");
    await flush();
    expect(store.get("spaces")).toMatchObject({ data: [], isLoading: false });
    expect(store.canRetryCreate("pending:failed")).toBe(false);
    // The one still running ends after the switch: nothing of it comes back.
    creates[1]!.reject(new Error("no room for adas-running"));
    await flush();
    expect(names()).toEqual([]);
    expect(await store.createReport("pending:running")).toBeNull();
    expect(store.canRetryCreate("pending:running")).toBe(false);
    store.dispose();
  });

  it.skipIf(!wasmBuilt)("is not told how a Space the one before was creating ended", async () => {
    const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
    const create = deferred<unknown>();
    const store = new BridgeStore(host({ "spaces.create": () => create.promise }), await testCore());
    store.ensure("spaces");
    store.extras.ensure("notifications");
    await until(() => expect(store.extras.get<NotificationsData>("notifications").data).toBeTruthy());
    await until(() => expect(store.get("spaces").data).toBeTruthy());
    void store.createSpace({ image: "ubuntu-xfce", name: "adas-secret", os: "linux" });
    await flush();
    setStorageAccount("bob");
    const [some] = (await demo.call("spaces.list", {})) as unknown as Record<string, unknown>[];
    create.resolve({ ...some, id: "local:adas-secret", name: "adas-secret" });
    await flush();
    await new Promise((r) => setTimeout(r, 20));
    expect(JSON.stringify(store.extras.get<NotificationsData>("notifications").data?.view?.rows ?? [])).not.toContain("adas-secret");
    store.dispose();
  });
});

describe("joining with a code", () => {
  it("a join left for a new code no longer says how it ended", async () => {
    const joins: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      "host.joinWithCode": () => {
        const d = deferred<unknown>();
        joins.push(d);
        return d.promise;
      },
    });
    const { result } = renderHook(() => useJoinWithCode(), { wrapper: wrap(adapter) });
    await act(flush);
    act(() => void result.current.join("K7QM-4XPB-2RHD"));
    expect(result.current.phase).toBe("joining");
    act(() => result.current.reset());
    await act(async () => {
      joins[0]!.reject(new Error("that code expired"));
      await flush();
    });
    expect(result.current).toMatchObject({ phase: "idle", error: null });
  });
});

describe("a sign-in cancelled and started again", () => {
  const starts = () => {
    const asked: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      "session.signIn": () => {
        const d = deferred<unknown>();
        asked.push(d);
        return d.promise;
      },
    });
    return { asked, store: new BridgeStore(adapter, core()) };
  };
  const phase = (s: BridgeStore) => s.get<SessionData>("session").data?.signIn;

  it("never shows the first attempt's code", async () => {
    const { asked, store } = starts();
    await store.refresh("session");
    void store.signIn();
    store.cancelSignIn();
    void store.signIn();
    asked[0]!.resolve({ method: "device", userCode: "OLD1-CODE", verificationUri: "https://cua.ai/device" });
    await flush();
    expect(phase(store)).toEqual({ kind: "starting" });
    asked[1]!.resolve({ method: "device", userCode: "NEW2-CODE", verificationUri: "https://cua.ai/device" });
    await flush();
    expect(phase(store)).toEqual({ kind: "waiting", userCode: "NEW2-CODE" });
    store.dispose();
  });

  it("is not failed by the first attempt", async () => {
    const { asked, store } = starts();
    await store.refresh("session");
    void store.signIn().catch(() => {});
    store.cancelSignIn();
    void store.signIn();
    asked[0]!.reject(new Error("offline"));
    await flush();
    expect(phase(store)).toEqual({ kind: "starting" });
    store.dispose();
  });
});

describe("a Space's thread", () => {
  const entry = (seq: number, text: string) =>
    ({
      seq,
      id: `e${seq}`,
      tsMs: seq,
      author: { kind: "person", id: "ada", name: "Ada" },
      kind: "message",
      text,
      mentions: [],
      replyTo: null,
      task: null,
      attachments: [],
      approval: null,
      answer: null,
      noteFor: null,
      update: null,
      runsOnKeysOf: null,
      event: null,
    }) as unknown as ThreadEntry;
  const page = (entries: ThreadEntry[], more = false): ThreadPage => ({
    entries,
    live: { key: "k", agents: [] },
    cursor: entries.at(-1)?.seq ?? 0,
    caughtUp: true,
    unread: 0,
    readSeq: null,
    me: "ada",
    hasMoreBefore: more,
    role: "owner",
  });
  type Read = { spaceId: string; before?: number; followMs?: number };
  const quiet = { "thread.members": async () => ({ members: [] }), "sharing.list": async () => [] };
  const never = new Promise<never>(() => {});

  it("draws nothing of the Space that was open before", async () => {
    const earlier = deferred<ThreadPage>();
    const posted = deferred<ThreadEntry>();
    const adapter = host({
      ...quiet,
      "thread.read": async (a: Read) => {
        if (a.followMs) return never;
        if (a.before) return earlier.promise;
        return a.spaceId === "a" ? page([entry(50, "in a")], true) : page([entry(7, "in b")]);
      },
      "thread.post": () => posted.promise,
    } as unknown as Override);
    const { result, rerender } = renderHook(({ id }) => useSpaceThread(id), { wrapper: wrap(adapter), initialProps: { id: "a" } });
    await act(flush);
    expect(result.current.entries.map((e) => e.text)).toEqual(["in a"]);
    act(() => {
      void result.current.loadEarlier();
      void result.current.post("hello a");
    });
    rerender({ id: "b" });
    await act(flush);
    await act(async () => {
      earlier.resolve(page([entry(3, "earlier in a")], true));
      posted.resolve(entry(51, "hello a"));
      await flush();
    });
    expect(result.current.entries.map((e) => e.text)).toEqual(["in b"]);
    expect(result.current.hasMoreBefore).toBe(false);
  });

  it("keeps an agent that was removed out of its members, whatever an earlier read says", async () => {
    const members = (...names: string[]) => ({ members: names.map((name) => ({ name, kind: "agent" })) });
    const reads: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      ...quiet,
      "thread.read": async (a: Read) => (a.followMs ? never : page([entry(50, "hi")])),
      "thread.members": () => {
        const d = deferred<unknown>();
        reads.push(d);
        return d.promise;
      },
      "thread.agentRemove": async () => null,
    } as unknown as Override);
    const { result } = renderHook(() => useSpaceThread("a"), { wrapper: wrap(adapter) });
    await act(flush);
    const before = reads.length;
    expect(before).toBeGreaterThan(0);
    await act(async () => {
      await result.current.removeAgent!("claude");
      await flush();
    });
    await act(async () => {
      reads.at(-1)!.resolve(members("codex"));
      await flush();
    });
    expect(result.current.members.map((m) => m.name)).toEqual(["codex"]);
    // Asked for before it was removed, answered after.
    await act(async () => {
      reads[before - 1]!.resolve(members("claude", "codex"));
      await flush();
    });
    expect(result.current.members.map((m) => m.name)).toEqual(["codex"]);
  });

  it("reads the first page again when it failed, so who you are and what is older are known", async () => {
    vi.useFakeTimers();
    let firsts = 0;
    const adapter = host({
      ...quiet,
      "thread.read": async (a: Read) => {
        if (a.followMs) return never;
        if (++firsts === 1) throw new Error("the Space is waking up");
        return page([entry(50, "hi")], true);
      },
    } as unknown as Override);
    const { result } = renderHook(() => useSpaceThread("a"), { wrapper: wrap(adapter) });
    await act(flush);
    expect(result.current.status).toBe("error");
    await act(() => vi.advanceTimersByTimeAsync(2_000));
    expect(result.current).toMatchObject({ status: "ready", me: "ada", role: "owner", hasMoreBefore: true, error: null });
  });

  it("does so in an agent's chat too", async () => {
    vi.useFakeTimers();
    let firsts = 0;
    const adapter = host({
      "thread.read": async (a: Read) => {
        if (a.followMs) return never;
        if (++firsts === 1) throw new Error("the Space is waking up");
        return page([entry(50, "hi")]);
      },
    } as unknown as Override);
    const chat = { spaces: [{ spaceId: "a", handle: "claude" }] } as unknown as AgentChat;
    const { result } = renderHook(() => useAgentDm(chat, null), { wrapper: wrap(adapter) });
    await act(flush);
    expect(result.current.status).toBe("error");
    await act(() => vi.advanceTimersByTimeAsync(2_000));
    expect(result.current).toMatchObject({ status: "ready", me: "ada", error: null });
    expect(result.current.entries.a).toHaveLength(1);
  });
});

describe("a message in an agent's chat", () => {
  const post = async (handle: string, text: string) => {
    const posted: string[] = [];
    const adapter = host({
      "thread.read": (a: { followMs?: number }) =>
        a.followMs
          ? new Promise(() => {})
          : Promise.resolve({
              entries: [],
              cursor: 1,
              caughtUp: true,
              unread: 0,
              readSeq: 1,
              me: "ada",
              hasMoreBefore: false,
              role: null,
              live: { key: "", agents: [] },
            }),
      "thread.post": async (a: { text: string }) => (posted.push(a.text), null),
    } as unknown as Override);
    const chat = { spaces: [{ spaceId: "a", handle, member: { handle } }] } as unknown as AgentChat;
    const { result } = renderHook(() => useAgentDm(chat, null), { wrapper: wrap(adapter) });
    await act(flush);
    await act(() => result.current.send("a", text));
    return posted;
  };

  it("names this agent when the text only names one whose name starts the same", async () => {
    expect(await post("claude", "compare with @claude-2 please")).toEqual(["@claude compare with @claude-2 please"]);
    expect(await post("gpt.5", "ask @gpt-5 too")).toEqual(["@gpt.5 ask @gpt-5 too"]);
  });

  it("does not name it twice", async () => {
    expect(await post("claude", "hey @Claude, go")).toEqual(["hey @Claude, go"]);
  });
});

describe("a Space's detail left and opened again", () => {
  it("reads its windows in one loop, not one more each time", async () => {
    vi.useFakeTimers();
    let reads = 0;
    const adapter = host({
      "spaces.usage": () => new Promise(() => {}),
      "agents.runs": () => new Promise(() => {}),
      "spaces.windows": async () => {
        reads++;
        await new Promise((r) => setTimeout(r, 10));
        return { windows: [], display: null };
      },
    });
    const store = new SpaceDetailStore(adapter, core());
    // Left and opened again while the first read is on its way.
    for (let i = 0; i < 5; i++) store.watch("a")();
    store.watch("a");
    await vi.advanceTimersByTimeAsync(20);
    reads = 0;
    await vi.advanceTimersByTimeAsync(WINDOWS_REFRESH_MS + 20);
    expect(reads).toBe(1);
    store.dispose();
  });
});

describe("a teleport picker closed while the host answers", () => {
  /** The store with a picker open on `tab`, its core calls left out. */
  function picker(adapter: DataAdapter, tab: string) {
    const t = new TeleportStore(adapter, { status: "ready" } as CoreClient);
    const sent: unknown[] = [];
    const open = (id: string) =>
      Object.assign(t, {
        session: { spaceId: id, spaceName: id, tab, state: {}, openWindows: [{ windowId: 1, bundlePath: "/A.app" }], remoteWindows: [] },
        compose: () => ({}),
        send: (e: unknown) => sent.push(e),
      });
    open("a");
    return { t, sent, open };
  }

  it("does not choose the app in the picker opened since", async () => {
    const entry = deferred<unknown>();
    const { t, sent, open } = picker(host({ "teleport.entryForPath": () => entry.promise }), "windows");
    const going = t.activate({ id: "1", title: "A" } as never);
    t.close();
    open("b");
    entry.resolve({ id: "a" });
    await going;
    expect(sent).toEqual([]);
  });

  it("does not close the picker opened since", async () => {
    const shown = deferred<unknown>();
    const { t, open } = picker(host({ "teleport.streamWindow": () => shown.promise }), "space");
    const going = t.activate({ id: "1", title: "A" } as never);
    t.close();
    open("b");
    shown.resolve(null);
    await going;
    expect((t as unknown as { session: { spaceId: string } | null }).session?.spaceId).toBe("b");
  });
});

describe("a pairing code", () => {
  const made: string[] = [];
  const adapter = () =>
    host({
      "devices.createPairingCode": async () => {
        made.push(`CODE-${made.length + 1}`);
        return { id: `pc_${made.length}`, code: made.at(-1), state: "active", expiresAt: Date.now() / 1000 + 1_800 } as unknown as PairingCode;
      },
      "devices.pairingCodes": async () => [],
    });
  beforeEach(() => void (made.length = 0));

  it("is not shown to the account that signed in after the one that made it", async () => {
    const { result, rerender } = renderHook((p: { enabled: boolean; account: string | null }) => usePairingCode({ open: true, ...p }), {
      wrapper: wrap(adapter()),
      initialProps: { enabled: true, account: "ada" as string | null },
    });
    await act(flush);
    expect(result.current).toMatchObject({ phase: "ready", code: { code: "CODE-1" } });
    rerender({ enabled: false, account: null });
    await act(flush);
    expect(result.current).toMatchObject({ phase: "idle", code: null });
    rerender({ enabled: true, account: "bob" });
    await act(flush);
    expect(result.current).toMatchObject({ phase: "ready", code: { code: "CODE-2" } });
  });
});

describe("an app's device sign-in", () => {
  beforeEach(resetConnectState);

  /** A core that connects every app by a device code. */
  const deviceCore = () =>
    Object.assign(core(), {
      tryCall: (op: string) => (op === "connectors.connectPlan" ? { device: true, tools: false, tokenProvider: "openai", appToken: false } : undefined),
    }) as CoreClient;

  it("keeps the sheet of the one started since, and ends the one left", async () => {
    const waits: ReturnType<typeof deferred<unknown>>[] = [];
    const adapter = host({
      "agents.signInStart": async (a: { agent: string }) => ({ id: a.agent, url: "https://example.com", code: `CODE-${a.agent}` }),
      "agents.signInWait": () => {
        const d = deferred<unknown>();
        waits.push(d);
        return d.promise;
      },
    } as unknown as Override);
    const { result } = renderHook(() => ({ c: useConnectors(), device: useDeviceSignIn() }), { wrapper: wrap(adapter, deviceCore()) });
    await act(flush);
    let first: ConnectOutcome | undefined;
    await act(async () => {
      void result.current.c.connectApp("codex").then((o) => (first = o));
      await flush();
    });
    expect(result.current.device?.code).toBe("CODE-codex");
    act(() => closeDeviceSignIn());
    await act(async () => {
      void result.current.c.connectApp("other");
      await flush();
    });
    expect(first).toBe("sheet");
    expect(result.current.device?.code).toBe("CODE-other");
    await act(async () => {
      waits[0]!.reject(new Error("the code expired"));
      await flush();
    });
    expect(result.current.device?.code).toBe("CODE-other");
  });
});

describe("public shares", () => {
  const open = { landing: "auto", defaultAllow: [], approveAgentShares: false, dailyCapMib: 0, usedToday: 0 } as unknown as ShareSettings;

  it("two quick changes to the settings both stay", async () => {
    let host_: ShareSettings = open;
    const sets: { args: { settings: ShareSettings }; done: () => void }[] = [];
    const adapter = host({
      "shares.settings.get": async () => host_,
      "shares.settings.set": (args: { settings: ShareSettings }) =>
        new Promise((resolve) => {
          const done = () => {
            host_ = args.settings;
            resolve(host_);
          };
          sets.push({ args, done });
        }),
    } as unknown as Override);
    const { result } = renderHook(() => useShareSettings(), { wrapper: wrap(adapter) });
    await act(flush);
    expect(result.current.settings).toEqual(open);
    // Who may connect is set, and where shares go is changed before the host answered.
    await act(async () => {
      void result.current.save({ defaultAllow: ["203.0.113.0/24"] });
      void result.current.save({ landing: "only_my_cloud" });
      await flush();
    });
    for (let i = 0; i < 2; i++)
      await act(async () => {
        sets[i]?.done();
        await flush();
      });
    expect(host_).toMatchObject({ defaultAllow: ["203.0.113.0/24"], landing: "only_my_cloud" });
    expect(result.current.settings).toEqual(host_);
  });

  it("a change that failed does not stop the next one", async () => {
    let calls = 0;
    const adapter = host({
      "shares.settings.get": async () => open,
      "shares.settings.set": async (args: { settings: ShareSettings }) => {
        if (++calls === 1) throw new Error("not now");
        return args.settings;
      },
    } as unknown as Override);
    const { result } = renderHook(() => useShareSettings(), { wrapper: wrap(adapter) });
    await act(flush);
    await act(async () => {
      await expect(result.current.save({ dailyCapMib: 1024 })).rejects.toThrow("not now");
      await result.current.save({ approveAgentShares: true });
    });
    expect(result.current.settings).toEqual({ ...open, approveAgentShares: true });
  });

  it("settings read before a change do not show over it", async () => {
    vi.useFakeTimers();
    const late = deferred<ShareSettings>();
    let gets = 0;
    const adapter = host({
      "shares.settings.get": () => (++gets === 1 ? Promise.resolve(open) : late.promise),
      "shares.settings.set": async (args: { settings: ShareSettings }) => args.settings,
    } as unknown as Override);
    const { result } = renderHook(() => useShareSettings(), { wrapper: wrap(adapter) });
    await act(flush);
    await act(() => vi.advanceTimersByTimeAsync(30_000));
    expect(gets).toBe(2);
    await act(() => result.current.save({ approveAgentShares: true }));
    await act(async () => {
      late.resolve(open);
      await flush();
    });
    expect(result.current.settings?.approveAgentShares).toBe(true);
  });

  it("a stopped link does not come back from a read asked for before it stopped", async () => {
    vi.useFakeTimers();
    const link = { id: "l1" } as unknown as ShareLink;
    const late = deferred<{ links: ShareLink[] }>();
    let lists = 0;
    let live = [link];
    const adapter = host({
      "links.list": () => (++lists === 2 ? late.promise : Promise.resolve({ links: live })),
      "links.stop": async () => void (live = []),
    } as unknown as Override);
    const { result } = renderHook(() => useLinks(), { wrapper: wrap(adapter) });
    await act(flush);
    expect(result.current.links).toEqual([link]);
    await act(() => vi.advanceTimersByTimeAsync(30_000));
    await act(async () => {
      void result.current.stopLink("l1");
      await flush();
      late.resolve({ links: [link] });
      await flush();
    });
    expect(result.current.links).toEqual([]);
  });
});

describe("who a Space is shared with", () => {
  const space = { id: "relay:mac/web", name: "web", sdk: null } as never;
  const ada: ShareEntry = { who: "ada@x.test", role: "editor" };
  const bob: ShareEntry = { who: "bob@x.test", role: "viewer" };

  /** The sheet's state machine, as far as these need it: Remove asks for an unshare. */
  const sheetCore = {
    status: "ready",
    call: (method: string, args: { input: ShareInput; state: ShareSheetState; action: ShareSheetAction }) => {
      if (method === "share.initial") return { who: "", role: "viewer", busy: false, error: null, request: null };
      if (method === "share.view") return {};
      return args.action.type === "remove"
        ? { ...args.state, busy: true, request: { kind: "unshare", space: args.input.spaceId, who: args.action.who } }
        : { ...args.state, busy: false, request: null };
    },
    tryCall: () => undefined,
  } as unknown as CoreClient;

  it("a list asked for before someone was removed does not bring them back", async () => {
    const late = deferred<ShareEntry[]>();
    const store = new ShareStore(host({ "sharing.list": () => late.promise, "sharing.unshare": async () => [ada] } as unknown as Override), sheetCore);
    store.open(space, true);
    await store.send({ type: "remove", who: bob.who });
    expect(store.getSession()?.input.shares).toEqual([ada]);
    late.resolve([ada, bob]);
    await flush();
    expect(store.getSession()?.input.shares).toEqual([ada]);
  });

  it("the list of a sheet closed before does not show over the one read since", async () => {
    const reads: ReturnType<typeof deferred<ShareEntry[]>>[] = [];
    const adapter = host({
      "sharing.list": () => {
        const d = deferred<ShareEntry[]>();
        reads.push(d);
        return d.promise;
      },
    });
    const store = new ShareStore(adapter, sheetCore);
    store.open(space, true);
    store.close();
    store.open(space, true);
    reads[1]!.resolve([ada]);
    await flush();
    reads[0]!.resolve([ada, bob]);
    await flush();
    expect(store.getSession()?.input.shares).toEqual([ada]);
  });

  it("a list that fails after someone was removed does not hide who the removal answered", async () => {
    const late = deferred<ShareEntry[]>();
    const store = new ShareStore(host({ "sharing.list": () => late.promise, "sharing.unshare": async () => [ada] } as unknown as Override), sheetCore);
    store.open(space, true);
    await store.send({ type: "remove", who: bob.who });
    late.reject(new Error("timed out"));
    await flush();
    expect(store.getSession()).toMatchObject({ people: { status: "read" }, input: { shares: [ada] } });
  });
});

describe("the Volume page", () => {
  it("a revoked grant does not come back from a read asked for before it was revoked", async () => {
    vi.useFakeTimers();
    const grant = { id: "g1", principal: "agent:writer", prefix: "public/", mode: "rw", revoked: false };
    const overview = (grants: unknown[]) => ({ requests: [], grants, mount: null, sync: null, home: null });
    const late = deferred<unknown>();
    let reads = 0;
    let grants = [grant];
    const adapter = host({
      "volume.overview": () => (++reads === 2 ? late.promise : Promise.resolve(overview(grants))),
      "volume.revoke": async () => void (grants = []),
    });
    const { result } = renderHook(() => useVolume(), { wrapper: wrap(adapter) });
    await act(flush);
    expect(result.current.view?.grants).toHaveLength(1);
    // The page's own read, answered by the host before the revoke, is still on its way.
    await act(() => vi.advanceTimersByTimeAsync(VOLUME_SYNC_POLL_MS));
    expect(reads).toBe(2);
    await act(async () => {
      result.current.act({ type: "revoke", id: "g1" });
      await flush();
      late.resolve(overview([grant]));
      await flush();
    });
    expect(result.current.view?.grants).toEqual([]);
    expect(result.current.view?.busy).toBe(false);
  });
});
