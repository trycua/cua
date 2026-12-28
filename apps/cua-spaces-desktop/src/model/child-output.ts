// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The end of a command whose answer is what it printed. Node says `exit` when
// the process ends, which can be before the last of its output was read;
// `close` follows once the pipes are drained.
import type { ChildProcess } from "node:child_process";

/** How long after its exit a command's output may stay open (a process it started can hold the pipes). */
const DRAIN_MS = 2_000;

/** Calls `f` once, with how `child` ended, after its output was read to the end. */
export function onFinished(child: ChildProcess, f: (code: number | null, signal: NodeJS.Signals | null) => void, drainMs = DRAIN_MS): void {
  child.once("exit", (code, signal) => {
    let told = false;
    const tell = () => {
      if (told) return;
      told = true;
      clearTimeout(timer);
      f(code, signal);
    };
    const timer = setTimeout(tell, drainMs);
    child.once("close", tell);
  });
}
