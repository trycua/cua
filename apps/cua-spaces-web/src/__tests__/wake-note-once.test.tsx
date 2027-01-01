// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Connect and Send again on a message whose agent couldn't be woken: the message goes again once, only while its note
// still waits for it, and a reload in the middle never leaves the note stuck.

import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { BridgeProvider, type CantWake, type DataAdapter, type SpaceThread } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { unavailableCore } from "@/bridge/core";
import type { Roster } from "@/components/space-thread/roster";
import { connectNote, dismissWakeNote, useAllWakeNotes, useSummon, useWakeNotes, type WakeNote } from "@/components/space-thread/summon";
import type { Connectors } from "@/hooks/use-connectors";
import { accountKey, resetAccountStorage, setStorageAccount } from "@/lib/account-storage";

const SPACE = "local:dev";
const TEXT = "@codex deploy the site";
const cant = { handle: "codex", harness: "openai-codex", app: "openai-codex", reason: "not-connected" } as CantWake;
const NOTE: WakeNote = { id: "7:codex", seq: 7, text: TEXT, cant, state: "blocked", atMs: 1 };

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: Error) => void;
  const promise = new Promise<T>((a, b) => ((resolve = a), (reject = b)));
  return { promise, resolve, reject };
}

/** What the page kept for `who`, as a page just opened reads it. */
function reopen(state: WakeNote["state"] = "blocked", who = "ada") {
  localStorage.setItem(accountKey("cua.thread.wakeNotes", who), JSON.stringify({ [SPACE]: [{ ...NOTE, state }] }));
  resetAccountStorage();
  setStorageAccount(who);
}

beforeEach(() => {
  localStorage.clear();
  reopen();
});
afterEach(cleanup);

/** The thread's notes over a host whose agent joins when the test says. */
function thread() {
  const joins: ReturnType<typeof deferred<null>>[] = [];
  const posts: string[] = [];
  const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  const call = (op: string, args: never) => {
    if (op === "thread.agentAdd") {
      const join = deferred<null>();
      joins.push(join);
      return join.promise;
    }
    if (op === "thread.post") {
      posts.push((args as { text: string }).text);
      return Promise.resolve(null);
    }
    // Who is signed in is the test's to say.
    if (op === "session.get") return new Promise(() => {});
    return demo.call(op as never, args);
  };
  const data = Object.assign(Object.create(demo) as DataAdapter, { subscribe: () => () => {}, call: call as DataAdapter["call"] });
  const core = unavailableCore("test: no core");
  const space = { members: [], post: async (text: string) => (posts.push(text), null) } as unknown as SpaceThread;
  const roster = { agents: [], people: [], candidates: [], handles: new Set() } as unknown as Roster;
  const { result } = renderHook(
    () => ({ summon: useSummon({ spaceId: SPACE, thread: space, roster, canAdd: true }), notes: useWakeNotes(SPACE), all: useAllWakeNotes() }),
    {
      wrapper: ({ children }: { children?: ReactNode }) => (
        <BridgeProvider adapter={data} core={core}>
          {children}
        </BridgeProvider>
      ),
    },
  );
  const note = () => result.current.notes?.[0];
  return { data, joins, posts, result, note };
}

const settle = () => act(async () => void (await new Promise((r) => setTimeout(r, 20))));
const app = (outcome: Promise<"connected" | "sheet" | "failed">) => {
  const asked: string[] = [];
  return { asked, connectors: { connectApp: (a: string) => (asked.push(a), outcome) } as unknown as Connectors };
};

describe("Send again", () => {
  it("pressed twice while the agent joins, posts the message once", async () => {
    const t = thread();
    await settle();
    await act(async () => {
      void t.result.current.summon.retry(t.note()!);
      void t.result.current.summon.retry(t.note()!);
    });
    const meanwhile = [t.note()!.state, t.result.current.all[SPACE]![0]!.state];
    await act(async () => void t.result.current.summon.retry(t.note()!));
    for (const j of t.joins) j.resolve(null);
    await settle();
    expect(t.posts).toEqual([TEXT]);
    expect(t.joins).toHaveLength(1);
    expect(meanwhile).toEqual(["connecting", "connecting"]);
    expect(t.note()!.state).toBe("retried");
  });

  it("can be pressed again after the agent couldn't join", async () => {
    const t = thread();
    await settle();
    await act(async () => void t.result.current.summon.retry(t.note()!));
    t.joins[0]!.reject(new Error("this Space is full"));
    await settle();
    expect(t.note()!.state).toBe("failed");
    expect(t.posts).toEqual([]);
    await act(async () => void t.result.current.summon.retry(t.note()!));
    t.joins[1]!.resolve(null);
    await settle();
    expect(t.posts).toEqual([TEXT]);
  });

  it("posts nothing for a note dismissed while the agent joins", async () => {
    const t = thread();
    await settle();
    await act(async () => void t.result.current.summon.retry(t.note()!));
    act(() => dismissWakeNote(SPACE, NOTE.id));
    t.joins[0]!.resolve(null);
    await settle();
    expect(t.posts).toEqual([]);
  });
});

describe("Connect", () => {
  it("asked for in the thread and on Home at once, signs in and posts once", async () => {
    const t = thread();
    await settle();
    const signIn = deferred<"connected">();
    const { asked, connectors } = app(signIn.promise);
    await act(async () => {
      void t.result.current.summon.connectAndRetry(t.note()!, connectors);
      void connectNote(SPACE, NOTE, connectors, t.data);
    });
    expect(t.note()!.state).toBe("connecting");
    signIn.resolve("connected");
    await settle();
    for (const j of t.joins) j.resolve(null);
    await settle();
    expect(asked).toEqual(["openai-codex"]);
    expect(t.posts).toEqual([TEXT]);
  });

  it("finished after another account signed in, sends nothing as that account", async () => {
    const t = thread();
    await settle();
    const signIn = deferred<"connected">();
    await act(async () => void connectNote(SPACE, NOTE, app(signIn.promise).connectors, t.data));
    act(() => setStorageAccount("bob"));
    signIn.resolve("connected");
    await settle();
    for (const j of t.joins) j.resolve(null);
    await settle();
    expect(t.joins).toHaveLength(0);
    expect(t.posts).toEqual([]);
  });

  it("cut off by a reload, can be tried again", async () => {
    const t = thread();
    await settle();
    const signIn = deferred<"sheet">();
    await act(async () => void t.result.current.summon.connectAndRetry(t.note()!, app(signIn.promise).connectors));
    expect(t.note()!.state).toBe("connecting");
    // Nothing of the work is kept for the next page.
    expect(localStorage.getItem(accountKey("cua.thread.wakeNotes", "ada"))).not.toContain("connecting");
    signIn.resolve("sheet");
    await settle();
    expect(t.note()!.state).toBe("blocked");
  });

  it("left unfinished by an earlier version, can be tried again", async () => {
    reopen("connecting");
    const t = thread();
    await settle();
    expect(t.note()!.state).toBe("blocked");
  });
});
