// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// One polled read of the daemon, shared by everyone who asks for it. A call
// that outlives its deadline stays the one in flight, and later reads wait on
// it: aborting only drops this side of an SDK call (the SDK runs it on as a
// task of its own), so asking again at each deadline would pile calls up
// behind a daemon that hangs.
import { TimeoutError, type Outcome } from "./time";

/** The read was given up: the polling stopped, or the connection was replaced. */
export class DroppedError extends Error {
  constructor() {
    super("the read was dropped");
    this.name = "DroppedError";
  }
}

interface Call<T> {
  /** Its place among the calls made (0 until it is made): a later one knows more. */
  at: number;
  waiters: Set<(o: Outcome<T>) => void>;
}

export class SharedRead<T> {
  /** One read from before a change, and one from after it. */
  private static readonly most = 2;
  private made = 0;
  private running = new Set<Call<T>>();
  private newest: Call<T> | null = null;
  /** A fresh read waiting for one of `most` to end; every later fresh read shares it. */
  private queued: Call<T> | null = null;
  private abort = new AbortController();

  constructor(
    private readonly ask: (signal: AbortSignal) => Promise<T>,
    /** How long one reader waits (s). */
    private readonly seconds: () => number,
  ) {}

  /** The answer of the call in flight, or of a new one. `fresh`: only of a call made from now on, which shows the change just made. */
  async read(fresh = false): Promise<{ at: number; answer: Outcome<T> }> {
    let call: Call<T>;
    if (!fresh) call = this.newest ?? this.start({ at: 0, waiters: new Set() });
    else if (this.running.size < SharedRead.most) call = this.start({ at: 0, waiters: new Set() });
    else call = this.queued ??= { at: 0, waiters: new Set() };
    const answer = await this.wait(call);
    return { at: call.at, answer };
  }

  /** Aborts the calls in flight and lets go of their readers; the next read makes a new call. */
  reset(): void {
    const calls = [...this.running, ...(this.queued ? [this.queued] : [])];
    const { abort } = this;
    this.abort = new AbortController();
    this.running = new Set();
    this.newest = null;
    this.queued = null;
    abort.abort();
    for (const call of calls) SharedRead.tell(call, { ok: false, error: new DroppedError() });
  }

  private start(call: Call<T>): Call<T> {
    const { signal } = this.abort;
    call.at = ++this.made;
    this.running.add(call);
    this.newest = call;
    const settle = (o: Outcome<T>) => {
      if (signal.aborted) return;
      this.running.delete(call);
      if (this.newest === call) this.newest = null;
      const next = this.queued;
      this.queued = null;
      if (next) this.start(next);
      SharedRead.tell(call, o);
    };
    new Promise<T>((resolve) => resolve(this.ask(signal))).then(
      (value) => settle({ ok: true, value }),
      (error: unknown) => settle({ ok: false, error }),
    );
    return call;
  }

  private wait(call: Call<T>): Promise<Outcome<T>> {
    return new Promise((resolve) => {
      const seconds = this.seconds();
      const finish = (o: Outcome<T>) => {
        clearTimeout(timer);
        call.waiters.delete(finish);
        resolve(o);
      };
      const timer = setTimeout(() => finish({ ok: false, error: new TimeoutError(seconds) }), seconds * 1000);
      call.waiters.add(finish);
    });
  }

  private static tell<T>(call: Call<T>, o: Outcome<T>): void {
    for (const waiter of [...call.waiters]) waiter(o);
  }
}
