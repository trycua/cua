/**
 * Telemetry client using PostHog for collecting anonymous usage data.
 */

import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { setImmediate } from 'node:timers/promises';
import { pino } from 'pino';
import { PostHog, type PostHogOptions } from 'posthog-node';
import { v4 as uuidv4 } from 'uuid';
import { parseToml, type TomlValue } from './toml';

// Controls how frequently telemetry will be sent (percentage)
export const TELEMETRY_SAMPLE_RATE = 100; // 100% sampling rate

// Longest flush() or shutdown() may hold up the host program, e.g. when it is offline
const SEND_TIMEOUT_MS = 5000;

// Injected at build time
const CORE_VERSION = typeof __CUA_VERSION__ === 'string' ? __CUA_VERSION__ : 'unknown';

// Public PostHog config for anonymous telemetry
// These values are intentionally public and meant for anonymous telemetry only
// https://posthog.com/docs/product-analytics/troubleshooting#is-it-ok-for-my-api-key-to-be-exposed-and-public
export const PUBLIC_POSTHOG_API_KEY = 'phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14';
export const PUBLIC_POSTHOG_HOST = 'https://eu.i.posthog.com';

const FALSY = new Set(['0', 'false', 'no', 'off', 'disable', 'disabled']);
const TRUTHY = new Set(['1', 'true', 'yes', 'on', 'enable', 'enabled']);

export const CI_ENV_VARS = [
  'CI',
  'GITHUB_ACTIONS',
  'GITLAB_CI',
  'BUILDKITE',
  'CIRCLECI',
  'JENKINS_URL',
  'TF_BUILD',
  'CONTINUOUS_INTEGRATION',
  'TEAMCITY_VERSION',
  'TRAVIS',
  'APPVEYOR',
  'BITBUCKET_BUILD_NUMBER',
  'CODEBUILD_BUILD_ID',
  'DRONE',
  'HUDSON_URL',
] as const;

type Env = Record<string, string | undefined>;

const norm = (v: string | undefined) => (v ?? '').trim().toLowerCase();

/** True when the process looks like it runs in CI. */
export function isCI(env: Env = process.env): boolean {
  return CI_ENV_VARS.some((name) => {
    const v = norm(env[name]);
    return v !== '' && !FALSY.has(v);
  });
}

/**
 * Shared Cua telemetry enablement rules.
 *
 * Off when DO_NOT_TRACK is non-empty and not "0", CUA_TELEMETRY is anything
 * but empty or 1/true/yes/on/enabled, legacy CUA_TELEMETRY_ENABLED is
 * 0/false/no/off/disabled, or legacy CUA_TELEMETRY_DISABLED is truthy. Then the machine setting
 * (`[telemetry] enabled` in `$CUA_HOME/config.toml`, default
 * `~/.cua/config.toml`, written by `cua telemetry off` and the Cua Spaces
 * app) decides; CUA_TELEMETRY=1 wins over it. Off by default in CI unless
 * CUA_TELEMETRY is explicitly on. Otherwise on.
 *
 * `homeDir` is the user's home when `env` has no HOME (the process's own
 * home directory for the client); without either no config file is read.
 */
export function isTelemetryEnabledFromEnv(env: Env = process.env, homeDir?: string): boolean {
  return telemetryChoice(env, homeDir) ?? !isCI(env);
}

/**
 * What the user chose in the environment or the machine setting: false is an
 * opt-out that nothing in the process may override, undefined is no choice.
 */
function telemetryChoice(env: Env, homeDir?: string): boolean | undefined {
  if (optedOutByEnv(env)) return false;
  if (TRUTHY.has(norm(env.CUA_TELEMETRY))) return true;
  return machineTelemetrySetting(env, homeDir);
}

function optedOutByEnv(env: Env): boolean {
  const dnt = norm(env.DO_NOT_TRACK);
  const cua = norm(env.CUA_TELEMETRY);
  return (
    (dnt !== '' && dnt !== '0') ||
    // Somebody set the switch, so a word it does not know is not a yes
    (cua !== '' && !TRUTHY.has(cua)) ||
    FALSY.has(norm(env.CUA_TELEMETRY_ENABLED)) ||
    TRUTHY.has(norm(env.CUA_TELEMETRY_DISABLED))
  );
}

/** The percentage of events to send. A value that is not a number may mean "off", so send none. */
function parseSampleRate(value: string | undefined): number {
  if (!value) return TELEMETRY_SAMPLE_RATE;
  const rate = Number.parseFloat(value);
  return Number.isNaN(rate) ? 0 : rate;
}

/**
 * The home directory, or '' for a user without one, for which Node throws. With HOME set to an
 * empty string os.homedir() is empty too, but the account still has a home.
 */
function findHomeDir(): string {
  try {
    return os.homedir() || os.userInfo().homedir;
  } catch {
    return '';
  }
}

/** A value that is neither on nor off may be meant as an opt-out, so it is off. */
function parseSwitch(value: TomlValue): boolean {
  if (typeof value === 'string') return TRUTHY.has(norm(value));
  return typeof value === 'number' ? value !== 0 : value === true;
}

/**
 * The machine-wide switch, `[telemetry] enabled` in `$CUA_HOME/config.toml`
 * (default `~/.cua/config.toml`), if set; `telemetry = "off"` works too. The file may hold an
 * opt-out, so one that exists but cannot be read or parsed is off, as in the other Cua programs.
 */
export function machineTelemetrySetting(
  env: Env = process.env,
  homeDir?: string
): boolean | undefined {
  const cuaHome = (env.CUA_HOME ?? '').trim();
  const userHome =
    [env.HOME, env.USERPROFILE, homeDir].map((dir) => (dir ?? '').trim()).find(Boolean) ?? '';
  const dir = cuaHome !== '' ? cuaHome : userHome !== '' ? path.join(userHome, '.cua') : '';
  if (dir === '') return undefined;
  let telemetry: TomlValue | undefined;
  try {
    const file = fs.readFileSync(path.join(dir, 'config.toml'));
    telemetry = parseToml(new TextDecoder('utf-8', { fatal: true }).decode(file)).get('telemetry');
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'ENOENT' ? undefined : false;
  }
  const value = telemetry instanceof Map ? telemetry.get('enabled') : telemetry;
  return value === undefined ? undefined : parseSwitch(value);
}

/** The installation id in `file`, if there is one to read. */
function readId(file: string): string | undefined {
  try {
    return fs.readFileSync(file, 'utf-8').trim() || undefined;
  } catch {
    return undefined;
  }
}

/**
 * Write `newId` to `file` and return the id that the file holds. Programs that start together all
 * find no file: the first complete id stays, and the others use it. A file without an id is replaced.
 */
function publishId(file: string, newId: string): string {
  const temp = path.join(path.dirname(file), `.installation_id.${uuidv4()}`);
  try {
    fs.writeFileSync(temp, newId, { flag: 'wx' });
    try {
      fs.linkSync(temp, file);
      return newId;
    } catch {
      // It exists, or the file system has no hard links
      const stored = readId(file);
      if (stored) return stored;
    }
    fs.renameSync(temp, file);
    return newId;
  } finally {
    fs.rmSync(temp, { force: true });
  }
}

/** Minimal surface of the posthog-node client used here (injectable for tests). */
export interface PostHogLike {
  capture(message: {
    distinctId: string;
    event: string;
    properties?: Record<string, unknown>;
    disableGeoip?: boolean;
  }): void;
  flush(): Promise<unknown>;
  shutdown(timeoutMs?: number): Promise<unknown>;
  enable?(): Promise<unknown> | unknown;
  disable?(): Promise<unknown> | unknown;
}

export type PostHogFactory = (
  apiKey: string,
  options: {
    host: string;
    flushAt: number;
    flushInterval: number;
    disableGeoip: boolean;
    fetch: (url: string, init: RequestInit) => Promise<Response>;
  }
) => PostHogLike;

export interface TelemetryClientOptions {
  /** Replace the PostHog client (tests). */
  clientFactory?: PostHogFactory;
  /** Override the environment (tests). Defaults to process.env. */
  env?: Env;
  /** Override the home directory (tests). Defaults to os.homedir(). */
  homeDir?: string;
}

const defaultFactory: PostHogFactory = (apiKey, options) =>
  new PostHog(apiKey, options as PostHogOptions) as unknown as PostHogLike;

/** No prototype, so that a counter can have any name, `constructor` included. */
const emptyCounters = (): Record<string, number> => Object.create(null);

export class PostHogTelemetryClient {
  private config: {
    enabled: boolean;
    sampleRate: number;
    posthog: { apiKey: string; host: string };
  };
  private installationId?: string;
  private initialized = false;
  /** disable() calls that have not finished dropping the pending events. */
  private dropping = 0;
  private startTime: number; // seconds
  private posthogClient?: PostHogLike;
  /** Aborting this stops the requests and retries of the current client. */
  private stopSending = new AbortController();
  /** Aborting this stops the requests in progress, not later ones. */
  private requests = new AbortController();
  /** Clients that shutdown() is still closing. */
  private readonly closing = new Map<AbortController, Promise<void>>();
  private counters = emptyCounters();
  private readonly clientFactory: PostHogFactory;
  private readonly env: Env;
  private readonly homeDir: string;

  private logger = pino({ name: 'core.telemetry' });

  constructor(options: TelemetryClientOptions = {}) {
    const env = options.env ?? process.env;
    this.env = env;
    this.clientFactory = options.clientFactory ?? defaultFactory;
    this.homeDir = options.homeDir ?? findHomeDir();
    this.config = {
      enabled: isTelemetryEnabledFromEnv(env, this.homeDir),
      sampleRate: parseSampleRate(env.CUA_TELEMETRY_SAMPLE_RATE),
      posthog: { apiKey: PUBLIC_POSTHOG_API_KEY, host: PUBLIC_POSTHOG_HOST },
    };
    this.startTime = Date.now() / 1000;

    if (this.config.enabled) {
      this.logger.debug(`Telemetry enabled (sampling at ${this.config.sampleRate}%)`);
      this._initializePosthog();
    } else {
      this.logger.debug('Telemetry disabled');
    }
  }

  /**
   * Get or create a random installation id in ~/.config/cua/installation_id
   * (shared with the Python SDK). Only called while telemetry is enabled.
   * The id is a random UUID, not derived from any personal information.
   */
  private _getOrCreateInstallationId(): string {
    // Without a home the paths below would be relative to the current directory
    if (this.homeDir === '') return uuidv4();

    const idFile = path.join(this.homeDir, '.config', 'cua', 'installation_id');
    const legacyFile = path.join(this.homeDir, '.cua', 'installation_id');

    const stored = readId(idFile) ?? readId(legacyFile);
    if (stored) return stored;

    const newId = uuidv4();
    try {
      fs.mkdirSync(path.dirname(idFile), { recursive: true });
      return publishId(idFile, newId);
    } catch {
      this.logger.debug('Failed to write installation id');
      return newId;
    }
  }

  private _initializePosthog(): boolean {
    if (this.initialized) {
      return true;
    }
    if (!this.config.enabled) {
      return false;
    }

    try {
      if (!this.installationId) {
        this.installationId = this._getOrCreateInstallationId();
      }
      const stopSending = new AbortController();
      this.posthogClient = this.clientFactory(this.config.posthog.apiKey, {
        host: this.config.posthog.host,
        flushAt: 20,
        flushInterval: 30000,
        disableGeoip: true,
        fetch: (url, init) => this._send(url, init, stopSending.signal),
      });
      this.stopSending = stopSending;
      this.initialized = true;
      this.logger.debug('PostHog client initialized');
      return true;
    } catch (error) {
      this.logger.debug(
        `Failed to initialize PostHog client: ${(error as Error)?.name ?? 'Error'}`
      );
      return false;
    }
  }

  /**
   * PostHog holds events for up to 30 seconds and still sends them after an opt-out, so check again
   * when they are sent. It also retries for most of a minute, even after its shutdown() gave up,
   * which keeps the host program running. Answering for the server makes it drop the events.
   */
  private async _send(url: string, init: RequestInit, stopped: AbortSignal): Promise<Response> {
    if (stopped.aborted || !this._maySend()) return new Response('{}');
    const { signal: dropped } = this.requests;
    const signal = AbortSignal.any([stopped, dropped, ...(init.signal ? [init.signal] : [])]);
    try {
      return await fetch(url, { ...init, signal });
    } catch (error) {
      if (stopped.aborted || dropped.aborted) return new Response('{}');
      throw error;
    }
  }

  private _captureEvent(eventName: string, properties?: Record<string, unknown>): void {
    if (!this.posthogClient || !this.installationId) {
      return;
    }

    try {
      const eventProperties = {
        // PostHog keeps a batch it cannot serialize and never sends anything after it, so a
        // property like a BigInt has to fail here, where it costs this event only.
        ...JSON.parse(JSON.stringify(properties ?? {})),
        version: CORE_VERSION,
        platform: process.platform,
        node_version: process.versions.node.split('.')[0],
        is_ci: isCI(this.env),
        $process_person_profile: false,
        $geoip_disable: true,
      };

      this.posthogClient.capture({
        distinctId: this.installationId,
        event: eventName,
        properties: eventProperties,
        disableGeoip: true,
      });
    } catch (error) {
      this.logger.debug(`Failed to capture event: ${(error as Error)?.name ?? 'Error'}`);
    }
  }

  /**
   * Whether events may be recorded now. An opt-out can appear in the environment
   * after construction, for example when the program loads a .env file late.
   */
  private _isActive(): boolean {
    if (this.config.enabled && optedOutByEnv(this.env)) {
      void this.disable();
    }
    return this.config.enabled;
  }

  /**
   * Whether collected events may leave the machine now. Also reads the machine setting, which the
   * user can turn off while the program runs, but only here because that reads a file.
   */
  private _maySend(): boolean {
    if (this.config.enabled && telemetryChoice(this.env, this.homeDir) === false) {
      void this.disable();
    }
    return this.config.enabled && this.dropping === 0;
  }

  increment(counterName: string, value = 1) {
    // One NaN would turn the whole count into NaN, which is sent as null
    if (!this._isActive() || !Number.isFinite(value)) {
      return;
    }
    if (!(counterName in this.counters)) {
      this.counters[counterName] = 0;
    }
    this.counters[counterName] += value;
  }

  recordEvent(eventName: string, properties?: Record<string, unknown>): void {
    if (!this._isActive()) {
      return;
    }

    this.increment(`event:${eventName}`);

    if (Math.random() * 100 >= this.config.sampleRate) {
      return;
    }

    if (this._initializePosthog()) {
      this._captureEvent(eventName, properties);
    }
  }

  /**
   * Hand the counters to PostHog, which queues them until they are sent, and start again at zero.
   * Like recordEvent(), this opens a new client after shutdown().
   */
  private _captureCounters(): void {
    const { counters } = this;
    if (Object.keys(counters).length === 0) return;
    const sampled = this.config.sampleRate > 0;
    if (sampled && !this._initializePosthog()) return;
    this.counters = emptyCounters();
    if (sampled) {
      this._captureEvent('telemetry_counters', {
        counters,
        duration: Date.now() / 1000 - this.startTime,
      });
    }
  }

  /**
   * Flush any pending events to PostHog. Whether they were sent: false when telemetry is or gets
   * turned off, on an error, and after a few seconds, when PostHog goes on in the background.
   */
  async flush(): Promise<boolean> {
    if (!this._isActive()) {
      return false;
    }
    this._captureCounters();
    const client = this.posthogClient;
    if (!client) {
      return false;
    }

    let timer: NodeJS.Timeout | undefined;
    try {
      // PostHog queues an event a few promise callbacks after capture(), and flush() sends only
      // what is queued.
      await setImmediate();
      const sent = await Promise.race([
        client.flush().then(() => true),
        new Promise<boolean>((resolve) => {
          timer = setTimeout(resolve, SEND_TIMEOUT_MS, false);
        }),
      ]);
      return sent && this.config.enabled;
    } catch (error) {
      this.logger.debug(`Failed to flush telemetry: ${(error as Error)?.name ?? 'Error'}`);
      return false;
    } finally {
      clearTimeout(timer);
    }
  }

  /**
   * Enable telemetry collection for this process, including in CI. The user's
   * opt-outs still win: the environment (DO_NOT_TRACK, CUA_TELEMETRY=0, ...)
   * and the machine setting (`cua telemetry off`).
   */
  enable(): void {
    if (telemetryChoice(this.env, this.homeDir) === false) {
      return;
    }
    this.config.enabled = true;
    // disable() also opted the PostHog client out, and it drops events until told otherwise.
    // A disable() still in progress does this when it is done, so that it drops only older events.
    if (this.dropping === 0) void this.posthogClient?.enable?.();
    if (!this.initialized) {
      this._initializePosthog();
    }
  }

  /** Stop collecting, and drop what was collected but not sent yet. */
  async disable(): Promise<void> {
    for (const stopSending of this.closing.keys()) stopSending.abort();
    this.requests.abort();
    this.requests = new AbortController();
    // shutdown() may let go of the client while its events are being dropped
    const client = this.posthogClient;
    this.config.enabled = false;
    this.counters = emptyCounters();
    this.dropping += 1;
    try {
      await client?.disable?.();
      await client?.flush();
    } catch (error) {
      this.logger.debug(`Failed to disable telemetry: ${(error as Error)?.name ?? 'Error'}`);
    } finally {
      this.dropping -= 1;
    }
    if (this.config.enabled && this.dropping === 0) void client?.enable?.();
  }

  get enabled(): boolean {
    return this._isActive();
  }

  /**
   * Send what is pending and close the client. Never throws, and gives up after a few seconds.
   * Also waits for an earlier call that is still sending.
   */
  async shutdown(): Promise<void> {
    if (this._isActive()) {
      this._captureCounters();
    }
    const client = this.posthogClient;
    if (client) {
      this.initialized = false;
      this.posthogClient = undefined;
      const { stopSending } = this;
      this.closing.set(
        stopSending,
        this._close(client, stopSending).finally(() => this.closing.delete(stopSending))
      );
    }
    await Promise.all(this.closing.values());
  }

  private async _close(client: PostHogLike, stopSending: AbortController): Promise<void> {
    try {
      await client.shutdown(SEND_TIMEOUT_MS);
    } catch (error) {
      this.logger.debug(`Failed to shut down telemetry: ${(error as Error)?.name ?? 'Error'}`);
    } finally {
      stopSending.abort();
    }
  }
}
