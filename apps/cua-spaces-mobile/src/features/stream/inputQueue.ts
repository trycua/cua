// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import type { InputAction } from "../../data/types";

/** Touches that wait at most. Past this the connection is stuck, and what is added is about a screen nobody sees. */
export const MAX_WAITING = 64;

export interface InputQueue {
  push(a: InputAction): void;
  /** Forgets what has not left yet (control given back, another desktop, the screen closed). */
  clear(): void;
}

/**
 * Touches and typing reach the desktop in the order they were made: each is its own call, and two calls under way at
 * once can arrive the other way round ("sl" for "ls"). One is under way at a time. While it is, scrolling adds up into
 * one scroll and typing into one text, so a slow connection gets fewer calls, not a flood. When a call fails, what
 * waited behind it is dropped: it was meant for the screen that call would have made.
 */
export function createInputQueue(send: (a: InputAction) => Promise<void>, settled: (error: unknown) => void): InputQueue {
  let waiting: InputAction[] = [];
  let busy = false;

  const run = async () => {
    if (busy) return;
    busy = true;
    for (let a = waiting.shift(); a; a = waiting.shift()) {
      try {
        await send(a);
        settled(null);
      } catch (e) {
        waiting = [];
        settled(e);
      }
    }
    busy = false;
  };

  return {
    push(a) {
      const last = waiting.at(-1);
      if (last?.type === "scroll" && a.type === "scroll") waiting[waiting.length - 1] = { ...a, dx: last.dx + a.dx, dy: last.dy + a.dy };
      else if (last?.type === "type" && a.type === "type") waiting[waiting.length - 1] = { type: "type", text: last.text + a.text };
      else if (waiting.length < MAX_WAITING) waiting.push(a);
      void run();
    },
    clear() {
      waiting = [];
    },
  };
}
