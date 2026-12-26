import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { describe, test } from "node:test";

import {
  CODEX_FORWARDED_ENV_KEYS,
  CODEX_MCP_STARTUP_TIMEOUT_SEC,
  CODEX_PROBE_TIMEOUT_MS,
  CODEX_RUST_LOG,
  CODEX_STDERR_MAX_CHARS,
  PROBE_ENV,
  escapeTomlString,
  formatCodexFailure,
  renderCodexConfigToml,
  resolveCodexCommand,
  runJsonRpcHandshake,
  terminateChild,
} from "./verify.mjs";

function createFakeChild({ pid = 4242, onStdinEnd, onKill } = {}) {
  const child = new EventEmitter();
  child.pid = pid;
  child.exitCode = null;
  child.signalCode = null;
  child.stdout = new PassThrough();
  child.stderr = new PassThrough();
  child.stdin = new PassThrough();
  child.writtenLines = [];
  let pending = "";
  child.stdin.on("data", (chunk) => {
    pending += chunk.toString("utf8");
    const parts = pending.split("\n");
    pending = parts.pop();
    for (const part of parts) {
      if (part.length > 0) {
        child.writtenLines.push(JSON.parse(part));
      }
    }
  });
  const originalEnd = child.stdin.end.bind(child.stdin);
  child.stdinEndCount = 0;
  child.stdin.end = (...args) => {
    child.stdinEndCount += 1;
    const result = originalEnd(...args);
    onStdinEnd?.(child);
    return result;
  };
  child.killCalls = [];
  child.kill = (signal) => {
    child.killCalls.push(signal);
    onKill?.(child, signal);
    return true;
  };
  return child;
}

describe("verify.mjs constants and PROBE_ENV", () => {
  test("disables update checks and telemetry in PROBE_ENV", () => {
    assert.equal(PROBE_ENV.CUA_DRIVER_RS_UPDATE_CHECK, "false");
    assert.equal(PROBE_ENV.CUA_DRIVER_RS_TELEMETRY_ENABLED, "false");
    assert.equal(PROBE_ENV.CUA_TELEMETRY, "0");
    assert.equal(PROBE_ENV.DO_NOT_TRACK, "1");
    assert.equal(PROBE_ENV.CUA_DRIVER_PERMISSION_MODE, "unrestricted");
    assert.equal(PROBE_ENV.CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS, "1");
    assert.equal(PROBE_ENV.NO_COLOR, "1");
  });

  test("sets Codex timeouts, log filter, and stderr buffer limits", () => {
    assert.equal(CODEX_MCP_STARTUP_TIMEOUT_SEC, 45);
    assert(CODEX_PROBE_TIMEOUT_MS >= 120_000);
    assert.equal(CODEX_STDERR_MAX_CHARS, 64 * 1024);
    assert.equal(CODEX_RUST_LOG, "codex_mcp=info,codex_rmcp_client=info");
    assert.deepEqual(CODEX_FORWARDED_ENV_KEYS, [
      "CUA_DRIVER_PERMISSION_MODE",
      "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS",
      "CUA_DRIVER_RS_TELEMETRY_ENABLED",
      "CUA_DRIVER_RS_UPDATE_CHECK",
      "CUA_TELEMETRY",
      "DO_NOT_TRACK",
      "CI",
      "NO_COLOR",
    ]);
  });
});

describe("escapeTomlString and renderCodexConfigToml", () => {
  test("escapes TOML 1.0.0 basic string characters including DEL", () => {
    assert.equal(
      escapeTomlString('C:\\runner\\work\\"cua"\\cua-driver.exe'),
      '"C:\\\\runner\\\\work\\\\\\"cua\\"\\\\cua-driver.exe"',
    );
    assert.equal(
      escapeTomlString("\b\t\n\f\r\x00\x1b\x7f"),
      '"\\b\\t\\n\\f\\r\\u0000\\u001b\\u007f"',
    );
    assert.equal(escapeTomlString("plain-cafe-é"), '"plain-cafe-é"');
    assert.throws(() => escapeTomlString("bad\ud800surrogate"));
  });

  test("renders isolated config.toml forwarding only allowlisted defined env vars", () => {
    const toml = renderCodexConfigToml({
      command: "C:\\runner\\work\\cua\\cua-driver.exe",
      args: ["mcp", "--direct", "--legacy-mcp"],
      env: {
        CUA_DRIVER_PERMISSION_MODE: "unrestricted",
        CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS: "1",
        CUA_DRIVER_RS_TELEMETRY_ENABLED: "false",
        CUA_DRIVER_RS_UPDATE_CHECK: "false",
        CUA_TELEMETRY: "0",
        DO_NOT_TRACK: "1",
        CI: undefined,
        NO_COLOR: "1",
        UNRELATED_SECRET: "should-not-appear",
        RUST_LOG: "debug",
      },
    });
    assert.equal(
      toml,
      [
        "[mcp_servers.cua_driver]",
        'command = "C:\\\\runner\\\\work\\\\cua\\\\cua-driver.exe"',
        'args = ["mcp", "--direct", "--legacy-mcp"]',
        "startup_timeout_sec = 45",
        "",
        "[mcp_servers.cua_driver.env]",
        'CUA_DRIVER_PERMISSION_MODE = "unrestricted"',
        'CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS = "1"',
        'CUA_DRIVER_RS_TELEMETRY_ENABLED = "false"',
        'CUA_DRIVER_RS_UPDATE_CHECK = "false"',
        'CUA_TELEMETRY = "0"',
        'DO_NOT_TRACK = "1"',
        'NO_COLOR = "1"',
        "",
      ].join("\n"),
    );
    assert.doesNotMatch(toml, /UNRELATED_SECRET|RUST_LOG|\bCI =/);
  });

  test("forwards CI when defined and rejects invalid arguments", () => {
    const toml = renderCodexConfigToml({
      command: "/opt/ci/cua-driver",
      args: ["mcp"],
      env: { CI: "true" },
      startupTimeoutSec: 60,
    });
    assert.match(toml, /startup_timeout_sec = 60/);
    assert.match(toml, /CI = "true"/);

    assert.throws(() =>
      renderCodexConfigToml({ command: "", args: ["mcp"], env: {} }),
    );
    assert.throws(() =>
      renderCodexConfigToml({ command: "/opt/ci/bin", args: [123], env: {} }),
    );
    assert.throws(() =>
      renderCodexConfigToml({
        command: "/opt/ci/bin",
        args: [],
        env: {},
        startupTimeoutSec: 0,
      }),
    );
  });
});

describe("resolveCodexCommand", () => {
  const cases = [
    ["win32", "x64", "x86_64-pc-windows-msvc", "codex.exe"],
    ["win32", "arm64", "aarch64-pc-windows-msvc", "codex.exe"],
    ["linux", "x64", "x86_64-unknown-linux-musl", "codex"],
    ["linux", "arm64", "aarch64-unknown-linux-musl", "codex"],
    ["darwin", "x64", "x86_64-apple-darwin", "codex"],
    ["darwin", "arm64", "aarch64-apple-darwin", "codex"],
  ];

  for (const [platform, arch, triple, executable] of cases) {
    test(`resolves native binary directly for ${platform}-${arch}`, () => {
      const baseDir = "/opt/ci/probe";
      const expected = join(
        baseDir,
        "node_modules",
        "@openai",
        `codex-${platform}-${arch}`,
        "vendor",
        triple,
        "bin",
        executable,
      );
      const resolved = resolveCodexCommand({
        baseDir,
        platform,
        arch,
        execPath: "/opt/ci/node",
        pathExists: (candidate) => candidate === expected,
      });
      assert.deepEqual(resolved, {
        command: expected,
        baseArgs: [],
        direct: true,
      });
    });
  }

  test("falls back to codex.js launcher when native binary is absent or unknown platform", () => {
    const baseDir = "/opt/ci/probe";
    const expectedLauncher = join(
      baseDir,
      "node_modules",
      "@openai",
      "codex",
      "bin",
      "codex.js",
    );
    assert.deepEqual(
      resolveCodexCommand({
        baseDir,
        platform: "win32",
        arch: "x64",
        execPath: "/opt/ci/node",
        pathExists: () => false,
      }),
      {
        command: "/opt/ci/node",
        baseArgs: [expectedLauncher],
        direct: false,
      },
    );
    assert.deepEqual(
      resolveCodexCommand({
        baseDir,
        platform: "freebsd",
        arch: "x64",
        execPath: "/opt/ci/node",
        pathExists: () => true,
      }),
      {
        command: "/opt/ci/node",
        baseArgs: [expectedLauncher],
        direct: false,
      },
    );
  });
});

describe("runJsonRpcHandshake", () => {
  test("awaits initialize response before writing initialized and follow-up", async () => {
    const child = createFakeChild();
    let tick = 1000;
    const handshakePromise = runJsonRpcHandshake({
      child,
      label: "Codex app-server",
      timeoutMs: 2_000,
      maxStderrChars: 12,
      maxNotifications: 2,
      now: () => tick,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });

    await new Promise((r) => setImmediate(r));
    assert.deepEqual(child.writtenLines, [
      { id: 1, method: "initialize", params: {} },
    ]);

    child.stdout.write("not-json\n");
    child.stdout.write(`${JSON.stringify({ method: "note/1" })}\n`);
    child.stdout.write(`${JSON.stringify({ method: "note/2" })}\n`);
    child.stdout.write(`${JSON.stringify({ method: "note/3" })}\n`);
    child.stderr.write("0123456789ABCDEF");
    await new Promise((r) => setImmediate(r));
    assert.equal(child.writtenLines.length, 1);

    tick = 1150;
    child.stdout.write(`${JSON.stringify({ id: 1, result: { ok: true } })}\n`);
    await new Promise((r) => setImmediate(r));
    assert.deepEqual(child.writtenLines, [
      { id: 1, method: "initialize", params: {} },
      { method: "initialized" },
      { id: 2, method: "mcpServerStatus/list", params: {} },
    ]);

    tick = 1425;
    child.stdout.write(
      `${JSON.stringify({ id: 2, result: { data: [{ name: "cua_driver" }] } })}\n`,
    );
    const result = await handshakePromise;
    assert.deepEqual(result.initResponse, { id: 1, result: { ok: true } });
    assert.deepEqual(result.response, {
      id: 2,
      result: { data: [{ name: "cua_driver" }] },
    });
    assert.deepEqual(result.notifications, [
      { method: "note/2" },
      { method: "note/3" },
    ]);
    assert.equal(result.droppedNotifications, 1);
    assert.equal(result.stderr, "456789ABCDEF");
    assert.equal(result.elapsedMs, 425);
  });

  test("rejects on initialize JSON-RPC error without sending follow-up", async () => {
    const child = createFakeChild();
    const promise = runJsonRpcHandshake({
      child,
      label: "Codex app-server",
      timeoutMs: 2_000,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });

    child.stderr.write("init boom");
    child.stdout.write(
      `${JSON.stringify({ id: 1, error: { code: -32600, message: "bad" } })}\n`,
    );

    await assert.rejects(promise, (error) => {
      assert.match(error.message, /initialize failed/);
      assert.equal(error.diagnostics.stage, "initialize");
      assert.equal(error.diagnostics.stderr, "init boom");
      return true;
    });
    assert.equal(child.writtenLines.length, 1);
  });

  test("rejects on premature exit 0, signal exit, and EPIPE followed by exit", async () => {
    const childZero = createFakeChild();
    const pZero = runJsonRpcHandshake({
      child: childZero,
      label: "Codex app-server",
      timeoutMs: 2_000,
      exitDrainMs: 20,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });
    childZero.stderr.write("early stderr");
    childZero.exitCode = 0;
    childZero.emit("close", 0, null);
    await assert.rejects(pZero, (error) => {
      assert.match(error.message, /exited with code 0 during initialize/);
      assert.equal(error.diagnostics.stderr, "early stderr");
      return true;
    });

    const childSignal = createFakeChild();
    const pSignal = runJsonRpcHandshake({
      child: childSignal,
      label: "Codex app-server",
      timeoutMs: 2_000,
      exitDrainMs: 20,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });
    childSignal.signalCode = "SIGTERM";
    childSignal.emit("close", null, "SIGTERM");
    await assert.rejects(pSignal, (error) => {
      assert.match(error.message, /exited on signal SIGTERM during initialize/);
      return true;
    });

    const childSpawnErr = createFakeChild();
    const pSpawnErr = runJsonRpcHandshake({
      child: childSpawnErr,
      label: "Codex app-server",
      timeoutMs: 2_000,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });
    childSpawnErr.emit("error", new Error("ENOENT"));
    await assert.rejects(pSpawnErr, (error) => {
      assert.match(error.message, /process error during initialize: ENOENT/);
      return true;
    });

    const childEpipe = createFakeChild();
    const pEpipe = runJsonRpcHandshake({
      child: childEpipe,
      label: "Codex app-server",
      timeoutMs: 2_000,
      exitDrainMs: 25,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });
    const epipe = Object.assign(new Error("broken pipe"), { code: "EPIPE" });
    childEpipe.stdin.emit("error", epipe);
    childEpipe.exitCode = 42;
    childEpipe.emit("exit", 42, null);
    childEpipe.stderr.write("crash detail");
    await assert.rejects(pEpipe, (error) => {
      assert.match(error.message, /exited with code 42 during initialize/);
      assert.equal(error.diagnostics.stderr, "crash detail");
      return true;
    });
  });

  test("rejects on timeout with active stage diagnostics", async () => {
    const child = createFakeChild();
    const promise = runJsonRpcHandshake({
      child,
      label: "Codex app-server",
      timeoutMs: 30,
      initializeRequest: { id: 1, method: "initialize", params: {} },
      initializedNotification: { method: "initialized" },
      followUpRequest: { id: 2, method: "mcpServerStatus/list", params: {} },
    });
    child.stdout.write(`${JSON.stringify({ id: 1, result: {} })}\n`);
    child.stderr.write("waiting on mcp");
    await assert.rejects(promise, (error) => {
      assert.match(error.message, /mcpServerStatus\/list timed out/);
      assert.equal(error.diagnostics.stage, "mcpServerStatus/list");
      assert.equal(error.diagnostics.stderr, "waiting on mcp");
      return true;
    });
  });
});

describe("terminateChild", () => {
  test("skips already-exited and unspawned children", async () => {
    const exited = createFakeChild();
    exited.exitCode = 0;
    await terminateChild(exited, { graceMs: 20, forceMs: 20 });
    assert.equal(exited.stdinEndCount, 0);
    assert.deepEqual(exited.killCalls, []);

    const unspawned = createFakeChild();
    unspawned.pid = undefined;
    await terminateChild(unspawned, { graceMs: 20, forceMs: 20 });
    assert.equal(unspawned.stdinEndCount, 0);
    assert.deepEqual(unspawned.killCalls, []);
  });

  test("ends stdin first and avoids kill when child exits within grace window", async () => {
    const child = createFakeChild({
      onStdinEnd: (c) => {
        c.exitCode = 0;
        c.emit("exit", 0, null);
      },
    });
    await terminateChild(child, { graceMs: 50, forceMs: 50 });
    assert.equal(child.stdinEndCount, 1);
    assert.deepEqual(child.killCalls, []);
  });

  test("calls kill after grace timeout and escalates to SIGKILL only if ignored", async () => {
    const gracefulKill = createFakeChild({
      onKill: (c) => {
        c.signalCode = "SIGTERM";
        c.emit("exit", null, "SIGTERM");
      },
    });
    await terminateChild(gracefulKill, { graceMs: 20, forceMs: 50 });
    assert.equal(gracefulKill.stdinEndCount, 1);
    assert.deepEqual(gracefulKill.killCalls, [undefined]);

    const stubborn = createFakeChild({
      onKill: (c, signal) => {
        if (signal === "SIGKILL") {
          c.signalCode = "SIGKILL";
          c.emit("exit", null, "SIGKILL");
        }
      },
    });
    await terminateChild(stubborn, { graceMs: 20, forceMs: 20 });
    assert.equal(stubborn.stdinEndCount, 1);
    assert.deepEqual(stubborn.killCalls, [undefined, "SIGKILL"]);
  });
});

describe("formatCodexFailure", () => {
  test("includes surface, elapsedMs, server JSON, notifications, and stderr tail", () => {
    const server = { name: "cua_driver", serverInfo: null, tools: {} };
    const formatted = formatCodexFailure({
      reason: "Codex serverInfo.name mismatch",
      surfaceLabel: "legacy",
      elapsedMs: 1234,
      server,
      notifications: [{ method: "configWarning", params: { summary: "warn" } }],
      droppedNotifications: 3,
      stderr: "INFO codex_rmcp_client: stderr line",
    });
    assert.match(formatted, /Codex serverInfo\.name mismatch/);
    assert.match(formatted, /surface: legacy/);
    assert.match(formatted, /elapsedMs: 1234/);
    assert(formatted.includes(JSON.stringify(server, null, 2)));
    assert.match(formatted, /notifications \(1 shown, 3 earlier dropped\):/);
    assert.match(formatted, /configWarning/);
    assert.match(formatted, /INFO codex_rmcp_client: stderr line/);

    const empty = formatCodexFailure({
      reason: "missing server",
      surfaceLabel: "packed",
      elapsedMs: 50,
      server: undefined,
    });
    assert.match(empty, /server:\nnull/);
    assert.match(empty, /stderr \(tail, 0 chars\):\n<empty>/);
  });
});
