// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// A page the person looks away from and comes back to: what arrived meanwhile
// stays unread until it is seen, and its polls do not multiply. A Connect that
// ends without a sign-in says so to whoever waits for it.

import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { resetConnectState, useConnectors, useImporting, type ConnectOutcome } from "../../hooks/use-connectors";
import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import { CHATS_POLL_MS, useAgentChats, useAgentDm, type AgentChat } from "../agents-dm";
import { unavailableCore, type CoreClient } from "../core";
import { BridgeProvider } from "../index";
import type { ThreadEntry, ThreadPage } from "../ops/thread";
import { useSpaceThread } from "../thread";

type Override = Record<string, (args: never) => Promise<unknown>>;

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

/** The demo host with some operations answered by the test, and no events of its own. */
function host(override: Override): DataAdapter {
  const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  return Object.assign(Object.create(demo) as DataAdapter, {
    subscribe: () => () => {},
    call: ((op: string, args: never) => (override[op] ? override[op](args) : demo.call(op as never, args))) as DataAdapter["call"],
  });
}
const core = () => unavailableCore("test: no core");
const wrap =
  (adapter: DataAdapter, c: CoreClient = core()) =>
  ({ children }: { children?: ReactNode }) => (
    <BridgeProvider adapter={adapter} core={c} storeOptions={{ tickMs: 60_000 }}>
      {children}
    </BridgeProvider>
  );
const flush = async () => {
  for (let i = 0; i < 40; i++) await Promise.resolve();
};

let shown: DocumentVisibilityState = "visible";
const look = (state: DocumentVisibilityState) => {
  shown = state;
  document.dispatchEvent(new Event("visibilitychange"));
};
beforeEach(() => {
  shown = "visible";
  vi.spyOn(document, "visibilityState", "get").mockImplementation(() => shown);
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const entry = (seq: number): ThreadEntry =>
  ({
    seq,
    id: `e${seq}`,
    tsMs: seq,
    author: { kind: "agent", id: "agent:claude", name: "claude" },
    kind: "message",
    text: `message ${seq}`,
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

interface Read {
  after?: number;
  followMs?: number;
  markRead?: boolean;
}

/** A thread as the daemon keeps it: a follow waits for the next entry, then `markRead` moves the cursor to what it answers. */
function daemonThread() {
  const entries = [entry(1)];
  let readSeq = 0;
  let next = deferred<void>();
  const page = (from: number, markRead?: boolean): ThreadPage => {
    const some = entries.filter((e) => e.seq > from);
    const cursor = some.at(-1)?.seq ?? from;
    if (markRead) readSeq = Math.max(readSeq, cursor);
    return { entries: some, cursor, caughtUp: true, unread: 0, readSeq, me: "ada", hasMoreBefore: false, role: "owner", live: { key: "", agents: [] } };
  };
  return {
    readSeq: () => readSeq,
    say: (seq: number) => {
      entries.push(entry(seq));
      next.resolve();
      next = deferred<void>();
    },
    read: async (a: Read) => {
      if (a.followMs && !entries.some((e) => e.seq > (a.after ?? 0))) await next.promise;
      return page(a.after ?? 0, a.markRead);
    },
  };
}

describe("a message that arrives while the page is hidden", () => {
  const chat = { spaces: [{ spaceId: "a", handle: "claude", member: {} }] } as unknown as AgentChat;
  it.each<[string, () => unknown]>([
    ["a Space's thread", () => useSpaceThread("a")],
    ["an agent's chat", () => useAgentDm(chat, null)],
  ])("stays unread in %s until the person comes back", async (_, hook) => {
    const thread = daemonThread();
    const adapter = host({
      "thread.read": thread.read,
      "thread.members": async () => ({ members: [] }),
      "sharing.list": async () => [],
    } as unknown as Override);
    renderHook(hook, { wrapper: wrap(adapter) });
    await act(flush);
    expect(thread.readSeq()).toBe(1);
    // The follow is waiting, asked while the page was in view. The person looks away.
    act(() => look("hidden"));
    await act(async () => {
      thread.say(2);
      await flush();
    });
    expect(thread.readSeq()).toBe(1);
    await act(async () => {
      look("visible");
      await flush();
    });
    expect(thread.readSeq()).toBe(2);
    // In view, the next one is read as it shows.
    await act(async () => {
      thread.say(3);
      await flush();
    });
    expect(thread.readSeq()).toBe(3);
  });
});

describe("the agents' list left and seen again during a pass", () => {
  it("still polls in one loop", async () => {
    vi.useFakeTimers();
    // The poll's jitter, the same on every run: it spreads loops apart, so a second one shows.
    let n = 0;
    vi.spyOn(Math, "random").mockImplementation(() => (n = (n + 0.37) % 1));
    let reads = 0;
    const adapter = host({
      "spaces.list": async () => [{ id: "local:a", name: "a", os: "linux", status: "running", provider: "local" }],
      "thread.members": async () => {
        reads++;
        await new Promise((r) => setTimeout(r, 100));
        return { members: [] };
      },
      "thread.read": async () => ({ entries: [], cursor: 0, me: "ada", role: "owner", live: { key: "", agents: [] } }),
    } as unknown as Override);
    renderHook(() => useAgentChats(), { wrapper: wrap(adapter) });
    await act(() => vi.advanceTimersByTimeAsync(50));
    expect(reads).toBe(1);
    // Looks away and back five times while that pass is on its way, each a little apart.
    for (let i = 0; i < 5; i++) {
      act(() => look("hidden"));
      act(() => look("visible"));
      await act(() => vi.advanceTimersByTimeAsync(5));
    }
    await act(() => vi.advanceTimersByTimeAsync(1_000));
    reads = 0;
    await act(() => vi.advanceTimersByTimeAsync(CHATS_POLL_MS * 4));
    // One loop, waiting at least 80% of the poll between passes.
    expect(reads).toBeGreaterThanOrEqual(3);
    expect(reads).toBeLessThanOrEqual(5);
  });
});

describe("a Connect that imports the app's own sign-in", () => {
  beforeEach(resetConnectState);

  it("ends as failed when Cua's tools could not be added", async () => {
    const plan = { appToken: true, tools: true, device: false, provider: null, tokenProvider: "anthropic" };
    const c = Object.assign(core(), { tryCall: (op: string) => (op === "connectors.connectPlan" ? plan : undefined) }) as CoreClient;
    const adapter = host({
      "agents.connect": async () => [{ agent: "claude-code", tools_ok: false, tools_line: "settings.json is read-only", sign_in: { imported: true } }],
      "agents.setupDriver": async () => [],
    } as unknown as Override);
    const { result } = renderHook(() => ({ c: useConnectors(), importing: useImporting() }), { wrapper: wrap(adapter, c) });
    await act(flush);
    let outcome: ConnectOutcome | undefined;
    await act(async () => {
      void result.current.c.connectApp("claude-code").then((o) => (outcome = o));
      await flush();
    });
    expect(result.current.importing?.phase).toBe("consent");
    await act(async () => {
      await result.current.c.confirmImport();
      await flush();
    });
    expect(result.current.importing).toBeNull();
    expect(outcome).toBe("failed");
  });
});
