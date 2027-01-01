// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// A job placed on another of your computers, one that only provides Spaces,
// gets a new Space made there. When that create failed, Try again forgot the
// computer: the Space was made, and the agent ran, on this one instead.

import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BridgeProvider } from "@/bridge";
import type { DataAdapter } from "@/bridge/adapter";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { unavailableCore } from "@/bridge/core";
import { useStartTask, type StartOptions } from "@/components/ask-first/use-start-task";
import { resetAccountStorage, setStorageAccount } from "@/lib/account-storage";
import { askTasks, type TaskWhere } from "@/lib/ask-first";

vi.mock("@tanstack/react-router", async (original) => ({
  ...(await original<typeof import("@tanstack/react-router")>()),
  useNavigate: () => () => Promise.resolve(),
  useRouter: () => ({ state: { location: { pathname: "/home" } } }),
}));

const STUDIO: TaskWhere = { kind: "new", os: "linux", on: { machine: "studio", name: "Studio" } };
const BOX: TaskWhere = { kind: "new", os: "linux", on: { machine: "box", name: "Linux box" } };
const NO_ROOM = "no space left on device";

/** Starting and retrying jobs on a host where every create fails with `errors` in turn (then the last one), and where each create was asked for. */
function mount(...errors: string[]) {
  const asked: (string | undefined)[] = [];
  const demo = createDemoAdapter({ latencyMs: 0, stepMs: 2, signedIn: true, onboarded: true });
  const adapter = Object.assign(Object.create(demo) as DataAdapter, {
    call: (async (op: string, args: never) => {
      if (op !== "spaces.create") return demo.call(op as never, args);
      asked.push((args as { config: { on?: string } }).config.on);
      throw new Error(errors[Math.min(asked.length, errors.length) - 1]);
    }) as DataAdapter["call"],
  });
  const { result } = renderHook(() => useStartTask(), {
    wrapper: ({ children }: { children?: ReactNode }) => (
      <BridgeProvider adapter={adapter} core={unavailableCore("test: no core")} storeOptions={{ tickMs: 60_000 }}>
        {children}
      </BridgeProvider>
    ),
  });
  /** Waits until `creates` were asked for and the task says why the last one failed. */
  const failed = (creates: number) =>
    waitFor(() => {
      expect(asked).toHaveLength(creates);
      expect(askTasks()[0]?.error).toBeTruthy();
    });
  return {
    asked,
    failed,
    start: (where: TaskWhere, options: StartOptions = {}) =>
      act(async () => result.current.start({ prompt: "Fix the flaky tests", agent: "claude-code", where }, { open: false, ...options })),
    retry: (where?: TaskWhere) => act(async () => result.current.retry(askTasks()[0]!, where)),
  };
}

beforeEach(() => {
  localStorage.clear();
  resetAccountStorage();
  setStorageAccount("ada@example.com");
});
afterEach(() => {
  cleanup();
  resetAccountStorage();
});

describe("Try again on a job whose new Space could not be made", () => {
  it("makes the Space on the computer the job was placed on, every time", async () => {
    const app = mount(NO_ROOM);
    await app.start(STUDIO, { computer: { id: "studio", name: "Studio" } });
    await app.failed(1);
    await app.retry();
    await app.failed(2);
    await app.retry();
    await app.failed(3);
    expect(app.asked).toEqual(["host:studio", "host:studio", "host:studio"]);
  });

  it("makes it on the computer the job moved to", async () => {
    const app = mount("studio is unreachable: connection refused", NO_ROOM);
    await app.start(STUDIO, { computer: { id: "studio", name: "Studio" }, move: () => ({ where: BOX, computer: { id: "box", name: "Linux box" } }) });
    await app.failed(2);
    await app.retry();
    await app.failed(3);
    expect(app.asked).toEqual(["host:studio", "host:box", "host:box"]);
  });

  it("follows Change computer, also back to this one", async () => {
    const app = mount(NO_ROOM);
    await app.start(STUDIO);
    await app.failed(1);
    await app.retry(BOX);
    await app.failed(2);
    await app.retry();
    await app.failed(3);
    await app.retry({ kind: "new", os: "linux" });
    await app.failed(4);
    await app.retry();
    await app.failed(5);
    expect(app.asked.slice(0, 3)).toEqual(["host:studio", "host:box", "host:box"]);
    for (const on of app.asked.slice(3)) expect(on ?? "local").toBe("local");
  });
});
