// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The CI Runners page's reads: one that takes longer than the time between
// polls still shows, and one from before a change never does.

import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import { ciTiming, useCiRunners } from "../ci-runners";
import type { CiOverview } from "../contracts/ci-runners";
import { unavailableCore, type CoreClient } from "../core";
import { BridgeProvider } from "../index";

const timing = { ...ciTiming };
let sample: CiOverview;

beforeEach(async () => {
  const demo = createDemoAdapter({ latencyMs: 0, ci: "busy" });
  sample = await demo.call("ci.overview", { live: true });
  demo.dispose?.();
  vi.useFakeTimers();
  Object.assign(ciTiming, { pollMs: 30_000, busyPollMs: 5_000 });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  Object.assign(ciTiming, timing);
});

/** A core whose page is the overview itself, so a test sees which answer is shown. */
function echoCore(): CoreClient {
  const tryCall = (op: string, args?: { overview?: unknown }) =>
    op === "ciRunners.view" ? args?.overview : op === "ciRunners.reduce" ? { connect: {} } : undefined;
  return Object.assign(Object.create(unavailableCore("test: no core")) as CoreClient, { tryCall });
}

const numbered = (n: number): CiOverview => ({ ...sample, jobs: sample.jobs.map((j) => ({ ...j, name: `read ${n}` })) });

/** The page on a host whose overview reads take `tookMs(n, live)`; the nth answers with `read n`. */
function page(tookMs: (n: number, live: boolean) => number) {
  const seen = { reads: 0, running: 0, most: 0 };
  const demo = createDemoAdapter({ latencyMs: 0 });
  const override: Record<string, (args: { live?: boolean }) => Promise<unknown>> = {
    "ci.overview": async ({ live }) => {
      const n = ++seen.reads;
      seen.most = Math.max(seen.most, ++seen.running);
      await new Promise((done) => setTimeout(done, tookMs(n, live === true)));
      seen.running--;
      return numbered(n);
    },
    "ci.repositories": async () => ({}),
  };
  const adapter = Object.assign(Object.create(demo) as DataAdapter, {
    subscribe: () => () => {},
    call: ((op: string, args: never) => (override[op] ? override[op](args) : demo.call(op as never, args))) as DataAdapter["call"],
  });
  const core = echoCore();
  const wrapper = ({ children }: { children?: ReactNode }) => (
    <BridgeProvider adapter={adapter} core={core} storeOptions={{ tickMs: 600_000 }}>
      {children}
    </BridgeProvider>
  );
  const { result } = renderHook(() => useCiRunners(), { wrapper });
  const shown = () => (result.current.view as unknown as CiOverview | null)?.jobs[0]?.name;
  return { result, seen, shown };
}

const pass = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

describe("the CI Runners page's reads", () => {
  it("shows a read that takes longer than the time between polls, one at a time", async () => {
    const { seen, shown } = page((_, live) => (live ? 12_000 : 0));
    await pass(1_000);
    expect(shown()).toBe("read 1");
    await pass(12_000);
    expect(shown()).toBe("read 2");
    await pass(20_000);
    expect(shown()).toBe("read 3");
    expect(seen.most).toBe(1);
  });

  it("never shows a read from before a switch changed, and reads again after it", async () => {
    const { result, shown } = page((n) => (n === 3 ? 4_000 : 0));
    await pass(1_000);
    expect(shown()).toBe("read 2");
    await pass(5_000);
    const names = new Set<string | undefined>();
    await act(async () => result.current.setRepository("acme/website", true));
    for (let i = 0; i < 9; i++) {
      await pass(500);
      names.add(shown());
    }
    expect(names).not.toContain("read 3");
    expect(shown()).toBe("read 4");
  });

  it("keeps the service's answer when the local records come later", async () => {
    const { shown } = page((_, live) => (live ? 0 : 40_000));
    await pass(31_000);
    expect(shown()).toBe("read 2");
    await pass(9_500);
    expect(shown()).not.toBe("read 1");
  });
});
