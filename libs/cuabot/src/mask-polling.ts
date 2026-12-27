/**
 * Serialized cursor mask polling and abortable window enumeration.
 *
 * get-windows (9.x and 10.x) does not accept an AbortSignal or timeout:
 * - macOS invokes `<get-windows>/main --open-windows-list` via execFile with no
 *   timeout or signal and does not expose the ChildProcess handle.
 * - Linux invokes xprop/xwininfo with no timeout or signal (and returns
 *   undefined on top-level failure).
 * - Windows calls a synchronous native addon.
 *
 * To prevent overlapping helper processes when enumeration is slow or hangs:
 * - The next poll is scheduled with setTimeout only in finally after the prior
 *   tick settles, enforcing a strict concurrency of 1 even if a non-abortable
 *   call stays pending past the timeout or stop()/start() races with a tick.
 * - Each tick creates an AbortController with a bounded timeout; stop() clears
 *   all timers, bumps a generation counter, and aborts the active controller so
 *   stale results are dropped and never reschedule.
 * - On macOS, when the get-windows `main` binary is present, it is executed
 *   directly via execFileWithAbort so abort sends SIGTERM (escalating to
 *   SIGKILL after a grace period on that exact ChildProcess handle) and waits
 *   for the child to exit before settling.
 */

import { execFile } from 'child_process';
import { existsSync } from 'fs';
import { createRequire } from 'module';
import { dirname, join } from 'path';

export const DEFAULT_MASK_POLL_INTERVAL_MS = 500;
export const DEFAULT_MASK_POLL_TIMEOUT_MS = 5000;
export const DEFAULT_MASK_POLL_KILL_GRACE_MS = 500;
export const DEFAULT_MASK_POLL_MAX_BUFFER = 10 * 1024 * 1024;

export interface OpenWindow {
  title: string;
  bounds: {
    x: number;
    y: number;
    width: number;
    height: number;
  };
  owner: {
    name: string;
  };
}

export interface ExecFileWithAbortOptions {
  killGraceMs?: number;
  maxBuffer?: number;
}

export interface DefaultOpenWindowsOptions {
  platform?: NodeJS.Platform;
  resolveBinary?: () => string | null;
  execFileFn?: (binary: string, args: readonly string[], signal: AbortSignal) => Promise<string>;
  killGraceMs?: number;
  maxBuffer?: number;
}

export interface MaskPollerOptions {
  intervalMs?: number;
  timeoutMs?: number;
  listWindows: (signal: AbortSignal) => Promise<OpenWindow[] | undefined>;
  applyWindows: (windows: OpenWindow[], signal: AbortSignal) => Promise<void> | void;
  onTimeout?: (timeoutMs: number) => void;
  onError?: (error: unknown) => void;
  setTimeoutFn?: (callback: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimeoutFn?: (handle: ReturnType<typeof setTimeout>) => void;
}

export interface MaskPoller {
  start(): void;
  stop(): void;
  isRunning(): boolean;
  isInFlight(): boolean;
}

function createAbortError(message = 'Operation aborted'): Error {
  const error = new Error(message);
  error.name = 'AbortError';
  return error;
}

function createTimeoutError(timeoutMs: number): Error {
  const error = new Error(`Mask poll timed out after ${timeoutMs}ms`);
  error.name = 'TimeoutError';
  return error;
}

function getAbortError(signal?: AbortSignal): Error {
  const reason = signal?.reason;
  if (reason instanceof Error) return reason;
  if (typeof reason === 'string' && reason.length > 0) return createAbortError(reason);
  return createAbortError();
}

/**
 * Execute a binary with AbortSignal termination bound strictly to the spawned
 * ChildProcess handle. On abort, sends SIGTERM and escalates to SIGKILL after
 * killGraceMs if the child has not exited yet. The returned promise settles
 * only after the child exits and closes so callers never spawn a replacement
 * while the previous helper is still alive.
 */
export function execFileWithAbort(
  binary: string,
  args: readonly string[],
  signal?: AbortSignal,
  options: ExecFileWithAbortOptions = {}
): Promise<string> {
  if (signal?.aborted) {
    return Promise.reject(getAbortError(signal));
  }

  const killGraceMs = options.killGraceMs ?? DEFAULT_MASK_POLL_KILL_GRACE_MS;

  return new Promise<string>((resolve, reject) => {
    let settled = false;
    let exited = false;
    let aborted = false;
    let killTimer: ReturnType<typeof setTimeout> | null = null;

    const clearKillTimer = () => {
      if (killTimer !== null) {
        clearTimeout(killTimer);
        killTimer = null;
      }
    };

    const cleanup = () => {
      clearKillTimer();
      signal?.removeEventListener('abort', onAbort);
    };

    const finishResolve = (stdout: string) => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve(stdout);
    };

    const finishReject = (error: unknown) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(error);
    };

    const child = execFile(
      binary,
      [...args],
      {
        encoding: 'utf8',
        windowsHide: true,
        ...(options.maxBuffer !== undefined ? { maxBuffer: options.maxBuffer } : {}),
      },
      (error, stdout) => {
        if (aborted) {
          finishReject(getAbortError(signal));
          return;
        }
        if (error) {
          finishReject(error);
          return;
        }
        finishResolve(stdout);
      }
    );

    const destroyStdio = () => {
      child.stdout?.destroy();
      child.stderr?.destroy();
    };

    const isChildAlive = () =>
      !exited &&
      child.exitCode === null &&
      child.signalCode === null &&
      typeof child.pid === 'number' &&
      child.pid > 1;

    const signalChild = (sig: NodeJS.Signals) => {
      if (!isChildAlive()) return;
      try {
        child.kill(sig);
      } catch {
        // Process may have exited between the liveness check and kill().
      }
    };

    const onAbort = () => {
      if (settled || aborted) return;
      aborted = true;

      if (exited || child.exitCode !== null || child.signalCode !== null) {
        destroyStdio();
        return;
      }

      if (!isChildAlive()) return;

      if (killGraceMs <= 0) {
        signalChild('SIGKILL');
        return;
      }

      signalChild('SIGTERM');
      killTimer = setTimeout(() => {
        killTimer = null;
        signalChild('SIGKILL');
      }, killGraceMs);
      killTimer.unref?.();
    };

    child.once('exit', () => {
      exited = true;
      clearKillTimer();
      if (aborted) {
        destroyStdio();
      }
    });

    signal?.addEventListener('abort', onAbort, { once: true });
    if (signal?.aborted) {
      onAbort();
    }
  });
}

/**
 * Resolve the bundled macOS `main` helper binary shipped by `get-windows`.
 */
export function resolveMacOSGetWindowsBinary(): string | null {
  try {
    const require = createRequire(import.meta.url);
    const entryPath = require.resolve('get-windows');
    const binaryPath = join(dirname(entryPath), 'main');
    return existsSync(binaryPath) ? binaryPath : null;
  } catch {
    return null;
  }
}

/**
 * Create a window-enumeration function that supports aborting the macOS
 * `get-windows/main` helper directly and delegates to `fallbackOpenWindows` on
 * other platforms (or if the bundled binary cannot be located).
 */
export function createDefaultOpenWindows(
  fallbackOpenWindows: () => Promise<OpenWindow[] | undefined>,
  options: DefaultOpenWindowsOptions = {}
): (signal: AbortSignal) => Promise<OpenWindow[] | undefined> {
  const platform = options.platform ?? process.platform;
  const resolveBinary = options.resolveBinary ?? resolveMacOSGetWindowsBinary;
  const execFileFn =
    options.execFileFn ??
    ((binary, args, signal) =>
      execFileWithAbort(binary, args, signal, {
        killGraceMs: options.killGraceMs,
        maxBuffer: options.maxBuffer ?? DEFAULT_MASK_POLL_MAX_BUFFER,
      }));

  let resolvedMacBinary: string | null | undefined;

  return async (signal: AbortSignal): Promise<OpenWindow[] | undefined> => {
    if (signal.aborted) {
      throw getAbortError(signal);
    }

    if (platform === 'darwin') {
      if (resolvedMacBinary === undefined) {
        resolvedMacBinary = resolveBinary();
      }
      if (resolvedMacBinary !== null) {
        const stdout = await execFileFn(resolvedMacBinary, ['--open-windows-list'], signal);
        let parsed: unknown;
        try {
          parsed = JSON.parse(stdout);
        } catch {
          throw new Error('Error parsing window data');
        }
        if (!Array.isArray(parsed)) {
          throw new Error('Error parsing window data');
        }
        return parsed as OpenWindow[];
      }
    }

    return fallbackOpenWindows();
  };
}

/**
 * Create a single-flight, generation-guarded polling loop for cursor masks.
 */
export function createMaskPoller(options: MaskPollerOptions): MaskPoller {
  const intervalMs = options.intervalMs ?? DEFAULT_MASK_POLL_INTERVAL_MS;
  const timeoutMs = options.timeoutMs ?? DEFAULT_MASK_POLL_TIMEOUT_MS;
  const setTimeoutFn = options.setTimeoutFn ?? ((cb, ms) => setTimeout(cb, ms));
  const clearTimeoutFn = options.clearTimeoutFn ?? ((handle) => clearTimeout(handle));
  const { listWindows, applyWindows, onTimeout, onError } = options;

  let active = false;
  let inFlight = false;
  let generation = 0;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let currentController: AbortController | null = null;
  let currentTimeoutTimer: ReturnType<typeof setTimeout> | null = null;

  const scheduleNext = (scheduledGeneration: number): void => {
    if (!active || scheduledGeneration !== generation || timer !== null || inFlight) {
      return;
    }
    timer = setTimeoutFn(() => {
      timer = null;
      void runTick(scheduledGeneration);
    }, intervalMs);
  };

  const runTick = async (tickGeneration: number): Promise<void> => {
    if (!active || tickGeneration !== generation || inFlight) {
      return;
    }

    inFlight = true;
    const controller = new AbortController();
    currentController = controller;
    let timeoutTimer: ReturnType<typeof setTimeout> | null = null;

    const clearTickTimeout = () => {
      if (timeoutTimer !== null) {
        clearTimeoutFn(timeoutTimer);
        if (currentTimeoutTimer === timeoutTimer) {
          currentTimeoutTimer = null;
        }
        timeoutTimer = null;
      }
    };

    if (timeoutMs > 0 && Number.isFinite(timeoutMs)) {
      timeoutTimer = setTimeoutFn(() => {
        if (currentTimeoutTimer === timeoutTimer) {
          currentTimeoutTimer = null;
        }
        timeoutTimer = null;
        if (controller.signal.aborted) return;
        controller.abort(createTimeoutError(timeoutMs));
        try {
          onTimeout?.(timeoutMs);
        } catch {
          // Ignore caller logging errors.
        }
      }, timeoutMs);
      currentTimeoutTimer = timeoutTimer;
    }

    const isCurrent = () => active && tickGeneration === generation && !controller.signal.aborted;

    try {
      const windows = await listWindows(controller.signal);
      if (!isCurrent() || !Array.isArray(windows)) {
        return;
      }
      await applyWindows(windows, controller.signal);
    } catch (error) {
      if (!controller.signal.aborted) {
        try {
          onError?.(error);
        } catch {
          // Ignore caller logging errors.
        }
      }
    } finally {
      clearTickTimeout();
      if (currentController === controller) {
        currentController = null;
      }
      inFlight = false;
      if (active && timer === null) {
        scheduleNext(generation);
      }
    }
  };

  const start = (): void => {
    if (active) return;
    active = true;
    generation++;
    if (!inFlight) {
      scheduleNext(generation);
    }
  };

  const stop = (): void => {
    if (!active && timer === null && currentController === null && currentTimeoutTimer === null) {
      return;
    }
    active = false;
    generation++;
    if (timer !== null) {
      clearTimeoutFn(timer);
      timer = null;
    }
    if (currentTimeoutTimer !== null) {
      clearTimeoutFn(currentTimeoutTimer);
      currentTimeoutTimer = null;
    }
    if (currentController !== null) {
      const controller = currentController;
      currentController = null;
      controller.abort(createAbortError('Mask polling stopped'));
    }
  };

  return {
    start,
    stop,
    isRunning: () => active,
    isInFlight: () => inFlight,
  };
}
