// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// How the Agents page fills in on an account like a busy one (CUA-2849):
// every Space's thread answers when its machine does, one is far slower, one
// is off. Rows must show as their Space answers, and the slow ones must hold
// up nothing (before: the first row came when the slowest answered).
//
// Each Space's answer waits for the test to let it through, not for a time:
// the test checks which rows are drawn while the slow Spaces have not
// answered, so a busy machine cannot make it fail (#7998).

import { cleanup, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { wasmBuilt } from "@/bridge/__tests__/testCore";
import { mountApp, stubBrowserApis } from "./app-harness";

afterEach(cleanup);
beforeEach(() => localStorage.clear());
stubBrowserApis();

const q = (s: string) => document.querySelector<HTMLElement>(s);
const CODEX = "[data-chat='local:design-review/codex']";
const HERMES = "[data-chat='relay:mac-mini/release-checks/hermes']";
/** Only an upper bound on the page's own work: the assertions are about order, not time. */
const BOUND = { timeout: 15_000 };

/** The account's Spaces, fastest first; `off` is a machine that is off. */
const FAST = [
  "local:design-review",
  "local:agent-sandbox",
  "relay:mac-mini/release-checks",
  "relay:mac-mini/qa-windows",
  "relay:linux-box/ubuntu-build",
  "relay:linux-box/windows-legacy",
];
const SLOW = ["relay:space-sam-qa-shared", "relay:space-priya-checkout"];
const OFF = "relay:space-qa-regression";

/** A visit to the Agents page whose Spaces answer only once `answer` lets them. */
async function visit() {
  const gates = new Map<string, { open: Promise<void>; release: () => void }>();
  for (const space of [...FAST, ...SLOW]) {
    let release!: () => void;
    const open = new Promise<void>((r) => (release = r));
    gates.set(space, { open, release });
  }
  const host: { demo?: { call(op: never, args: never): Promise<unknown> } } = {};
  const app = await mountApp("/agents", {
    failsCreates: false,
    listsGhost: false,
    intercept: (op, args) => {
      const space = (args as { spaceId?: string }).spaceId;
      if (!op.startsWith("thread.") || !space) return undefined;
      if (space === OFF) return Promise.reject(new Error("machine is offline"));
      const gate = gates.get(space);
      if (!gate) return undefined;
      return gate.open.then(() => host.demo!.call(op as never, args as never));
    },
  });
  host.demo = app.demo;
  const answer = (spaces: string[]) => spaces.forEach((s) => gates.get(s)!.release());
  return { answer };
}

describe.skipIf(!wasmBuilt)("the Agents page on a busy account", () => {
  it("shows rows as their Spaces answer, not when the slowest one does", async () => {
    const { answer } = await visit();
    answer(FAST);
    // Drawn while the slow Spaces have not answered yet.
    await waitFor(() => {
      expect(q(CODEX), "codex row").toBeTruthy();
      expect(q(HERMES), "hermes row").toBeTruthy();
    }, BOUND);
    answer(SLOW);
  }, 30_000);

  it("the next visit draws from the last one at once, before any Space answers", async () => {
    const first = await visit();
    first.answer([...FAST, ...SLOW]);
    await waitFor(() => {
      expect(q(CODEX), "codex row").toBeTruthy();
      expect(q(HERMES), "hermes row").toBeTruthy();
      expect(q("[data-agents-loading]"), "still checking").toBeNull();
    }, BOUND);
    cleanup();

    const warm = await visit();
    // No Space has answered this visit: the rows come from the last one.
    await waitFor(() => {
      expect(q(CODEX), "codex row").toBeTruthy();
      expect(q(HERMES), "hermes row").toBeTruthy();
    }, BOUND);
    warm.answer([...FAST, ...SLOW]);
  }, 60_000);
});
