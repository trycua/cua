// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Deleting a Space on the Electron shell: the shell answers `spaces.delete`
// at once unless it is asked to wait, and says why one failed only in that
// answer. A page that did not wait said "Deleted" while the Space, and its
// cloud bill, went on.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createWebkitAdapter } from "../adapters/webkit";
import { unavailableCore } from "../core";
import type { HostWindow } from "../detect";
import { BridgeStore } from "../store";
import type { WebkitRequest } from "../webkit-protocol";

const SPACE = "relay:m1/sandbox";
const list = (deleting: boolean) => ({
  loaded: true,
  selectedId: null,
  spaces: [{ space: { id: SPACE, name: "sandbox", os: "linux", status: "running", detail: "", lastUsedAt: 1 }, deleting }],
});

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

/** The shell as it answers (`bridge/spaces.ts`): at once, or when the delete ended for a page that waits. */
function shell() {
  const sent: WebkitRequest[] = [];
  let end!: (error?: string) => void;
  const ended = new Promise<string | undefined>((resolve) => (end = resolve));
  const invoke = async (_channel: string, r: WebkitRequest) => {
    sent.push(r);
    if (r.method === "spaces.delete" && r.args?.wait === true) {
      const error = await ended;
      if (error) return { id: r.id, ok: false, error: { code: "failed", message: error } };
    }
    return { id: r.id, ok: true, result: list(r.method === "spaces.delete") };
  };
  const adapter = createWebkitAdapter({ cuaDesktop: { invoke, on: () => () => {} } } as unknown as HostWindow, { host: "electron" });
  const store = new BridgeStore(adapter, unavailableCore("test: no core"));
  /** How the delete ended for the page: "deleted", or why not; null while it runs. */
  const remove = (removeOnly = false) => {
    const page = { said: null as string | null };
    void store.deleteSpace(SPACE, removeOnly).then(
      () => (page.said = "deleted"),
      (e: unknown) => (page.said = (e as Error).message),
    );
    return page;
  };
  return { store, sent, end, remove };
}

describe("deleting a Space on the Electron shell", () => {
  it("says why it failed, never that it is deleted, however long the host took", async () => {
    const { store, end, remove } = shell();
    const page = remove();
    // A cloud's teardown takes minutes: longer than a call may.
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(page.said).toBeNull();
    end("the cloud refused: credentials expired");
    await vi.advanceTimersByTimeAsync(0);
    expect(page.said).toBe("the cloud refused: credentials expired");
    store.dispose();
  });

  it("says it is deleted once it is, and asks the same of Remove from List", async () => {
    const { store, sent, end, remove } = shell();
    const page = remove(true);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(page.said).toBeNull();
    end();
    await vi.advanceTimersByTimeAsync(0);
    expect(page.said).toBe("deleted");
    expect(sent.find((r) => r.method === "spaces.delete")?.args).toEqual({ id: SPACE, removeOnly: true, wait: true });
    store.dispose();
  });
});
