// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Files sent into a Space: the host answers once every file is there and
// verified, which for a large one is minutes. The line under the drop well
// says "Sending" until then, and how it ended is the host's to say.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { DataAdapter } from "../adapter";
import { createWebkitAdapter } from "../adapters/webkit";
import { unavailableCore } from "../core";
import type { HostWindow } from "../detect";
import { sendFiles, type DropStatus } from "../space-files";
import type { WebkitRequest } from "../webkit-protocol";

type Answer = { ok: true; result: unknown } | { ok: false; error: { code: string; message: string } };
type Post = (request: WebkitRequest) => Promise<unknown>;

const hosts: [string, (post: Post) => DataAdapter][] = [
  ["the Mac app", (post) => createWebkitAdapter({ webkit: { messageHandlers: { cua: { postMessage: post } } } } as unknown as HostWindow)],
  [
    "the Electron shell",
    (post) => createWebkitAdapter({ cuaDesktop: { invoke: (_channel: string, r: WebkitRequest) => post(r) } } as unknown as HostWindow, { host: "electron" }),
  ],
];

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

describe.each(hosts)("a large file sent into a Space by %s", (_, connect) => {
  /** Starts sending; `answer` is the host's, when it is done. */
  const send = () => {
    const sent: WebkitRequest[] = [];
    let answer!: (a: Answer) => void;
    const adapter = connect((request) => {
      sent.push(request);
      return new Promise((resolve) => (answer = (a) => resolve({ id: request.id, ...a })));
    });
    const line: DropStatus[] = [];
    const done = sendFiles(adapter, unavailableCore("test: no core"), "local:dev", ["/tmp/dataset.tar"], (s) => line.push(s));
    return { sent, line, done, answer: (a: Answer) => answer(a) };
  };

  it("says it is being sent until the host has sent it", async () => {
    const { sent, line, done, answer } = send();
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(line.map((s) => s?.kind)).toEqual(["working"]);
    answer({ ok: true, result: [{ name: "dataset.tar", dest: "/home/cua/dataset.tar", bytes: 40_000_000_000 }] });
    await done;
    expect(line.at(-1)).toEqual({ kind: "done", text: "dataset.tar" });
    expect(sent.map((r) => r.method)).toEqual(["spaces.sendFiles"]);
  });

  it("gives the host's reason when it fails along the way", async () => {
    const { line, done, answer } = send();
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    answer({ ok: false, error: { code: "failed", message: "No space left in the Space" } });
    await done;
    expect(line.at(-1)).toEqual({ kind: "failed", text: "No space left in the Space" });
  });
});
