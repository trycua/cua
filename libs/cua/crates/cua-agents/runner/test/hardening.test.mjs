// What a crash, a multi-line key and an agent that ignores SIGTERM must not
// do: lose the next journal record, reach the journal, or outlive the run.
// The ACP SDK is stubbed (the agent never speaks ACP); no model, no network.
//
//   node --test libs/cua/crates/cua-agents/runner/test/
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));

// One turn whose only step is a tool call the agent asks permission for.
const ONE_TOOL = `
  if (method === 'initialize') return {};
  if (method === 'new') return {sessionId: 's'};
  await ask({params: {toolCall: {toolCallId: 'b', title: 'run b', kind: 'execute', rawInput: {cmd: 'b'}}, options: [{kind: 'allow_once', optionId: 'y'}]}});
  return {stopReason: 'end_turn'};`;

// Runs the real runner once over a run directory holding `files`.
async function run(t, { request = "throw new Error('no');", agent = "setInterval(() => {}, 1000)", config = {}, files = {} } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "cua-hardening-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const sdk = path.join(root, "node_modules/@agentclientprotocol/sdk");
  fs.mkdirSync(sdk, { recursive: true });
  fs.writeFileSync(path.join(sdk, "package.json"), JSON.stringify({ name: "@agentclientprotocol/sdk", type: "module", main: "index.js" }));
  fs.writeFileSync(
    path.join(sdk, "index.js"),
    `let ask;
     export const PROTOCOL_VERSION = 1;
     export const methods = {agent: {initialize: 'initialize', session: {new: 'new', prompt: 'prompt'}}, client: {session: {requestPermission: 'permission', update: 'update'}}};
     export const ndJsonStream = () => null;
     export function client() { return {onRequest(_, h) {ask = h; return this}, onNotification() {return this}, connectWith: async (_, callback) => callback({request: async (method) => {${request}}})}; }`,
  );
  fs.copyFileSync(path.join(here, "..", "acp-runner.mjs"), path.join(root, "runner.mjs"));
  const dir = path.join(root, "run");
  fs.mkdirSync(dir);
  if (config.durable) config.durable.stateDir = dir;
  fs.writeFileSync(path.join(dir, "run.json"), JSON.stringify({ cwd: dir, agent: { command: process.execPath, args: ["-e", agent] }, ...config }));
  for (const [name, text] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), text);
  const p = spawn(process.execPath, [path.join(root, "runner.mjs"), dir], { stdio: "ignore" });
  await new Promise((resolve) => {
    const timer = setTimeout(() => p.kill("SIGKILL"), 15_000);
    p.on("exit", () => {
      clearTimeout(timer);
      resolve();
    });
  });
  return (name) => fs.readFileSync(path.join(dir, name), "utf8");
}

// The records of a journal, unreadable lines left out (as the runner reads it).
const records = (text) =>
  text.split("\n").flatMap((l) => {
    try {
      return [JSON.parse(l)];
    } catch {
      return [];
    }
  });

test("an event line cut by a crash does not take the next event with it", { timeout: 20_000 }, async (t) => {
  const read = await run(t, { files: { "events.jsonl": '{"seq":1,"type":"runner_started"}\n{"seq":2,"type":"upd' } });
  assert.deepEqual(
    records(read("events.jsonl")).slice(0, 2).map((e) => [e.seq, e.type]),
    [[1, "runner_started"], [2, "runner_started"]],
  );
});

test("a ledger line cut by a crash does not take the next tool call's intent with it", { timeout: 20_000 }, async (t) => {
  const read = await run(t, {
    request: ONE_TOOL,
    config: { prompt: "go", durable: { epoch: 1, maxAgentRestarts: 0 } },
    files: { "tools.jsonl": '{"seq":1,"kind":"intent","toolCallId":"a","decision":"approve"}\n{"seq":2,"kind":"out' },
  });
  const intents = records(read("tools.jsonl")).filter((r) => r.kind === "intent").map((r) => r.toolCallId);
  assert.deepEqual(intents, ["a", "b"]);
});

test("a key with quotes and line breaks never reaches the journal", { timeout: 20_000 }, async (t) => {
  const key = '{"private_key": "-----BEGIN KEY-----\nMIIEvQIBADANBg\n-----END KEY-----"}';
  const read = await run(t, {
    request: `
      if (method === 'initialize') return {};
      if (method === 'new') return {sessionId: 's'};
      const { KEY } = JSON.parse((await import('node:fs')).readFileSync(process.argv[2] + '/secrets.json', 'utf8'));
      throw Object.assign(new Error('bad key ' + KEY), {data: {sent: JSON.stringify({KEY})}});`,
    config: { prompt: "go", idleExitSecs: 0.01 },
    files: { "secrets.json": JSON.stringify({ KEY: key }) },
  });
  const text = read("events.jsonl");
  assert.equal(text.includes("MIIEvQIBADANBg"), false);
  const error = text.trim().split("\n").map((l) => JSON.parse(l)).find((e) => e.type === "error");
  assert.equal(error.message, "bad key [redacted]");
});

test("an agent that ignores SIGTERM does not outlive its run", { timeout: 20_000 }, async (t) => {
  const read = await run(t, {
    agent: "process.on('SIGTERM', () => {}); setInterval(() => {}, 1000); setTimeout(() => process.exit(0), 14000)",
    // Fails once the agent is up and has its handler.
    request: "await new Promise((r) => setTimeout(r, 700)); throw new Error('no');",
  });
  const { pid } = records(read("events.jsonl")).find((e) => e.type === "agent_spawned");
  assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
});
