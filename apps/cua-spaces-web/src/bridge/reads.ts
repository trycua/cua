// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * A store's reads of the host by name: one at a time each, and never an
 * answer older than what was asked for. A read already on its way may have
 * been answered before a change (a delete, a rename, the host's "this
 * changed"), so `fresh` during one reads again after it; every `fresh`
 * asked for meanwhile shares that one next read.
 */
export class Reads<Name extends string> {
  private readonly running = new Map<Name, Promise<void>>();
  private readonly next = new Map<Name, Promise<void>>();

  /** `load` reads `name` and keeps its own errors. */
  constructor(private readonly load: (name: Name) => Promise<void>) {}

  /** The read on its way, if there is one. */
  current(name: Name): Promise<void> | undefined {
    return this.running.get(name);
  }

  /** The read on its way, else a new one (a poll: it asks again soon anyway). */
  join(name: Name): Promise<void> {
    const running = this.running.get(name);
    if (running) return running;
    const p = this.load(name).finally(() => this.running.delete(name));
    this.running.set(name, p);
    return p;
  }

  /** Whether the read of `name` on its way was asked for again since: its answer may be from before a change, and another follows. */
  overtaken(name: Name): boolean {
    return this.next.has(name);
  }

  /** A read that starts now or later, never one that started before this call. */
  fresh(name: Name): Promise<void> {
    const running = this.running.get(name);
    if (!running) return this.join(name);
    let next = this.next.get(name);
    if (!next) {
      const again = () => {
        this.next.delete(name);
        return this.join(name);
      };
      next = running.then(again, again);
      this.next.set(name, next);
    }
    return next;
  }
}
