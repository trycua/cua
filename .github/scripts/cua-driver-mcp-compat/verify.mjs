import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const EXPECTED = JSON.parse(
  readFileSync(join(HERE, "expected-tools.json"), "utf8"),
);
const DRIVER = process.env.CUA_DRIVER_BINARY
  ? resolve(process.env.CUA_DRIVER_BINARY)
  : null;
const EXPECTED_VERSION = process.env.CUA_DRIVER_EXPECTED_VERSION;
const EXPECTED_TOOLS = sorted([
  ...EXPECTED.baseTools,
  ...(EXPECTED.platformTools[process.platform] ?? []),
]);
const EXPECTED_OUTPUT_SCHEMA_COUNT =
  EXPECTED.outputSchemaCountByPlatform[process.platform];
// The registry itself, and the default packed surface over the same registry.
const SURFACES = [
  {
    label: "legacy",
    args: ["mcp", "--direct", "--legacy-mcp"],
    tools: EXPECTED_TOOLS,
    outputSchemas: EXPECTED_OUTPUT_SCHEMA_COUNT,
  },
  {
    label: "packed",
    args: ["mcp", "--direct"],
    tools: sorted(EXPECTED.packedTools),
    outputSchemas: 0,
  },
];
export const PROBE_ENV = {
  ...process.env,
  CUA_DRIVER_PERMISSION_MODE: "unrestricted",
  CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS: "1",
  CUA_DRIVER_RS_TELEMETRY_ENABLED: "false",
  CUA_DRIVER_RS_UPDATE_CHECK: "false",
  CUA_TELEMETRY: "0",
  DO_NOT_TRACK: "1",
  CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
  DISABLE_AUTOUPDATER: "1",
  NO_COLOR: "1",
};
export const CODEX_MCP_STARTUP_TIMEOUT_SEC = 45;
export const CODEX_PROBE_TIMEOUT_MS = 120_000;
const RAW_PROBE_TIMEOUT_MS = 30_000;
const CHILD_EXIT_GRACE_MS = 5_000;
const CHILD_EXIT_FORCE_MS = 5_000;
export const CODEX_STDERR_MAX_CHARS = 64 * 1024;
const RAW_STDERR_MAX_CHARS = 16 * 1024;
const CODEX_MAX_NOTIFICATIONS = 200;
export const CODEX_RUST_LOG = "codex_mcp=info,codex_rmcp_client=info";
export const CODEX_FORWARDED_ENV_KEYS = [
  "CUA_DRIVER_PERMISSION_MODE",
  "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS",
  "CUA_DRIVER_RS_TELEMETRY_ENABLED",
  "CUA_DRIVER_RS_UPDATE_CHECK",
  "CUA_TELEMETRY",
  "DO_NOT_TRACK",
  "CI",
  "NO_COLOR",
];
const CODEX_TARGET_TRIPLES = {
  "linux-x64": "x86_64-unknown-linux-musl",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "darwin-x64": "x86_64-apple-darwin",
  "darwin-arm64": "aarch64-apple-darwin",
  "win32-x64": "x86_64-pc-windows-msvc",
  "win32-arm64": "aarch64-pc-windows-msvc",
};

export function resolveCodexCommand({
  baseDir = HERE,
  platform = process.platform,
  arch = process.arch,
  execPath = process.execPath,
  pathExists = existsSync,
} = {}) {
  const triple = CODEX_TARGET_TRIPLES[`${platform}-${arch}`];
  const executable = platform === "win32" ? "codex.exe" : "codex";
  if (triple) {
    const nativeBinary = join(
      baseDir,
      "node_modules",
      "@openai",
      `codex-${platform}-${arch}`,
      "vendor",
      triple,
      "bin",
      executable,
    );
    if (pathExists(nativeBinary)) {
      return { command: nativeBinary, baseArgs: [], direct: true };
    }
  }
  const launcher = join(
    baseDir,
    "node_modules",
    "@openai",
    "codex",
    "bin",
    "codex.js",
  );
  return { command: execPath, baseArgs: [launcher], direct: false };
}

export function escapeTomlString(value) {
  const text = String(value);
  let out = '"';
  for (const ch of text) {
    const code = ch.codePointAt(0);
    assert(
      !(code >= 0xd800 && code <= 0xdfff),
      "TOML strings cannot contain lone UTF-16 surrogates",
    );
    if (ch === "\\") {
      out += "\\\\";
    } else if (ch === '"') {
      out += '\\"';
    } else if (code === 0x08) {
      out += "\\b";
    } else if (code === 0x09) {
      out += "\\t";
    } else if (code === 0x0a) {
      out += "\\n";
    } else if (code === 0x0c) {
      out += "\\f";
    } else if (code === 0x0d) {
      out += "\\r";
    } else if (code < 0x20 || code === 0x7f) {
      out += `\\u${code.toString(16).padStart(4, "0")}`;
    } else {
      out += ch;
    }
  }
  out += '"';
  return out;
}

export function renderCodexConfigToml({
  command,
  args,
  env = {},
  startupTimeoutSec = CODEX_MCP_STARTUP_TIMEOUT_SEC,
}) {
  assert(
    typeof command === "string" && command.length > 0,
    "command must be a non-empty string",
  );
  assert(
    Array.isArray(args) && args.every((arg) => typeof arg === "string"),
    "args must be an array of strings",
  );
  assert(
    Number.isInteger(startupTimeoutSec) && startupTimeoutSec > 0,
    "startupTimeoutSec must be a positive integer",
  );
  const lines = [
    "[mcp_servers.cua_driver]",
    `command = ${escapeTomlString(command)}`,
    `args = [${args.map((arg) => escapeTomlString(arg)).join(", ")}]`,
    `startup_timeout_sec = ${startupTimeoutSec}`,
    "",
    "[mcp_servers.cua_driver.env]",
  ];
  for (const key of CODEX_FORWARDED_ENV_KEYS) {
    if (env[key] !== undefined) {
      lines.push(`${key} = ${escapeTomlString(env[key])}`);
    }
  }
  return `${lines.join("\n")}\n`;
}

export function formatCodexFailure({
  reason,
  surfaceLabel,
  elapsedMs,
  server = null,
  notifications = [],
  droppedNotifications = 0,
  stderr = "",
}) {
  const notificationHeader =
    droppedNotifications > 0
      ? `notifications (${notifications.length} shown, ${droppedNotifications} earlier dropped):`
      : `notifications (${notifications.length}):`;
  return [
    reason,
    `surface: ${surfaceLabel}`,
    `elapsedMs: ${elapsedMs}`,
    `server:\n${JSON.stringify(server ?? null, null, 2)}`,
    `${notificationHeader}\n${JSON.stringify(notifications, null, 2)}`,
    `stderr (tail, ${stderr.length} chars):\n${stderr || "<empty>"}`,
  ].join("\n\n");
}

function hasExited(child) {
  return child.exitCode !== null || child.signalCode !== null;
}

export async function terminateChild(
  child,
  { graceMs = CHILD_EXIT_GRACE_MS, forceMs = CHILD_EXIT_FORCE_MS } = {},
) {
  if (!child || hasExited(child) || child.pid === undefined) {
    return;
  }
  const waitForExit = (timeoutMs) =>
    new Promise((resolveExit) => {
      if (hasExited(child)) {
        resolveExit(true);
        return;
      }
      const onDone = () => {
        clearTimeout(timer);
        child.off("exit", onDone);
        child.off("error", onDone);
        resolveExit(true);
      };
      const timer = setTimeout(() => {
        child.off("exit", onDone);
        child.off("error", onDone);
        resolveExit(false);
      }, timeoutMs);
      child.once("exit", onDone);
      child.once("error", onDone);
    });

  const graceWait = waitForExit(graceMs);
  if (child.stdin && !child.stdin.destroyed && !child.stdin.writableEnded) {
    child.stdin.on?.("error", () => {});
    try {
      child.stdin.end();
    } catch {
      // Ignore already-closed stdin handles during teardown.
    }
  }
  if ((await graceWait) || hasExited(child)) {
    return;
  }

  const killWait = waitForExit(forceMs);
  try {
    child.kill();
  } catch {
    // Process may have exited between the check and kill().
  }
  if ((await killWait) || hasExited(child)) {
    return;
  }

  const forceWait = waitForExit(Math.min(forceMs, 2_000));
  try {
    child.kill("SIGKILL");
  } catch {
    // Ignore if already gone or unsupported.
  }
  await forceWait;
}

export async function runJsonRpcHandshake({
  child,
  label,
  timeoutMs,
  initializeRequest,
  initializedNotification,
  followUpRequest,
  maxStderrChars = CODEX_STDERR_MAX_CHARS,
  maxNotifications = CODEX_MAX_NOTIFICATIONS,
  exitDrainMs = 250,
  now = Date.now,
}) {
  const startedAt = now();
  const stdout = createInterface({ input: child.stdout });
  const notifications = [];
  let droppedNotifications = 0;
  let stderr = "";
  let stage = initializeRequest.method;
  let expectedId = initializeRequest.id;
  let initResponse = null;
  let settled = false;
  let exitDrainTimer = null;

  const snapshot = () => ({
    stage,
    elapsedMs: Math.max(0, now() - startedAt),
    notifications: [...notifications],
    droppedNotifications,
    stderr,
  });

  const makeError = (message, cause) => {
    const error = cause ? new Error(message, { cause }) : new Error(message);
    error.diagnostics = snapshot();
    return error;
  };

  const onStderr = (chunk) => {
    stderr = `${stderr}${chunk}`.slice(-maxStderrChars);
  };

  if (child.stderr) {
    child.stderr.on("data", onStderr);
  }

  try {
    return await new Promise((resolveHandshake, rejectHandshake) => {
      const cleanup = () => {
        clearTimeout(timeout);
        if (exitDrainTimer !== null) {
          clearTimeout(exitDrainTimer);
          exitDrainTimer = null;
        }
        stdout.off("line", onLine);
        child.off("error", onError);
        child.off("exit", onExit);
        child.off("close", onClose);
        if (child.stdin) {
          child.stdin.off("error", onStdinError);
        }
      };

      const finishResolve = (value) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolveHandshake(value);
      };

      const finishReject = (error) => {
        if (settled) return;
        settled = true;
        cleanup();
        rejectHandshake(error);
      };

      const scheduleOrReject = (message, cause, replace = false) => {
        if (settled) return;
        if (exitDrainTimer !== null) {
          if (!replace) return;
          clearTimeout(exitDrainTimer);
          exitDrainTimer = null;
        }
        exitDrainTimer = setTimeout(() => {
          finishReject(makeError(message, cause));
        }, exitDrainMs);
      };

      const handleWriteError = (err) => {
        if (settled) return;
        const message = `${label} stdin write failed during ${stage}: ${err.message}`;
        if (err?.code === "EPIPE") {
          scheduleOrReject(message, err);
          return;
        }
        finishReject(makeError(message, err));
      };

      const writeLine = (message) => {
        if (settled) return;
        try {
          child.stdin.write(`${JSON.stringify(message)}\n`, (err) => {
            if (err) {
              handleWriteError(err);
            }
          });
        } catch (err) {
          handleWriteError(err);
        }
      };

      const onStdinError = (err) => {
        handleWriteError(err);
      };

      const onError = (err) => {
        finishReject(
          makeError(
            `${label} process error during ${stage}: ${err.message}`,
            err,
          ),
        );
      };

      const formatExit = (code, signal) =>
        signal !== null && signal !== undefined
          ? `${label} exited on signal ${signal} during ${stage} after ${Math.max(0, now() - startedAt)}ms`
          : `${label} exited with code ${code} during ${stage} after ${Math.max(0, now() - startedAt)}ms`;

      const onClose = (code, signal) => {
        finishReject(makeError(formatExit(code, signal)));
      };

      const onExit = (code, signal) => {
        // Give stderr a short drain window when close has not fired yet.
        scheduleOrReject(formatExit(code, signal), undefined, true);
      };

      const onLine = (line) => {
        if (settled) return;
        let message;
        try {
          message = JSON.parse(line);
        } catch {
          return;
        }
        if (!message || typeof message !== "object" || Array.isArray(message)) {
          return;
        }
        if (message.id !== expectedId) {
          if (notifications.length >= maxNotifications) {
            notifications.shift();
            droppedNotifications += 1;
          }
          notifications.push(message);
          return;
        }
        if (expectedId === initializeRequest.id) {
          initResponse = message;
          if (message.error) {
            finishReject(
              makeError(
                `${label} ${initializeRequest.method} failed: ${JSON.stringify(message.error)}`,
              ),
            );
            return;
          }
          stage = followUpRequest.method;
          expectedId = followUpRequest.id;
          writeLine(initializedNotification);
          writeLine(followUpRequest);
          return;
        }
        finishResolve({
          initResponse,
          response: message,
          ...snapshot(),
        });
      };

      const timeout = setTimeout(() => {
        finishReject(
          makeError(
            `${label} ${stage} timed out after ${Math.max(0, now() - startedAt)}ms`,
          ),
        );
      }, timeoutMs);

      stdout.on("line", onLine);
      child.on("error", onError);
      child.on("exit", onExit);
      child.on("close", onClose);
      if (child.stdin) {
        child.stdin.on("error", onStdinError);
      }

      writeLine(initializeRequest);
    });
  } finally {
    if (child.stderr) {
      child.stderr.off("data", onStderr);
    }
    stdout.close();
  }
}

function claudeBinary() {
  const platform = process.platform === "darwin" ? "darwin" : process.platform;
  const arch = process.arch === "x64" ? "x64" : process.arch;
  const executable = process.platform === "win32" ? "claude.exe" : "claude";
  return join(
    HERE,
    "node_modules",
    "@anthropic-ai",
    `claude-code-${platform}-${arch}`,
    executable,
  );
}

const CLAUDE = claudeBinary();

function sorted(values) {
  return [...values].sort();
}

function assertExactTools(label, tools, surface) {
  const names = sorted(tools.map((tool) => tool.name));
  assert.deepEqual(
    names,
    surface.tools,
    `${label} did not load the exact expected ${surface.label} Cua Driver tool roster`,
  );
}

function assertWireSchemas(label, tools, surface) {
  let outputSchemaCount = 0;
  for (const tool of tools) {
    assert.equal(
      tool.inputSchema?.type,
      "object",
      `${label}: ${tool.name} inputSchema must have an object root`,
    );
    if (tool.outputSchema !== undefined) {
      outputSchemaCount += 1;
      assert.equal(
        tool.outputSchema?.type,
        "object",
        `${label}: ${tool.name} outputSchema must have an object root`,
      );
    }
  }
  assert.equal(
    outputSchemaCount,
    surface.outputSchemas,
    `${label}: outputSchema coverage changed without updating the compatibility manifest`,
  );
}

function run(command, args, options = {}) {
  const result = spawnSync(command, args, {
    encoding: "utf8",
    env: PROBE_ENV,
    maxBuffer: 32 * 1024 * 1024,
    timeout: 60_000,
    ...options,
  });
  if (result.error) {
    throw result.error;
  }
  assert.equal(
    result.status,
    0,
    `${command} ${args.join(" ")} failed\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`,
  );
  return result;
}

async function rawPackagedProbe(surface) {
  const child = spawn(DRIVER, surface.args, {
    env: PROBE_ENV,
    stdio: ["pipe", "pipe", "pipe"],
  });

  try {
    const { response, stderr } = await runJsonRpcHandshake({
      child,
      label: "raw MCP",
      timeoutMs: RAW_PROBE_TIMEOUT_MS,
      maxStderrChars: RAW_STDERR_MAX_CHARS,
      initializeRequest: {
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {
          protocolVersion: "2025-11-25",
          capabilities: {},
          clientInfo: { name: "cua-release-probe", version: "1.0.0" },
        },
      },
      initializedNotification: {
        jsonrpc: "2.0",
        method: "notifications/initialized",
      },
      followUpRequest: {
        jsonrpc: "2.0",
        id: 2,
        method: "tools/list",
        params: {},
      },
    });
    assert(
      !response.error,
      `raw MCP tools/list failed: ${JSON.stringify(response.error)}\nstderr:\n${stderr}`,
    );
    const tools = response.result?.tools;
    assert(Array.isArray(tools), "raw MCP tools/list did not return result.tools");
    assertExactTools("raw packaged candidate", tools, surface);
    assertWireSchemas("raw packaged candidate", tools, surface);
    console.log(`raw packaged candidate (${surface.label}): ${tools.length} tools loaded`);
  } catch (error) {
    const stderr = error?.diagnostics?.stderr;
    if (typeof stderr === "string") {
      throw new Error(`${error.message}\nstderr:\n${stderr}`, { cause: error });
    }
    throw error;
  } finally {
    await terminateChild(child);
  }
}

async function officialSdkProbe(surface) {
  const [{ Client }, { StdioClientTransport }] = await Promise.all([
    import("@modelcontextprotocol/sdk/client/index.js"),
    import("@modelcontextprotocol/sdk/client/stdio.js"),
  ]);
  const transport = new StdioClientTransport({
    command: DRIVER,
    args: surface.args,
    env: PROBE_ENV,
    stderr: "pipe",
  });
  const client = new Client(
    { name: "cua-release-sdk-probe", version: "1.0.0" },
    { capabilities: {} },
  );
  try {
    await client.connect(transport);
    assert.equal(client.getServerVersion()?.name, EXPECTED.serverName);
    assert.equal(client.getServerVersion()?.version, EXPECTED_VERSION);
    const result = await client.listTools();
    assertExactTools("official TypeScript MCP SDK", result.tools, surface);
    assertWireSchemas("official TypeScript MCP SDK", result.tools, surface);
    console.log(
      `official TypeScript MCP SDK (${surface.label}): ${result.tools.length} tools loaded`,
    );
  } finally {
    await client.close();
  }
}

async function claudeCodeProbe(surface) {
  const configDir = await mkdtemp(join(tmpdir(), "cua-claude-mcp-"));
  const debugFile = join(configDir, "mcp-debug.log");
  const env = { ...PROBE_ENV, CLAUDE_CONFIG_DIR: configDir };
  const version = run(CLAUDE, ["--version"], { env });
  const pinned = JSON.parse(readFileSync(join(HERE, "package.json"), "utf8")).dependencies[
    "@anthropic-ai/claude-code"
  ];
  assert.equal(version.stdout.trim().split(" ")[0], pinned);

  run(
    CLAUDE,
    [
      "mcp",
      "add",
      "--scope",
      "user",
      "cua-driver",
      "--",
      DRIVER,
      ...surface.args,
    ],
    { env },
  );
  const health = run(
    CLAUDE,
    ["--bare", "--debug-file", debugFile, "mcp", "get", "cua-driver"],
    { env },
  );
  assert.match(health.stdout, /Status:\s+.*Connected/);
  const debug = readFileSync(debugFile, "utf8");
  assert.match(debug, /"hasTools":true/);
  assert.match(
    debug,
    new RegExp(`"name":"${EXPECTED.serverName}","version":"${EXPECTED_VERSION.replaceAll(".", "\\.")}"`),
  );
  console.log(
    `Claude Code ${pinned} (${surface.label}): connected and accepted the complete tool schema set`,
  );
}

async function codexProbe(surface) {
  const codexHome = await mkdtemp(join(tmpdir(), "cua-codex-mcp-"));
  const baseEnv = { ...PROBE_ENV, CODEX_HOME: codexHome };
  const codex = resolveCodexCommand();
  const version = run(codex.command, [...codex.baseArgs, "--version"], {
    env: baseEnv,
  });
  assert.match(
    version.stdout,
    /0\.146\.1/,
    `Codex version mismatch (${surface.label}): ${version.stdout.trim()}`,
  );

  await writeFile(
    join(codexHome, "config.toml"),
    renderCodexConfigToml({
      command: DRIVER,
      args: surface.args,
      env: baseEnv,
      startupTimeoutSec: CODEX_MCP_STARTUP_TIMEOUT_SEC,
    }),
    "utf8",
  );

  const env = { ...baseEnv, RUST_LOG: CODEX_RUST_LOG };
  const child = spawn(
    codex.command,
    [...codex.baseArgs, "app-server", "--listen", "stdio://"],
    { cwd: codexHome, env, stdio: ["pipe", "pipe", "pipe"] },
  );

  const startedAt = Date.now();
  let server = null;
  let handshakeState = {
    notifications: [],
    droppedNotifications: 0,
    stderr: "",
  };

  try {
    const result = await runJsonRpcHandshake({
      child,
      label: "Codex app-server",
      timeoutMs: CODEX_PROBE_TIMEOUT_MS,
      maxStderrChars: CODEX_STDERR_MAX_CHARS,
      maxNotifications: CODEX_MAX_NOTIFICATIONS,
      initializeRequest: {
        id: 1,
        method: "initialize",
        params: {
          clientInfo: { name: "cua-release-probe", version: "1.0.0" },
        },
      },
      initializedNotification: { method: "initialized" },
      followUpRequest: {
        id: 2,
        method: "mcpServerStatus/list",
        params: { detail: "full" },
      },
    });
    handshakeState = result;
    const message = result.response;
    assert(
      !message.error,
      `Codex MCP discovery failed: ${JSON.stringify(message.error)}`,
    );
    server =
      message.result?.data?.find((item) => item.name === "cua_driver") ?? null;
    assert(
      server,
      "Codex did not discover the configured cua_driver MCP server",
    );
    assert.equal(server.serverInfo?.name, EXPECTED.serverName);
    assert.equal(server.serverInfo?.version, EXPECTED_VERSION);
    const tools = Object.values(server.tools ?? {});
    assertExactTools("Codex", tools, surface);
    console.log(
      `Codex 0.146.1 (${surface.label}): ${tools.length} tools loaded in ${result.elapsedMs}ms`,
    );
  } catch (error) {
    const diagnostics = error?.diagnostics ?? handshakeState;
    const elapsedMs =
      typeof diagnostics.elapsedMs === "number"
        ? diagnostics.elapsedMs
        : Math.max(0, Date.now() - startedAt);
    const reason = error instanceof Error ? error.message : String(error);
    throw new Error(
      formatCodexFailure({
        reason,
        surfaceLabel: surface.label,
        elapsedMs,
        server,
        notifications: diagnostics.notifications ?? [],
        droppedNotifications: diagnostics.droppedNotifications ?? 0,
        stderr: diagnostics.stderr ?? "",
      }),
      { cause: error },
    );
  } finally {
    await terminateChild(child);
  }
}

function isMainModule() {
  if (!process.argv[1]) {
    return false;
  }
  try {
    return (
      realpathSync(fileURLToPath(import.meta.url)) ===
      realpathSync(resolve(process.argv[1]))
    );
  } catch {
    return false;
  }
}

async function main() {
  assert(DRIVER, "CUA_DRIVER_BINARY must name the extracted release candidate");
  assert(EXPECTED_VERSION, "CUA_DRIVER_EXPECTED_VERSION must be set");
  assert.equal(
    typeof EXPECTED_OUTPUT_SCHEMA_COUNT,
    "number",
    `no output schema contract is defined for ${process.platform}`,
  );

  const driverVersion = run(DRIVER, ["--version"]);
  assert.match(
    driverVersion.stdout,
    new RegExp(`\\b${EXPECTED_VERSION.replaceAll(".", "\\.")}\\b`),
    "the extracted candidate version did not match the release version",
  );
  for (const surface of SURFACES) {
    await rawPackagedProbe(surface);
    await officialSdkProbe(surface);
    await claudeCodeProbe(surface);
    await codexProbe(surface);
  }
  console.log(
    `MCP release compatibility passed for Cua Driver ${EXPECTED_VERSION}`,
  );
}

if (isMainModule()) {
  await main();
}
