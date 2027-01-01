// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What opens a window while the app is still starting: a second launch, a
// link, a menu command, the global shortcut, a notch or notification click,
// or an agent's request for a viewer. A page's preload asks the main process
// for its platform before anything else, and blocks until it is answered: a
// window opened before `installBridgeIpc` stays blank for good. So these wait
// until the app can answer its pages, then run in the order they came.
// No Electron here.

export class AfterStart {
  /** What waits; null once started. */
  private waiting: (() => void)[] | null = [];

  /** Runs `f` now when the app has started, else once it has. */
  run(f: () => void): void {
    if (this.waiting) this.waiting.push(f);
    else f();
  }

  /** The app can answer its pages: runs what waited. */
  started(): void {
    const waited = this.waiting ?? [];
    this.waiting = null;
    for (const f of waited) f();
  }
}
