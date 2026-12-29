// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Answers that arrive after the page moved on: a read from before a change,
// another Space's thread, an earlier sign-in, a closed picker, another
// account's code. What shows is always what was asked for last.

import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { resetConnectState, useConnectors, useDeviceSignIn, closeDeviceSignIn, type ConnectOutcome } from "../../hooks/use-connectors";
import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import type { AgentChat } from "../agents-dm";
import { useAgentDm } from "../agents-dm";
import type { PairingCode } from "../contracts/devices";
import { unavailableCore, type CoreClient } from "../core";
import { BridgeProvider } from "../index";
import { useLinks, useShareSettings, type ShareLink, type ShareSettings } from "../links";
import type { ThreadEntry, ThreadPage } from "../ops/thread";
import { usePairingCode } from "../pairing";
import { createSettingsFeature } from "../settings-feature";
import { SpaceDetailStore, WINDOWS_REFRESH_MS } from "../space-detail";
import { BridgeStore, type SessionData } from "../store";
import { TeleportStore } from "../teleport";
import { useSpaceThread } from "../thread";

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
