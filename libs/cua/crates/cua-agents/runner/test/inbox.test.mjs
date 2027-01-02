// Messages in a run's inbox against the real runner and the mock ACP agent
// (mock-acp-agent.mjs): a cancel acts on the turn in flight, and a message is
// sent to the agent once and whole, whatever a crash or a failed launch did.
//
//   node --test libs/cua/crates/cua-agents/runner/test/
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { Box, sdkRoot } from "./helpers.mjs";

const sdk = sdkRoot();
const t = (name, fn) =>
  test(name, { skip: sdk ? false : "@agentclientprotocol/sdk is not available", timeout: 60_000 }, async () => {
    const box = new Box(sdk);
    try {
      await fn(box);
    } finally {
      box.cleanup();
    }
  });

const post = (box, n, msg) => {
  const inbox = path.join(box.run, "inbox");
  fs.mkdirSync(inbox, { recursive: true });
  const name = `000000000000${n}-0001.json`;
  fs.writeFileSync(path.join(inbox, `.${name}`), JSON.stringify(msg));
  fs.renameSync(path.join(inbox, `.${name}`), path.join(inbox, name));
  return name;
};
async function until(what, ok) {
  for (let i = 0; i < 200; i++) {
    if (ok()) return;
    await new Promise((r) => setTimeout(r, 50));
  }
  assert.fail(`no ${what}`);
}
// Drives the first prompt until `msg` is queued behind it, then crashes.
async function crashWithQueued(box, msg) {
  box.script({ prompts: [{ match: "do the thing", steps: [{ hold: true }] }] });
  box.config();
  const first = box.go({ epoch: 1, resume: false });
  await until("prompt", () => box.prompts().length === 1);
  const name = post(box, 1, msg);
  await until("queued message", () => fs.existsSync(path.join(box.run, "inbox/done", name)));
  for (const p of box.procs) p.kill("SIGKILL");
  await first;
  box.script({ prompts: [{ match: ".", steps: [{ say: "ok" }] }] });
  return name;
}

t("a cancel ends the turn in flight, not the one of a message queued before it", async (box) => {
  box.script({
    prompts: [
      { match: "do the thing", steps: [{ untilCancel: true }] },
      { match: "next", steps: [{ say: "ok" }] },
    ],
  });
  box.config();
  const run = box.go({ epoch: 1, resume: false, timeoutMs: 15_000 });
  await until("prompt", () => box.prompts().length === 1);
  post(box, 1, { op: "prompt", text: "next" });
  post(box, 2, { op: "cancel" });
  const r = await run;
  assert.equal(r.code, 0, r.stderr);
  assert.deepEqual(box.agentLog().filter((l) => ["prompt", "cancel"].includes(l.ev)).map((l) => l.text ?? l.ev), ["do the thing", "cancel", "next"]);
});

t("a stop is not held up by a queued message", async (box) => {
  box.script({ prompts: [{ match: ".", steps: [{ untilCancel: true }] }] });
  box.config();
  const run = box.go({ epoch: 1, resume: false, timeoutMs: 15_000 });
  await until("prompt", () => box.prompts().length === 1);
  post(box, 1, { op: "prompt", text: "next" });
  post(box, 2, { op: "stop" });
  assert.equal((await run).code, 0);
  assert.deepEqual(box.prompts(), ["do the thing"]);
});

t("a long message queued before a crash is sent whole after it", async (box) => {
  const text = `next: ${"a line of the message\n".repeat(3000)}the end`;
  await crashWithQueued(box, { op: "prompt", text });
  const r = await box.go({ epoch: 2 });
  assert.equal(r.code, 0, r.stderr);
  assert.equal(box.prompts().at(-1), text);
});

t("a message journaled just before a crash is sent once", async (box) => {
  const name = await crashWithQueued(box, { op: "prompt", text: "next" });
  // The crash came before the runner moved the file away.
  fs.renameSync(path.join(box.run, "inbox/done", name), path.join(box.run, "inbox", name));
  const r = await box.go({ epoch: 2 });
  assert.equal(r.code, 0, r.stderr);
  assert.equal(box.prompts().filter((p) => p === "next").length, 1);
  assert.equal(fs.existsSync(path.join(box.run, "inbox", name)), false);
});

t("a launch that failed does not cost the run its session", async (box) => {
  box.script({ prompts: [{ match: ".", steps: [{ say: "ok" }] }] });
  box.config({ exitWhenIdle: true });
  const file = path.join(box.run, "run.json");
  const { durable, ...plain } = JSON.parse(fs.readFileSync(file, "utf8"));
  fs.writeFileSync(file, JSON.stringify(plain));
  assert.equal((await box.go({ epoch: 1 })).code, 0);
  // What launch.sh writes when an install or a clone fails.
  fs.writeFileSync(path.join(box.run, "state.json"), '{"status":"failed","error":"install failed; see install.log","turn":0}');
  post(box, 1, { op: "prompt", text: "next" });
  assert.equal((await box.go({ epoch: 1 })).code, 0);
  assert.deepEqual(box.prompts(), ["do the thing", "next"]);
  assert.deepEqual(box.agentLog().filter((l) => l.ev.startsWith("session_")).map((l) => l.ev), ["session_new", "session_load"]);
  assert.equal(JSON.parse(fs.readFileSync(path.join(box.run, "state.json"), "utf8")).turn, 2);
});

t("the run is not idle while a message waits for its turn", async (box) => {
  box.script({
    prompts: [
      { match: "do the thing", steps: [{ pause: 1500 }] },
      { match: ".", steps: [{ pause: 300 }, { say: "ok" }] },
    ],
  });
  box.config({ exitWhenIdle: false });
  const run = box.go({ epoch: 1, resume: false, timeoutMs: 20_000 });
  const state = () => JSON.parse(fs.readFileSync(path.join(box.state, "state.json"), "utf8"));
  const taken = (name) => until("read message", () => !fs.existsSync(path.join(box.run, "inbox", name)));
  await until("prompt", () => box.prompts().length === 1);
  // One sent during a turn, and one sent to an idle run.
  for (const turn of [2, 3]) {
    await taken(post(box, turn, { op: "prompt", text: "next" }));
    const seen = new Set();
    for (let s = state(); s.turn < turn; s = state()) {
      seen.add(s.status);
      await new Promise((r) => setTimeout(r, 5));
    }
    assert.equal(seen.has("idle"), false, `turn ${turn}: ${[...seen]}`);
    await until("end of the turn", () => state().status === "idle");
  }
  post(box, 4, { op: "stop" });
  assert.equal((await run).code, 0);
});
