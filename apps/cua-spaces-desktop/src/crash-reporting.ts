// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Crash reporting, the pure half (CUA-2343): the consent rule, the release
// and environment names, the Rust side's environment and the privacy scrub.
// No Electron and no Sentry here, so it all runs under test; the SDK is wired
// in crash-reporting-main.ts.
//
// Reports are allowed only when the "Share usage data" switch is on and its
// first-run notice was shown: the decision `cua-telemetry` makes
// (libs/cua/crates/cua-telemetry/src/config.rs, notice.rs). The app starts
// Sentry before the native library loads, so the switch is read here from the
// same places instead of through `telemetryStatus()`.
import { readFileSync } from "node:fs";
import * as path from "node:path";
import { parse as parseToml } from "smol-toml";

/** `config/spaces-crash-reporting.json`, as bundled at build time. */
export interface CrashConfig {
  dsn: string;
}

/** The DSN from the config file's text; empty (reporting off) when it is missing or malformed. */
export function parseCrashConfig(text: string | null | undefined): CrashConfig {
  try {
    const dsn = (JSON.parse(text ?? "") as { dsn?: unknown }).dsn;
    return { dsn: typeof dsn === "string" ? dsn.trim() : "" };
  } catch {
    return { dsn: "" };
  }
}

/* ---- Names ------------------------------------------------------------------------ */

/** `cua-spaces-desktop@<version>`, the string the update feed carries. */
export const releaseFor = (version: string): string => `cua-spaces-desktop@${version}`;

export type CrashEnvironment = "stable" | "beta" | "local";

/** The channel: an unpackaged build is `local`, a version with a `-` suffix `beta`, anything else `stable`. */
export function environmentFor(version: string, packaged: boolean): CrashEnvironment {
  if (!packaged) return "local";
  return version.includes("-") ? "beta" : "stable";
}

/** What the Rust core and daemon read (`cua-crash`), set before either starts. */
export function crashEnv(o: { dsn: string; release: string; environment: string }): Record<string, string> {
  return {
    CUA_CRASH_DSN: o.dsn,
    CUA_CRASH_RELEASE: o.release,
    CUA_CRASH_ENVIRONMENT: o.environment,
    CUA_CRASH_SHELL: "electron",
  };
}

/* ---- Consent ---------------------------------------------------------------------- */

type Env = Readonly<Record<string, string | undefined>>;

/** `0/false/no/off/disable(d)` is false, `1/true/yes/on/enable(d)` true (config.rs `parse_bool`). */
export function parseBool(value: string): boolean | null {
  switch (value.trim().toLowerCase()) {
    case "0":
    case "false":
    case "no":
    case "off":
    case "disable":
    case "disabled":
      return false;
    case "1":
    case "true":
    case "yes":
    case "on":
    case "enable":
    case "enabled":
      return true;
    default:
      return null;
  }
}

const isTable = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value) && !(value instanceof Date);

/**
 * `[telemetry] enabled` of a config.toml (`telemetry = "off"` works too), or
 * null when it is not set (config.rs `config_value`). The file may hold an
 * opt-out, so doubt means off: text that is not TOML, or a value that is
 * neither on nor off, is false.
 */
export function configTelemetryEnabled(toml: string): boolean | null {
  let config: Record<string, unknown>;
  try {
    config = parseToml(toml, { integersAsBigInt: true });
  } catch {
    return false;
  }
  if (!Object.hasOwn(config, "telemetry")) return null;
  let value = config.telemetry;
  if (isTable(value)) {
    if (!Object.hasOwn(value, "enabled")) return null;
    value = value.enabled;
  }
  if (typeof value === "boolean") return value;
  if (typeof value === "bigint") return value !== 0n;
  return typeof value === "string" ? (parseBool(value) ?? false) : false;
}

/** The file's text, or null when there is none; throws when it cannot be read or is not UTF-8. */
export function readIfPresent(file: string): string | null {
  let bytes: Uint8Array;
  try {
    bytes = readFileSync(file);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
    throw error;
  }
  return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
}

const CI_VARIABLES = [
  "CI",
  "CONTINUOUS_INTEGRATION",
  "GITHUB_ACTIONS",
  "GITLAB_CI",
  "JENKINS_URL",
  "CIRCLECI",
  "BUILDKITE",
  "TF_BUILD",
  "TEAMCITY_VERSION",
  "TRAVIS",
  "APPVEYOR",
  "BITBUCKET_BUILD_NUMBER",
  "CODEBUILD_BUILD_ID",
  "DRONE",
  "HUDSON_URL",
];

/** What the consent check reads from the machine. */
export interface ConsentSource {
  env: Env;
  /** The file's text, or null when it is missing; throws when it cannot be read. */
  read(file: string): string | null;
  exists(file: string): boolean;
  /** The user's home directory. */
  home: string;
}

export interface Consent {
  allowed: boolean;
  /** The first rule that decided, for logs and tests. */
  reason: "do_not_track" | "env" | "legacy_env" | "config" | "ci" | "default" | "notice_pending";
}

/** `$CUA_HOME`, else `~/.cua` (config.rs `cua_home`). */
export function cuaHome(s: Pick<ConsentSource, "env" | "home">): string {
  const set = s.env.CUA_HOME?.trim();
  return set ? set : path.join(s.env.HOME?.trim() || s.env.USERPROFILE?.trim() || s.home, ".cua");
}

/** Whether a legacy switch, which only turns usage data off, is set to anything but its harmless value. */
const setToOtherThan = (value: string | undefined, harmless: boolean): boolean => !!value?.trim() && parseBool(value) !== harmless;

/**
 * Whether crash reports may be sent now: the telemetry decision
 * (`DO_NOT_TRACK`, `CUA_TELEMETRY`, the legacy switches, config.toml, a CI
 * environment, on by default) says on, and the first-run notice marker
 * exists. Cheap enough to run for every event.
 */
export function crashConsent(s: ConsentSource): Consent {
  const { env } = s;
  const no = (reason: Consent["reason"]): Consent => ({ allowed: false, reason });
  const dnt = env.DO_NOT_TRACK?.trim();
  if (dnt && dnt !== "0" && dnt.toLowerCase() !== "false") return no("do_not_track");
  let enabled: boolean;
  let reason: Consent["reason"];
  if (env.CUA_TELEMETRY?.trim()) {
    // Somebody set the switch: a word it does not know is not a yes.
    enabled = parseBool(env.CUA_TELEMETRY) ?? false;
    reason = "env";
  } else if (setToOtherThan(env.CUA_TELEMETRY_ENABLED, true) || setToOtherThan(env.CUA_TELEMETRY_DISABLED, false)) {
    return no("legacy_env");
  } else {
    const home = cuaHome(s);
    let fromConfig: boolean | null = null;
    try {
      const text = s.read(path.join(home, "config.toml"));
      fromConfig = text === null ? null : configTelemetryEnabled(text);
    } catch {
      // It may hold an opt-out.
      fromConfig = false;
    }
    const ci = CI_VARIABLES.some((v) => {
      const x = env[v]?.trim();
      return !!x && x.toLowerCase() !== "false" && x !== "0";
    });
    enabled = fromConfig ?? !ci;
    reason = fromConfig !== null ? "config" : ci ? "ci" : "default";
  }
  if (!enabled) return no(reason);
  let shown = false;
  try {
    shown = s.exists(path.join(cuaHome(s), "telemetry", "notice_shown"));
  } catch {
    shown = false;
  }
  return shown ? { allowed: true, reason } : no("notice_pending");
}

/* ---- Runtime switch ----------------------------------------------------------------- */

const watchers = new Set<() => void>();

/** `listener` runs whenever the usage-data switch may have changed (the Sentry wiring closes the SDK then). */
export function onConsentMayHaveChanged(listener: () => void): () => void {
  watchers.add(listener);
  return () => watchers.delete(listener);
}

/** The bridge calls this after the page changes the switch. */
export function consentMayHaveChanged(): void {
  for (const w of [...watchers]) {
    try {
      w();
    } catch {
      // Reporting never breaks Settings.
    }
  }
}

/* ---- Privacy ------------------------------------------------------------------------ */

const EMAIL = /[A-Za-z0-9._%+'-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+/g;
const HOME_UNIX = /(?:\/Users|\/home)\/[^/\\\s"'`:;,)\]}]+/g;
const HOME_WIN = /(?<![A-Za-z])[A-Za-z]:[\\/]+Users[\\/]+[^\\/"'`:;,)\]}]+/gi;

const REDACTED = "[redacted]";
const JWT = /\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]*/g;
const BEARER = /\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}/gi;
const AWS_KEY_ID = /\b(?:AKIA|ASIA|AGPA|AIDA|AROA|ANPA|ANVA|AIPA|ABIA|ACCA)[A-Z0-9]{16}\b/g;
const KEYED_SECRET = /\b([a-z0-9_.-]*(?:token|key|secret)[a-z0-9_-]*["']?\s*[=:]\s*["']?)[A-Za-z0-9+/_~.=-]{16,}/gi;
const KEYED_PASSWORD = /\b([a-z0-9_.-]*(?:password|passwd)[a-z0-9_-]*["']?\s*[=:]\s*["']?)[^\s"'&,;)}\]]{8,}/gi;

/** JWTs, `Bearer` credentials, AWS key ids and long secrets after token=, key=, secret=, password= become `[redacted]`. */
export function scrubSecrets(value: string): string {
  return value
    .replace(JWT, REDACTED)
    .replace(BEARER, `$1${REDACTED}`)
    .replace(AWS_KEY_ID, REDACTED)
    .replace(KEYED_SECRET, `$1${REDACTED}`)
    .replace(KEYED_PASSWORD, `$1${REDACTED}`);
}

const escapeRegExp = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** Home folders (`/Users/x`, `/home/x`, `C:\Users\x`, the real $HOME) become `~`, emails `[email]`, tokens `[redacted]`. */
export function scrubString(value: string, home?: string): string {
  let out = scrubSecrets(value).replace(HOME_WIN, "~");
  for (const h of new Set([home, home?.replace(/\\/g, "/")])) {
    // With the rest of that folder's name: another person's can start the same.
    if (h && h.length > 1) out = out.replace(new RegExp(`${escapeRegExp(h.replace(/[\\/]+$/, ""))}[^/\\\\\\s"'\`:;,)\\]}]*`, "gi"), "~");
  }
  return out.replace(HOME_UNIX, "~").replace(EMAIL, "[email]");
}

/** A URL without its query string and fragment. */
export function stripUrl(url: string): string {
  return url.replace(/[?#].*$/, "");
}

/** Strings that name no one: values that are URLs lose their query and fragment, and what is nested too deep to follow goes. */
function scrubDeep(value: unknown, home: string | undefined, depth = 0): unknown {
  if (typeof value === "string") {
    const s = /^[a-z][a-z0-9+.-]*:\/\//i.test(value) ? stripUrl(value) : value;
    return scrubString(s, home);
  }
  if (value === null || typeof value !== "object") return value;
  if (depth > 12) return REDACTED;
  if (Array.isArray(value)) return value.map((v) => scrubDeep(v, home, depth + 1));
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(value)) out[k] = scrubDeep(v, home, depth + 1);
  return out;
}

/** The codes of a closed stdout or stderr: a stream whose far end is gone. */
const STDIO_CODE = /\b(EPIPE|EBADF|EIO|EAGAIN|ENOTCONN|ERR_STREAM_DESTROYED|ERR_STREAM_WRITE_AFTER_END)\b/;

function frameText(frame: Record<string, unknown>): string {
  return ["function", "filename", "abs_path", "module"].map((k) => (typeof frame[k] === "string" ? (frame[k] as string) : "")).join(" ");
}

/**
 * Whether the event is a write to a closed stdout or stderr (CUA-SPACES-DESKTOP-N/P/Q/T/V/W/X):
 * the stack runs from a `console.*` call through Node's stream write into the
 * socket or file write, or it names an EPIPE-class code with the stream frames.
 * Exactly that class: an error that merely logged, or merely mentions a code,
 * is a real error and is kept.
 */
export function isStdioWriteEvent(event: ScrubbableEvent): boolean {
  for (const v of event.exception?.values ?? []) {
    const frames = (v.stacktrace?.frames ?? []).map(frameText);
    const inConsole = frames.some((f) => /(^|\s)console\.(log|info|warn|error|debug|trace)\b|internal\/console\/|\[kWriteToConsole\]/.test(f));
    const inStreamWrite = frames.some((f) =>
      /Writable\.write|Socket\._write|SyncWriteStream\._write|internal\/streams\/writable|internal\/net|stream_base_commons|internal\/fs\/sync_write_stream/.test(
        f,
      ),
    );
    if (!inStreamWrite) continue;
    if (inConsole || STDIO_CODE.test(`${v.type ?? ""} ${v.value ?? ""}`)) return true;
  }
  return false;
}

/** The parts of a Sentry event the scrub touches (the SDK's own types are wider). */
export interface ScrubbableEvent {
  message?: string;
  logentry?: unknown;
  exception?: { values?: { type?: string; value?: string; module?: string; mechanism?: unknown; stacktrace?: { frames?: Record<string, unknown>[] } }[] };
  [key: string]: unknown;
}

/**
 * The event as it may leave the machine. Exception values (messages), the
 * message and log entry are cleared whatever they hold: they can carry Space
 * names, file names and emails. Type, module and stack frames stay, with
 * paths scrubbed. Everything else is scrubbed or dropped: user, breadcrumbs,
 * attachments, request data beyond a query-free URL, server name, device
 * name, app name. Returns a new object.
 */
export function scrubEvent<T extends ScrubbableEvent>(event: T, home?: string): T {
  const e: ScrubbableEvent = { ...event };
  delete e.user;
  delete e.breadcrumbs;
  delete e.logentry;
  delete e.message;
  delete e.server_name;
  delete e.attachments;
  delete e.threads;
  e.server_name = "";
  if (e.exception?.values) {
    e.exception = {
      ...e.exception,
      values: e.exception.values.map((v) => ({
        ...v,
        ...(typeof v.type === "string" ? { type: scrubString(v.type, home) } : {}),
        ...(typeof v.module === "string" ? { module: scrubString(v.module, home) } : {}),
        ...(v.mechanism ? { mechanism: scrubDeep(v.mechanism, home) } : {}),
        value: "",
        ...(v.stacktrace?.frames ? { stacktrace: { ...v.stacktrace, frames: v.stacktrace.frames.map((f) => scrubFrame(f, home)) } } : {}),
      })),
    };
  }
  if (e.request && typeof e.request === "object") {
    const url = (e.request as { url?: unknown }).url;
    e.request = typeof url === "string" ? { url: scrubString(stripUrl(url), home) } : {};
  }
  for (const key of ["tags", "extra", "contexts", "debug_meta", "modules", "sdk", "fingerprint", "transaction", "culprit"]) {
    if (e[key] !== undefined) e[key] = scrubDeep(e[key], home);
  }
  const contexts = e.contexts as Record<string, Record<string, unknown>> | undefined;
  if (contexts) {
    if (contexts.app) delete contexts.app.app_name;
    if (contexts.device) {
      delete contexts.device.name;
      delete contexts.device.hostname;
    }
    delete contexts.culture;
    delete contexts.cloud_resource;
  }
  return e as T;
}

function scrubFrame(frame: Record<string, unknown>, home: string | undefined): Record<string, unknown> {
  const out: Record<string, unknown> = { ...frame };
  for (const k of ["filename", "abs_path"]) {
    if (typeof out[k] === "string") out[k] = scrubString(stripUrl(out[k] as string), home);
  }
  for (const k of ["module", "function"]) {
    if (typeof out[k] === "string") out[k] = scrubString(out[k] as string, home);
  }
  // Source lines and local variables are content, not code location.
  for (const k of ["context_line", "pre_context", "post_context", "vars"]) delete out[k];
  return out;
}

/* ---- What the page is told ------------------------------------------------------------ */

/** The settings this process started crash reporting with (null: not configured or not started). */
export interface CrashSettings {
  dsn: string;
  release: string;
  environment: CrashEnvironment;
  /** CUA_CRASH_TEST=ui, honoured on a local build only. */
  uiTest: boolean;
}

let settings: CrashSettings | null = null;

export function setCrashSettings(next: CrashSettings | null): void {
  settings = next;
}

/** The answer to the page's `crashReporting.config`: `allowed` follows the switch as it is now. */
export function crashReportingAnswer(switchOn: boolean): {
  allowed: boolean;
  dsn: string;
  release: string;
  environment: string;
  shell: "electron";
  crashTest?: "ui";
} {
  if (!settings || !settings.dsn) return { allowed: false, dsn: "", release: "", environment: "", shell: "electron" };
  return {
    allowed: switchOn,
    dsn: settings.dsn,
    release: settings.release,
    environment: settings.environment,
    shell: "electron",
    ...(settings.uiTest && settings.environment === "local" ? { crashTest: "ui" as const } : {}),
  };
}

/** The forced crash a local build runs on request (CUA_CRASH_TEST); anything else, or any other channel, is none. */
export function crashTestKind(value: string | undefined, environment: string): "main-js" | "main-native" | "ui" | null {
  if (environment !== "local") return null;
  return value === "main-js" || value === "main-native" || value === "ui" ? value : null;
}
