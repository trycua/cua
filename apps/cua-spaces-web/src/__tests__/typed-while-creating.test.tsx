// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The page of a Space being made for a job takes messages ("Sends when the
// Space is ready"). Only the job was sent: when the Space was an agent's home,
// or its create failed, what the person typed after it was dropped unsent.

import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BridgeProvider } from "@/bridge";
import type { DataAdapter } from "@/bridge/adapter";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { unavailableCore, type CoreClient } from "@/bridge/core";
import { useStartTask } from "@/components/ask-first/use-start-task";
import { creatingThread, resetQueued, useQueued } from "@/components/space-thread/queued";
import { toastManager } from "@/components/ui/toast";
import { resetAccountStorage, setStorageAccount, signOutStorage } from "@/lib/account-storage";
import { askTasks, type TaskWhere } from "@/lib/ask-first";

vi.mock("@tanstack/react-router", async (original) => ({
  ...(await original<typeof import("@tanstack/react-router")>()),
  useNavigate: () => () => Promise.resolve(),
  useRouter: () => ({ state: { location: { pathname: "/home" } } }),
}));

const JOB = "@claude Fix the flaky tests";
const HOME: TaskWhere = { kind: "agent" };
const LINUX: TaskWhere = { kind: "new", os: "linux" };

/** The two answers of the core a first message needs. */
const core: CoreClient = {
  ...unavailableCore("test: no core"),
  tryCall: <T,>(method: string, args?: Record<string, unknown>) =>
    (method === "summon.firstMessage"
      ? { handle: "claude", harness: "claude-code", text: `@claude ${String(args?.prompt)}` }
      : method === "summon.plan"
        ? { steps: [] }
        : undefined) as T | undefined,
};

/** A host whose creates wait for `created`, and the messages that reached a thread. */
function mount() {
  const posts: string[] = [];
  const refuse = new Set<string>();
  const creates: { resolve: () => void; reject: (e: Error) => void }[] = [];
  const demo = createDemoAdapter({ latencyMs: 0, stepMs: 2, signedIn: true, onboarded: true, agentHome: true });
  const adapter = Object.assign(Object.create(demo) as DataAdapter, {
    call: (async (op: string, args: never) => {
      if (op === "spaces.create") await new Promise<void>((resolve, reject) => creates.push({ resolve, reject }));
      if (op === "thread.agentAdd") return null;
      if (op === "thread.post") {
        const { text } = args as { text: string };
        if (refuse.has(text)) throw new Error("the relay is offline");
        posts.push(text);
        return { seq: posts.length };
      }
      return demo.call(op as never, args);
    }) as DataAdapter["call"],
  });
  const { result } = renderHook(() => useStartTask(), {
    wrapper: ({ children }: { children?: ReactNode }) => (
      <BridgeProvider adapter={adapter} core={core} storeOptions={{ tickMs: 60_000 }}>
        {children}
      </BridgeProvider>
    ),
  });
  const creating = (n: number) => waitFor(() => expect(creates).toHaveLength(n));
  return {
    posts,
    refuse,
    creating,
    start: async (where: TaskWhere, open = true) => {
      await act(async () => result.current.start({ prompt: "Fix the flaky tests", agent: "claude-code", where }, { open }));
      await creating(1);
      expect(Boolean(askTasks()[0]!.home)).toBe(where === HOME);
    },
    retry: () => act(async () => result.current.retry(askTasks()[0]!)),
    /** Types `text` in the composer of the Space being made. */
    type: (text: string) => act(async () => void (await creatingThread(askTasks()[0]!.pendingId!).post(text, null))),
    created: () => act(async () => creates.at(-1)!.resolve()),
    createFails: () => act(async () => creates.at(-1)!.reject(new Error("no space left on device"))),
  };
}

beforeEach(() => {
  localStorage.clear();
  resetAccountStorage();
  resetQueued();
  setStorageAccount("ada@example.com");
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetAccountStorage();
});

describe("messages typed while a job's Space is being made", () => {
  it.each([
    ["an agent's home", HOME, true],
    ["a new Linux Space", LINUX, true],
    ["an agent's home started from Home's grid", HOME, false],
    ["a new Linux Space started from Home's grid", LINUX, false],
  ])("are sent after the job, in order: %s", async (_name, where, open) => {
    const app = mount();
    await app.start(where, open);
    await app.type("Only the ones in CI");
    await app.type("And open a PR");
    await app.created();
    await waitFor(() => expect(app.posts).toEqual([JOB, "Only the ones in CI", "And open a PR"]));
    expect(askTasks()[0]).toMatchObject({ inSpace: true, error: null });
  });

  it("are kept when the Space can't be made, and sent once Try again works", async () => {
    const app = mount();
    await app.start(HOME);
    await app.type("Only the ones in CI");
    await app.createFails();
    await waitFor(() => expect(askTasks()[0]?.error).toBeTruthy());
    expect(app.posts).toEqual([]);
    await app.retry();
    await app.creating(2);
    await app.type("And open a PR");
    await app.created();
    await waitFor(() => expect(app.posts).toEqual([JOB, "Only the ones in CI", "And open a PR"]));
    expect(askTasks()[0]?.typed).toBeUndefined();
  });

  it("stay in the thread when they can't be sent, without failing the job, and go again from the toast", async () => {
    const shown = vi.spyOn(toastManager, "add");
    const app = mount();
    await app.start(HOME);
    await app.type("Only the ones in CI");
    await app.type("And open a PR");
    app.refuse.add("Only the ones in CI");
    await app.created();
    await waitFor(() => expect(shown).toHaveBeenCalledWith(expect.objectContaining({ type: "error", description: "the relay is offline" })));
    expect(app.posts).toEqual([JOB]);
    expect(askTasks()[0]).toMatchObject({ inSpace: true, error: null });
    const thread = renderHook(() => useQueued(askTasks()[0]!.spaceId!));
    expect(thread.result.current.map((q) => q.text)).toEqual(["Only the ones in CI", "And open a PR"]);

    app.refuse.clear();
    const { action } = (shown.mock.calls.at(-1)![0] as { data: { action: { onClick: () => void } } }).data;
    await act(async () => action.onClick());
    await waitFor(() => expect(app.posts).toEqual([JOB, "Only the ones in CI", "And open a PR"]));
    expect(thread.result.current).toEqual([]);
  });

  it("are not sent once the person signed out", async () => {
    const app = mount();
    await app.start(HOME);
    const pendingId = askTasks()[0]!.pendingId!;
    await app.type("Only the ones in CI");
    const thread = renderHook(() => useQueued(pendingId));
    expect(thread.result.current).toHaveLength(2);
    act(() => signOutStorage());
    await app.created();
    await waitFor(() => expect(thread.result.current).toEqual([]));
    expect(app.posts).toEqual([]);
  });
});
