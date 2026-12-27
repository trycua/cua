/**
 * Offline unit tests for cursor mask polling and abortable window enumeration.
 * Run: npm test (or pnpm test)
 */
import { strict as assert } from 'node:assert';
import { getEventListeners } from 'node:events';
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, it } from 'node:test';
import {
  createDefaultOpenWindows,
  createMaskPoller,
  DEFAULT_MASK_POLL_INTERVAL_MS,
  execFileWithAbort,
  OpenWindow,
  resolveMacOSGetWindowsBinary,
} from '../src/mask-polling.js';

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(turns = 10): Promise<void> {
  for (let i = 0; i < turns; i++) {
    await Promise.resolve();
  }
}

interface ScheduledTimer {
  id: number;
  runAt: number;
  callback: () => void;
}

function createFakeClock() {
  let now = 0;
  let nextId = 1;
  const timers = new Map<number, ScheduledTimer>();

  const setTimeoutFn = (callback: () => void, ms: number): ReturnType<typeof setTimeout> => {
    const id = nextId++;
    timers.set(id, { id, runAt: now + Math.max(0, ms), callback });
    return id as unknown as ReturnType<typeof setTimeout>;
  };

  const clearTimeoutFn = (handle: ReturnType<typeof setTimeout>): void => {
    timers.delete(handle as unknown as number);
  };

  const advanceBy = async (ms: number): Promise<void> => {
    const target = now + ms;
    while (true) {
      let earliest: ScheduledTimer | null = null;
      for (const timer of timers.values()) {
        if (timer.runAt <= target && (earliest === null || timer.runAt < earliest.runAt)) {
          earliest = timer;
        }
      }
      if (!earliest) break;
      timers.delete(earliest.id);
      now = earliest.runAt;
      earliest.callback();
      await flushMicrotasks();
    }
    now = target;
  };

  return {
    get now() {
      return now;
    },
    get pendingCount() {
      return timers.size;
    },
    setTimeoutFn,
    clearTimeoutFn,
    advanceBy,
  };
}

function sampleWindow(title: string): OpenWindow {
  return {
    title,
    bounds: { x: 0, y: 0, width: 100, height: 100 },
    owner: { name: 'Terminal' },
  };
}

async function waitForFile(filePath: string, timeoutMs = 5000): Promise<string> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (existsSync(filePath)) {
      const content = readFileSync(filePath, 'utf8').trim();
      if (content.length > 0) return content;
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error(`Timed out waiting for ${filePath}`);
}

function isPidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'ESRCH') return false;
    return true;
  }
}

async function waitForPidExit(pid: number, timeoutMs = 5000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!isPidAlive(pid)) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error(`Timed out waiting for pid ${pid} to exit`);
}

describe('createMaskPoller', () => {
  it('never overlaps calls when listWindows takes longer than the 500ms interval', async () => {
    const clock = createFakeClock();
    const pending: Deferred<OpenWindow[]>[] = [];
    let inFlight = 0;
    let maxConcurrency = 0;
    let calls = 0;
    const applied: OpenWindow[][] = [];

    const poller = createMaskPoller({
      intervalMs: DEFAULT_MASK_POLL_INTERVAL_MS,
      timeoutMs: 5000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: async () => {
        calls++;
        inFlight++;
        maxConcurrency = Math.max(maxConcurrency, inFlight);
        const d = deferred<OpenWindow[]>();
        pending.push(d);
        try {
          return await d.promise;
        } finally {
          inFlight--;
        }
      },
      applyWindows: (windows) => {
        applied.push(windows);
      },
    });

    poller.start();
    assert.equal(calls, 0);

    await clock.advanceBy(500);
    assert.equal(calls, 1);
    assert.equal(poller.isInFlight(), true);

    // Advance past several 500ms intervals while the first call is still running.
    await clock.advanceBy(2000);
    assert.equal(calls, 1);
    assert.equal(maxConcurrency, 1);

    // Complete first call; next call must wait a full 500ms after completion.
    pending[0].resolve([sampleWindow('one')]);
    await flushMicrotasks();
    assert.equal(poller.isInFlight(), false);
    assert.equal(applied.length, 1);

    await clock.advanceBy(499);
    assert.equal(calls, 1);
    await clock.advanceBy(1);
    assert.equal(calls, 2);
    assert.equal(maxConcurrency, 1);

    pending[1].resolve([sampleWindow('two')]);
    await flushMicrotasks();
    poller.stop();
    assert.equal(applied.length, 2);
    assert.equal(clock.pendingCount, 0);
  });

  it('polls at a 500ms cadence for fast calls and is idempotent on repeated start()', async () => {
    const clock = createFakeClock();
    const callTimes: number[] = [];
    const appliedTitles: string[] = [];

    const poller = createMaskPoller({
      intervalMs: 500,
      timeoutMs: 5000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: async () => {
        callTimes.push(clock.now);
        return [sampleWindow(`w-${callTimes.length}`)];
      },
      applyWindows: (windows) => {
        appliedTitles.push(windows[0].title);
      },
    });

    poller.start();
    poller.start();
    poller.start();

    await clock.advanceBy(1500);
    assert.deepEqual(callTimes, [500, 1000, 1500]);
    assert.deepEqual(appliedTitles, ['w-1', 'w-2', 'w-3']);

    poller.stop();
    await clock.advanceBy(2000);
    assert.deepEqual(callTimes, [500, 1000, 1500]);
    assert.equal(clock.pendingCount, 0);
  });

  it('aborts in-flight call on stop(), drops stale masks, and does not reschedule', async () => {
    const clock = createFakeClock();
    const inflight = deferred<OpenWindow[]>();
    let observedSignal: AbortSignal | null = null;
    let calls = 0;
    const applied: OpenWindow[][] = [];
    const errors: unknown[] = [];

    const poller = createMaskPoller({
      intervalMs: 500,
      timeoutMs: 5000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: (signal) => {
        calls++;
        observedSignal = signal;
        return inflight.promise;
      },
      applyWindows: (windows) => {
        applied.push(windows);
      },
      onError: (err) => {
        errors.push(err);
      },
    });

    poller.start();
    await clock.advanceBy(500);
    assert.equal(calls, 1);
    assert.equal(observedSignal!.aborted, false);

    poller.stop();
    assert.equal(poller.isRunning(), false);
    assert.equal(observedSignal!.aborted, true);
    assert.equal(clock.pendingCount, 0);

    // Resolving after stop must not apply stale masks or schedule a new tick.
    inflight.resolve([sampleWindow('stale')]);
    await flushMicrotasks();
    assert.equal(applied.length, 0);
    assert.equal(errors.length, 0);
    assert.equal(poller.isInFlight(), false);

    await clock.advanceBy(5000);
    assert.equal(calls, 1);
    assert.equal(clock.pendingCount, 0);
  });

  it('handles stop() then start() while an old tick is still in flight without overlap or starvation', async () => {
    const clock = createFakeClock();
    const first = deferred<OpenWindow[]>();
    let calls = 0;
    let inFlight = 0;
    let maxConcurrency = 0;
    const appliedTitles: string[] = [];

    const poller = createMaskPoller({
      intervalMs: 500,
      timeoutMs: 5000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: async () => {
        calls++;
        inFlight++;
        maxConcurrency = Math.max(maxConcurrency, inFlight);
        try {
          if (calls === 1) {
            return await first.promise;
          }
          return [sampleWindow(`gen-${calls}`)];
        } finally {
          inFlight--;
        }
      },
      applyWindows: (windows) => {
        appliedTitles.push(windows[0].title);
      },
    });

    poller.start();
    await clock.advanceBy(500);
    assert.equal(calls, 1);

    poller.stop();
    poller.start();

    // Even after 2000ms, the new generation waits for the prior call to finish.
    await clock.advanceBy(2000);
    assert.equal(calls, 1);
    assert.equal(maxConcurrency, 1);

    // Once the stale call resolves, its result is dropped and the new generation is scheduled.
    first.resolve([sampleWindow('stale-gen-1')]);
    await flushMicrotasks();
    assert.deepEqual(appliedTitles, []);

    await clock.advanceBy(500);
    assert.equal(calls, 2);
    assert.equal(maxConcurrency, 1);
    assert.deepEqual(appliedTitles, ['gen-2']);

    poller.stop();
    assert.equal(clock.pendingCount, 0);
  });

  it('catches rejections, sync throws, and undefined results without leaking the lock', async () => {
    const clock = createFakeClock();
    let attempt = 0;
    const errors: unknown[] = [];
    const appliedTitles: string[] = [];

    const poller = createMaskPoller({
      intervalMs: 500,
      timeoutMs: 5000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: () => {
        attempt++;
        if (attempt === 1) return Promise.reject(new Error('async boom'));
        if (attempt === 2) throw new Error('sync boom');
        if (attempt === 3) return Promise.resolve(undefined);
        return Promise.resolve([sampleWindow('recovered')]);
      },
      applyWindows: (windows) => {
        appliedTitles.push(windows[0].title);
      },
      onError: (err) => {
        errors.push(err);
      },
    });

    poller.start();
    await clock.advanceBy(2000);

    assert.equal(attempt, 4);
    assert.equal(errors.length, 2);
    assert.deepEqual(appliedTitles, ['recovered']);
    assert.equal(poller.isInFlight(), false);

    poller.stop();
    assert.equal(clock.pendingCount, 0);
  });

  it('aborts hung abortable calls on timeout and resumes on the next interval', async () => {
    const clock = createFakeClock();
    let calls = 0;
    const timeouts: number[] = [];
    const errors: unknown[] = [];
    const appliedTitles: string[] = [];

    const poller = createMaskPoller({
      intervalMs: 500,
      timeoutMs: 2000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: (signal) => {
        calls++;
        if (calls === 1) {
          return new Promise<OpenWindow[]>((_resolve, reject) => {
            signal.addEventListener('abort', () => reject(signal.reason), { once: true });
          });
        }
        return Promise.resolve([sampleWindow('after-timeout')]);
      },
      applyWindows: (windows) => {
        appliedTitles.push(windows[0].title);
      },
      onTimeout: (ms) => timeouts.push(ms),
      onError: (err) => errors.push(err),
    });

    poller.start();
    await clock.advanceBy(500);
    assert.equal(calls, 1);

    await clock.advanceBy(1999);
    assert.equal(timeouts.length, 0);
    assert.equal(calls, 1);

    await clock.advanceBy(1);
    assert.deepEqual(timeouts, [2000]);
    assert.equal(errors.length, 0);
    assert.equal(poller.isInFlight(), false);

    await clock.advanceBy(500);
    assert.equal(calls, 2);
    assert.deepEqual(appliedTitles, ['after-timeout']);

    poller.stop();
    assert.equal(clock.pendingCount, 0);
  });

  it('never spawns a second call while a non-abortable call remains stuck past timeout', async () => {
    const clock = createFakeClock();
    const stuck = deferred<OpenWindow[]>();
    let calls = 0;
    let firstSignal: AbortSignal | null = null;
    const timeouts: number[] = [];
    const appliedTitles: string[] = [];

    const poller = createMaskPoller({
      intervalMs: 500,
      timeoutMs: 1000,
      setTimeoutFn: clock.setTimeoutFn,
      clearTimeoutFn: clock.clearTimeoutFn,
      listWindows: (signal) => {
        calls++;
        if (calls === 1) {
          firstSignal = signal;
          // Intentionally ignore signal to simulate a non-abortable upstream call.
          return stuck.promise;
        }
        return Promise.resolve([sampleWindow('fresh')]);
      },
      applyWindows: (windows) => {
        appliedTitles.push(windows[0].title);
      },
      onTimeout: (ms) => timeouts.push(ms),
    });

    poller.start();
    await clock.advanceBy(500);
    assert.equal(calls, 1);

    await clock.advanceBy(10_000);
    assert.equal(firstSignal!.aborted, true);
    assert.deepEqual(timeouts, [1000]);
    assert.equal(calls, 1);
    assert.equal(poller.isInFlight(), true);

    // Late resolution is discarded and polling resumes once the promise finally settles.
    stuck.resolve([sampleWindow('too-late')]);
    await flushMicrotasks();
    assert.deepEqual(appliedTitles, []);
    assert.equal(poller.isInFlight(), false);

    await clock.advanceBy(500);
    assert.equal(calls, 2);
    assert.deepEqual(appliedTitles, ['fresh']);

    poller.stop();
    assert.equal(clock.pendingCount, 0);
  });
});

describe('createDefaultOpenWindows', () => {
  it('invokes the resolved macOS binary directly with AbortSignal and caches resolution', async () => {
    let resolveCalls = 0;
    const execCalls: { binary: string; args: readonly string[] }[] = [];
    let fallbackCalls = 0;

    const listWindows = createDefaultOpenWindows(
      async () => {
        fallbackCalls++;
        return [];
      },
      {
        platform: 'darwin',
        resolveBinary: () => {
          resolveCalls++;
          return '/opt/fake/get-windows/main';
        },
        execFileFn: async (binary, args) => {
          execCalls.push({ binary, args });
          return JSON.stringify([sampleWindow('Safari')]);
        },
      }
    );

    const controller = new AbortController();
    const first = await listWindows(controller.signal);
    const second = await listWindows(controller.signal);

    assert.equal(resolveCalls, 1);
    assert.equal(fallbackCalls, 0);
    assert.equal(execCalls.length, 2);
    assert.equal(execCalls[0].binary, '/opt/fake/get-windows/main');
    assert.deepEqual(execCalls[0].args, ['--open-windows-list']);
    assert.equal(first?.[0].title, 'Safari');
    assert.equal(second?.[0].title, 'Safari');
  });

  it('throws on invalid JSON or non-array output from the macOS helper', async () => {
    const controller = new AbortController();
    for (const badStdout of ['not-json', 'null', '{}']) {
      const listWindows = createDefaultOpenWindows(async () => [], {
        platform: 'darwin',
        resolveBinary: () => '/opt/fake/get-windows/main',
        execFileFn: async () => badStdout,
      });
      await assert.rejects(() => listWindows(controller.signal), /Error parsing window data/);
    }
  });

  it('delegates to fallbackOpenWindows on non-darwin or when binary is missing', async () => {
    const controller = new AbortController();
    let fallbackCalls = 0;

    const linuxList = createDefaultOpenWindows(
      async () => {
        fallbackCalls++;
        return [sampleWindow('XTerm')];
      },
      { platform: 'linux' }
    );
    const darwinMissing = createDefaultOpenWindows(
      async () => {
        fallbackCalls++;
        return [sampleWindow('Fallback')];
      },
      { platform: 'darwin', resolveBinary: () => null }
    );

    assert.equal((await linuxList(controller.signal))?.[0].title, 'XTerm');
    assert.equal((await darwinMissing(controller.signal))?.[0].title, 'Fallback');
    assert.equal(fallbackCalls, 2);
  });

  it('rejects immediately when the signal is already aborted', async () => {
    const controller = new AbortController();
    controller.abort(new Error('already cancelled'));
    let called = false;

    const listWindows = createDefaultOpenWindows(
      async () => {
        called = true;
        return [];
      },
      { platform: 'linux' }
    );

    await assert.rejects(() => listWindows(controller.signal), /already cancelled/);
    assert.equal(called, false);
  });

  if (process.platform !== 'win32') {
    it('allows macOS helper output larger than Node default 1 MiB and honors maxBuffer', async () => {
      const dir = mkdtempSync(join(tmpdir(), 'cuabot-mask-maxbuf-'));
      const helperScriptPath = join(dir, 'fake-get-windows.cjs');
      const helperPath = join(dir, 'fake-get-windows');
      const controller = new AbortController();
      const shellQuote = (value: string) => `'${value.replace(/'/g, "'\\''")}'`;

      try {
        const titleLength = 1200 * 1024;
        writeFileSync(
          helperScriptPath,
          `const title = 'x'.repeat(${titleLength}); process.stdout.write(JSON.stringify([{ title, bounds: { x: 0, y: 0, width: 10, height: 10 }, owner: { name: 'App' } }]));\n`
        );
        writeFileSync(
          helperPath,
          `#!/bin/sh\nexec ${shellQuote(process.execPath)} ${shellQuote(helperScriptPath)}\n`,
          { mode: 0o755 }
        );
        chmodSync(helperPath, 0o755);

        const defaultList = createDefaultOpenWindows(async () => [], {
          platform: 'darwin',
          resolveBinary: () => helperPath,
        });
        const windows = await defaultList(controller.signal);
        assert.equal(windows?.length, 1);
        assert.equal(windows?.[0].title.length, titleLength);

        const smallBufferList = createDefaultOpenWindows(async () => [], {
          platform: 'darwin',
          resolveBinary: () => helperPath,
          maxBuffer: 1024,
        });
        await assert.rejects(
          () => smallBufferList(controller.signal),
          (error: unknown) =>
            (error as NodeJS.ErrnoException).code === 'ERR_CHILD_PROCESS_STDIO_MAXBUFFER'
        );
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    });
  }

  if (process.platform === 'darwin') {
    it('resolves the installed get-windows macOS main binary', () => {
      const binaryPath = resolveMacOSGetWindowsBinary();
      assert.ok(binaryPath !== null, 'expected get-windows macOS main binary to resolve');
      assert.ok(binaryPath.endsWith('/main'));
      assert.equal(existsSync(binaryPath), true);
    });
  }
});

describe('execFileWithAbort', () => {
  it('returns stdout for a normal child process', async () => {
    const stdout = await execFileWithAbort(process.execPath, ['-e', 'process.stdout.write("ok")']);
    assert.equal(stdout, 'ok');
  });

  it('rejects without spawning when signal is already aborted', async () => {
    const controller = new AbortController();
    controller.abort();
    await assert.rejects(() => execFileWithAbort(process.execPath, ['-e', ''], controller.signal));
  });

  it('terminates a hung child process on abort and waits until it exits', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'cuabot-mask-abort-'));
    const pidFile = join(dir, 'pid');
    const controller = new AbortController();

    try {
      const script = [
        `const fs = require('fs');`,
        `fs.writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));`,
        `setTimeout(() => {}, 30000);`,
      ].join(' ');

      const run = execFileWithAbort(process.execPath, ['-e', script], controller.signal, {
        killGraceMs: 500,
      });
      const childPid = Number.parseInt(await waitForFile(pidFile), 10);
      assert.ok(Number.isInteger(childPid) && childPid > 1);
      assert.equal(isPidAlive(childPid), true);

      controller.abort(new Error('timed out'));
      await assert.rejects(() => run, /timed out/);
      assert.equal(isPidAlive(childPid), false);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('settles cleanly on ENOENT and does not leak abort listeners', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'cuabot-mask-enoent-'));
    const missingBinary = join(dir, 'does-not-exist');
    const controller = new AbortController();

    try {
      assert.equal(getEventListeners(controller.signal, 'abort').length, 0);
      await assert.rejects(
        () => execFileWithAbort(missingBinary, [], controller.signal),
        (error: unknown) => (error as NodeJS.ErrnoException).code === 'ENOENT'
      );
      assert.equal(getEventListeners(controller.signal, 'abort').length, 0);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  if (process.platform !== 'win32') {
    it('rejects promptly on abort if child exits first while a grandchild holds stdio open', async () => {
      const dir = mkdtempSync(join(tmpdir(), 'cuabot-mask-grandchild-'));
      const childPidFile = join(dir, 'child.pid');
      const grandchildPidFile = join(dir, 'grandchild.pid');
      const stopFile = join(dir, 'stop');
      const controller = new AbortController();
      let grandchildPid: number | null = null;

      try {
        const grandchildScript = [
          `const fs = require('fs');`,
          `if (fs.existsSync(${JSON.stringify(stopFile)})) process.exit(0);`,
          `const timer = setTimeout(() => process.exit(0), 1500);`,
          `const poll = setInterval(() => {`,
          `  if (fs.existsSync(${JSON.stringify(stopFile)})) {`,
          `    clearTimeout(timer);`,
          `    clearInterval(poll);`,
          `    process.exit(0);`,
          `  }`,
          `}, 20);`,
        ].join(' ');
        const childScript = [
          `const fs = require('fs');`,
          `const { spawn } = require('child_process');`,
          `const gc = spawn(process.execPath, ['-e', ${JSON.stringify(grandchildScript)}], {`,
          `  detached: true,`,
          `  stdio: 'inherit',`,
          `  windowsHide: true,`,
          `});`,
          `fs.writeFileSync(${JSON.stringify(grandchildPidFile)}, String(gc.pid));`,
          `fs.writeFileSync(${JSON.stringify(childPidFile)}, String(process.pid));`,
          `gc.unref();`,
          `process.exit(0);`,
        ].join(' ');

        const run = execFileWithAbort(process.execPath, ['-e', childScript], controller.signal);
        const childPid = Number.parseInt(await waitForFile(childPidFile), 10);
        grandchildPid = Number.parseInt(await waitForFile(grandchildPidFile), 10);
        assert.ok(Number.isInteger(childPid) && childPid > 1);
        assert.ok(Number.isInteger(grandchildPid) && grandchildPid > 1);

        // Ensure the direct child has exited and Node has processed the exit event
        // while the grandchild still holds inherited stdout/stderr open.
        await waitForPidExit(childPid);
        await new Promise((resolve) => setTimeout(resolve, 150));
        assert.equal(isPidAlive(grandchildPid), true);

        const abortedAt = Date.now();
        controller.abort(new Error('aborted after child exit'));
        await assert.rejects(() => run, /aborted after child exit/);
        const elapsedMs = Date.now() - abortedAt;

        assert.ok(elapsedMs < 500, `expected prompt rejection after abort, got ${elapsedMs}ms`);
        assert.equal(getEventListeners(controller.signal, 'abort').length, 0);
      } finally {
        writeFileSync(stopFile, '1');
        if (grandchildPid !== null && grandchildPid > 1) {
          await waitForPidExit(grandchildPid, 3000).catch(() => {});
        }
        rmSync(dir, { recursive: true, force: true });
      }
    });

    it('escalates to SIGKILL when a child ignores SIGTERM and settles only after exit', async () => {
      const dir = mkdtempSync(join(tmpdir(), 'cuabot-mask-sigkill-'));
      const pidFile = join(dir, 'pid');
      const controller = new AbortController();

      try {
        const script = [
          `const fs = require('fs');`,
          `process.on('SIGTERM', () => {});`,
          `fs.writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));`,
          `setTimeout(() => {}, 30000);`,
        ].join(' ');

        const run = execFileWithAbort(process.execPath, ['-e', script], controller.signal, {
          killGraceMs: 100,
        });
        const childPid = Number.parseInt(await waitForFile(pidFile), 10);
        assert.ok(Number.isInteger(childPid) && childPid > 1);
        assert.equal(isPidAlive(childPid), true);

        const startedAt = Date.now();
        controller.abort(new Error('stuck on sigterm'));
        await assert.rejects(() => run, /stuck on sigterm/);
        const elapsedMs = Date.now() - startedAt;

        assert.ok(elapsedMs >= 80, `expected escalation after grace period, got ${elapsedMs}ms`);
        assert.equal(isPidAlive(childPid), false);
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    });
  }
});
