// `@trycua/cua/spaces` pieces that need no native library and no Space:
// the placement gate, the turn lock, the transcript adapter, error mapping,
// Thread over a scripted Space, the MCP session/transports against loopback
// fakes, and the host presentation adapter against a stand-in control server.
// Ported from @trycua/spaces' unit and host suites (the /cmd, base64 and
// shell-harness tests are gone with that wire; cua-spaces' Rust tests own it).
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { getEventListeners } from "node:events"
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { inspect } from "node:util"

import { isSpacesError, toSpacesError, parsePlanLimit, PlanLimitError, SpacesError } from "../dist/spaces/errors.js"
import { TranscriptAdapter, detectApproval } from "../dist/spaces/events.js"
import { SpaceTurnLock, Thread, adoptThread, validatePlacement, startThread } from "../dist/spaces/thread.js"
import { HostPresentation, cuaHome, readControlEndpoint } from "../dist/spaces/host.js"
import {
  McpHttpTransport,
  McpSession,
  TauriTransport,
  ToolError,
  TransportError,
} from "../dist/spaces/transport/index.js"

// -- placement / isolation --------------------------------------------------

test("placement cannot be defaulted into", () => {
  assert.throws(() => validatePlacement(undefined), (e) => isSpacesError(e, "usage"))
})

test("shared placement without the acknowledgement is refused with code isolation", () => {
  assert.throws(
    () => validatePlacement({ type: "shared", space: "space://direct/h:1" }),
    (error) => isSpacesError(error, "isolation") && /not a security boundary/.test(error.message),
  )
})

test("a falsy-but-present acknowledgement is still refused", () => {
  for (const value of [false, "true", 1, null]) {
    assert.throws(
      () => validatePlacement({ type: "shared", space: "s", acknowledgeNoIsolation: value }),
      (e) => isSpacesError(e, "isolation"),
      `accepted ${JSON.stringify(value)}`,
    )
  }
})

test("an acknowledged shared placement and a dedicated placement both pass", () => {
  assert.equal(validatePlacement({ type: "dedicated" }).type, "dedicated")
  assert.equal(validatePlacement({ type: "shared", space: "s", acknowledgeNoIsolation: true }).type, "shared")
})

// -- the per-Space turn lock ------------------------------------------------

test("the turn lock serializes turns in call order", async () => {
  const lock = new SpaceTurnLock()
  const order = []
  const first = lock.enqueue("turn-1")
  const second = lock.enqueue("turn-2")
  assert.equal(first.waitingBehind, null)
  const releaseFirst = await first.acquired
  order.push("first")
  let secondAcquired = false
  const secondPromise = second.acquired.then((release) => {
    secondAcquired = true
    order.push("second")
    return release
  })
  await new Promise((resolve) => setTimeout(resolve, 10))
  assert.equal(secondAcquired, false, "second turn must not run while the first holds the Space")
  releaseFirst()
  ;(await secondPromise)()
  assert.deepEqual(order, ["first", "second"])
})

test("a queued turn names the turn right ahead of it", async () => {
  const lock = new SpaceTurnLock()
  const turns = ["turn-1", "turn-2", "turn-3"].map((id) => lock.enqueue(id))
  assert.deepEqual(turns.map((t) => t.waitingBehind), [null, "turn-1", "turn-2"])
  for (const t of turns) (await t.acquired)()
  assert.equal(lock.enqueue("turn-4").waitingBehind, null)
})

test("a failed turn does not wedge the Space forever", async () => {
  const lock = new SpaceTurnLock()
  const first = lock.enqueue("turn-1")
  const second = lock.enqueue("turn-2")
  ;(await first.acquired)()
  const releaseSecond = await Promise.race([
    second.acquired,
    new Promise((_, reject) => setTimeout(() => reject(new Error("wedged")), 500)),
  ])
  releaseSecond()
})

// -- transcript adapter -----------------------------------------------------

test("the adapter emits only what is new between polls", () => {
  const adapter = new TranscriptAdapter()
  assert.equal(adapter.ingest("line one\n").filter((e) => e.kind === "text").length, 1)
  assert.deepEqual(adapter.ingest("line one\n"), [])
  const texts = adapter.ingest("line one\nline two\n").filter((e) => e.kind === "text")
  assert.equal(texts.length, 1)
  assert.equal(texts[0].text, "line two")
})

test("every derived event says it is derived", () => {
  const events = new TranscriptAdapter().ingest("wrote /root/out/report.md see https://example.com/x\n")
  assert.ok(events.length > 0)
  for (const event of events) assert.equal(event.derived, true, `${event.kind} was not marked derived`)
})

test("the adapter reports lost output instead of dropping it silently", () => {
  const adapter = new TranscriptAdapter()
  adapter.ingest("aaaa\n")
  const errors = adapter.ingest("zzzz\n").filter((e) => e.kind === "error")
  assert.equal(errors.length, 1)
  assert.match(errors[0].message, /scrolled past/)
})

test("a scrolled window with overlap emits only the unseen remainder", () => {
  const adapter = new TranscriptAdapter()
  adapter.ingest("one\ntwo\n")
  const events = adapter.ingest("two\nthree\n")
  assert.deepEqual(events.filter((e) => e.kind === "text").map((e) => e.text), ["three"])
  assert.equal(events.filter((e) => e.kind === "error").length, 0)
})

test("files and images are separated, links are captured, directories are not", () => {
  const events = new TranscriptAdapter().ingest(
    "saved /root/work/chart.png and /root/work/notes.md in /root/work — see https://example.com/a).\n",
  )
  assert.deepEqual(events.filter((e) => e.kind === "file").map((e) => e.path), ["/root/work/notes.md"])
  const images = events.filter((e) => e.kind === "image")
  assert.equal(images.length, 1)
  assert.equal(images[0].path, "/root/work/chart.png")
  assert.equal(images[0].mimeType, "image/png")
  assert.deepEqual(events.filter((e) => e.kind === "link").map((e) => e.url), ["https://example.com/a"])
})

test("approval detection fires only on a trailing prompt", () => {
  assert.ok(detectApproval("Overwrite the file? [y/N]"))
  assert.equal(detectApproval("Overwrite? [y/N]\nyes\nmoving on\n"), null)
  assert.deepEqual(detectApproval("1) allow\n2) deny\nChoose:").options, ["allow", "deny"])
  assert.equal(detectApproval("just some output\n"), null)
})

// -- errors -----------------------------------------------------------------

test("approval detection keeps the prompt and its options", () => {
  assert.deepEqual(detectApproval("Overwrite a [draft] file? ( Yes / no ) ?\n"), {
    prompt: "Overwrite a [draft] file?",
    options: ["Yes", "no"],
  })
  assert.deepEqual(detectApproval("1. keep\n2) drop  it\nWhich one?"), {
    prompt: "Which one?",
    options: ["keep", "drop  it"],
  })
})

test("hostile agent output is read in linear time", () => {
  const inputs = {
    "approval spaces": [" ".repeat(50_000) + "x" + " ".repeat(50_000) + "y"],
    "approval brackets": ["(y/n)" + " ".repeat(50_000) + "x"],
    "path segments": ["/" + "a/".repeat(50_000)],
    "path starts": ["/a-".repeat(50_000)],
    "url punctuation": ["https://x" + ".".repeat(100_000) + "x"],
    "no overlap": ["a".repeat(100_000) + "b", "a".repeat(100_000) + "c"],
    "near overlaps": [("a".repeat(127) + "b").repeat(800), "a".repeat(100_000) + "c"],
  }
  for (const [name, tails] of Object.entries(inputs)) {
    const adapter = new TranscriptAdapter()
    const start = performance.now()
    for (const tail of tails) adapter.ingest(tail)
    const ms = performance.now() - start
    assert.ok(ms < 1000, `${name} blocked the event loop for ${Math.round(ms)} ms`)
  }
})

test("a scrolled window keeps its longest overlap, whatever its length", () => {
  const prose = Array.from({ length: 60 }, (_, i) => `step ${i} of the run\n`).join("")
  const cases = {
    "short overlap": [prose, "un\n", "next\n"],
    "long overlap": [prose, prose.slice(-700), "next\n"],
    "the whole window": [prose, prose.slice(-300), ""],
    "one repeated line": [`start\n${"=".repeat(80)}\n`.repeat(40), `${"=".repeat(80)}\n`, "next\n"],
    "one repeated character": ["x" + "a".repeat(5_000), "a".repeat(5_000), "b"],
    "a repeated start that is not the overlap": [`${"-".repeat(200)}\n`.repeat(30) + "end\n", `${"-".repeat(200)}\nend\n`, "next\n"],
  }
  for (const [name, [before, overlap, added]] of Object.entries(cases)) {
    const adapter = new TranscriptAdapter()
    adapter.ingest(before)
    const events = adapter.ingest(overlap + added)
    assert.deepEqual(events.map((e) => e.text), added === "" ? [] : [added.trim()], name)
  }
})

test("approval detection reads any line ending, up to the first line", () => {
  assert.deepEqual(detectApproval("1) allow\r\n2) deny\r\nChoose:\r\n\r\n"), { prompt: "Choose:", options: ["allow", "deny"] })
  assert.deepEqual(detectApproval("\n1) allow\n2) deny\n> "), { prompt: ">", options: ["allow", "deny"] })
  assert.equal(detectApproval("1) allow\n\n2) deny\nChoose:"), null)
  assert.equal(detectApproval("\nChoose:"), null)
  assert.equal(detectApproval(" \r\n\n"), null)
})

test("a poll without output is not lost output", () => {
  const adapter = new TranscriptAdapter()
  adapter.ingest("one\n")
  assert.deepEqual(adapter.ingest(""), [])
  assert.deepEqual(adapter.ingest("one\ntwo\n").map((e) => e.text), ["two"])
})

/** The events of the last of `tails`, polled one after the other. */
function lastPoll(...tails) {
  const adapter = new TranscriptAdapter()
  let events = []
  for (const tail of tails) events = adapter.ingest(tail)
  return events
}

test("a link or file cut by a poll is reported whole by the next one", () => {
  const link = lastPoll("see https://exam", "see https://example.com/x\n")
  assert.deepEqual(link.filter((e) => e.kind === "link").map((e) => e.url), ["https://example.com/x"])
  assert.deepEqual(link.filter((e) => e.kind === "text").map((e) => e.text), ["ple.com/x"], "text stays the new part")
  const file = lastPoll("wrote /workspace/re", "wrote /workspace/report.pdf\n")
  assert.deepEqual(file.filter((e) => e.kind === "file").map((e) => e.path), ["/workspace/report.pdf"])
  // Also when the window scrolled in between.
  const scrolled = lastPoll("old\nwrote /workspace/ch", "wrote /workspace/chart.png\n")
  assert.deepEqual(scrolled.filter((e) => e.kind === "image").map((e) => e.path), ["/workspace/chart.png"])
})

test("a link in Markdown code or emphasis is reported without the markers", () => {
  const links = (...tails) => lastPoll(...tails).filter((e) => e.kind === "link").map((e) => e.url)
  const url = "http://localhost:3000"
  for (const text of [`\`${url}\``, `**${url}**`, `*${url}*.`, `**\`${url}\`**`, `\`${url}\`, then`, `**${url}.**`]) {
    assert.deepEqual(links(`Running at ${text}\n`), [url], text)
  }
  assert.deepEqual(links("see https://example.com/a*b?q=*&r=1\n"), ["https://example.com/a*b?q=*&r=1"], "a * inside a URL is part of it")
  // The closing marker can arrive in the next poll: the link was reported already.
  for (const marker of ["`", "**"]) assert.deepEqual(links(`${marker}${url}`, `${marker}${url}${marker}\n`), [], marker)
})

test("a link or file reported by one poll is not repeated by the next", () => {
  for (const rest of ["\n", ".\n", " done\n", ")\n"]) {
    const events = lastPoll("https://example.com/x", `https://example.com/x${rest}`)
    assert.deepEqual(events.filter((e) => e.kind === "link"), [], JSON.stringify(rest))
  }
  assert.deepEqual(lastPoll("/out/a.md", "/out/a.md, ok\n").filter((e) => e.kind === "file"), [])
  // Printed again, it is new output again.
  const again = lastPoll("https://example.com/x", "https://example.com/x\nhttps://example.com/x\n")
  assert.equal(again.filter((e) => e.kind === "link").length, 1)
})

test("a prompt that arrives in pieces asks for approval once", () => {
  const approvals = (...tails) => lastPoll(...tails).filter((e) => e.kind === "approval_request")
  assert.deepEqual(approvals("Continue? [y", "Continue? [y/N]").map((e) => e.prompt), ["Continue?"])
  assert.deepEqual(approvals("1) allow\n2) deny\n", "1) allow\n2) deny\nChoose:").map((e) => e.options), [["allow", "deny"]])
  // The same prompt line, still open: reported by the first poll.
  assert.deepEqual(approvals("Continue? [y/N]", "Continue? [y/N]:"), [])
  // Asked again after an answer.
  assert.equal(approvals("Continue? [y/N]", "Continue? [y/N]\nyes\nContinue? [y/N]").length, 1)
  assert.deepEqual(approvals("Continue? [y/N]", "Continue? [y/N] y\nworking\n"), [])
})

test("native CuaError variants map to stable codes", () => {
  const native = (tag) => Object.assign(new Error(`${tag}: x`), { tag })
  assert.equal(toSpacesError(native("CapabilityMissing")).code, "capability_missing")
  assert.equal(toSpacesError(native("TeleportRefused")).code, "teleport_refused")
  assert.equal(toSpacesError(native("Unauthenticated")).code, "auth")
  assert.equal(toSpacesError(native("NotFound")).code, "not_found")
  assert.equal(toSpacesError(native("AmbiguousSandbox")).code, "ambiguous_sandbox")
  // A full machine is its own typed error, never "not found".
  assert.equal(toSpacesError(native("HostCapacity")).code, "space_command")
  assert.equal(toSpacesError(native("HostCapacity")).cause.tag, "HostCapacity")
  assert.equal(toSpacesError(new Error("plain")).code, "protocol")
  const e = new SpacesError("usage", "u")
  assert.equal(toSpacesError(e), e)
  assert.equal(toSpacesError(native("NotFound")).cause.tag, "NotFound")
})

// -- Thread over a scripted Space ---------------------------------------------

/** A SpaceLike whose agent run follows a script of statuses. */
function scriptedSpace(statuses, tails = []) {
  const calls = []
  let i = 0
  const at = () => Math.min(i, statuses.length - 1)
  return {
    calls,
    id: () => "space://direct/scripted:1",
    async agentStart(agent, prompt, show) {
      calls.push(["start", agent, prompt, show])
      return { runId: "run-1", agent, space: "space://direct/scripted:1", processTag: "t", notes: [], json: "{}" }
    },
    async agentStatus(runId, tail) {
      calls.push(["status", runId, tail])
      const status = statuses[at()]
      const out = tails[at()] ?? ""
      i++
      return { runId, agent: "claude-code", status, reason: `because ${status}`, exitCode: undefined, acceptsMessage: ["idle", "crashed", "failed"].includes(status), outputTail: out, json: "{}" }
    },
    async agentMessage(runId, text, force) {
      calls.push(["message", runId, text, force])
      const status = statuses[at()]
      const ok = status === "idle" || force
      return { runId, ok, reason: ok ? "delivered" : `the run is ${status}`, json: "{}" }
    },
    async agentStop(runId) {
      calls.push(["stop", runId])
      return { runId, ok: true, reason: "process gone", json: "{}" }
    },
  }
}

function scriptedSpaces(space) {
  const deleted = []
  return {
    deleted,
    async space(id) {
      assert.equal(id, space.id())
      return space
    },
    async create(options) {
      return { space: { id: space.id() }, pendingId: undefined, reused: false, options }
    },
    async delete_(id) {
      deleted.push(id)
      return `Deleted ${id}`
    },
  }
}

test("startThread refuses bad input before any call", async () => {
  const space = scriptedSpace(["running"])
  const spaces = scriptedSpaces(space)
  await assert.rejects(startThread(spaces, { agent: "nope", prompt: "p", placement: { type: "dedicated" } }), (e) =>
    isSpacesError(e, "usage"),
  )
  await assert.rejects(startThread(spaces, { agent: "claude-code", prompt: "", placement: { type: "dedicated" } }), (e) =>
    isSpacesError(e, "usage"),
  )
  assert.deepEqual(space.calls, [])
})

test("a thread's events stop when the run settles, with a state event per change", async () => {
  const space = scriptedSpace(["running", "running", "idle"], ["working\n", "working\nwrote /root/out/a.md\n", "working\nwrote /root/out/a.md\ndone\n"])
  const spaces = scriptedSpaces(space)
  const thread = await startThread(spaces, {
    agent: "claude-code",
    prompt: "go",
    placement: { type: "shared", space: space.id(), acknowledgeNoIsolation: true },
  })
  assert.equal(thread.isolation, "none")
  assert.equal(thread.runId, "run-1")
  const events = []
  for await (const e of thread.events({ intervalMs: 1, maxPolls: 50 })) events.push(e)
  const states = events.filter((e) => e.kind === "state").map((e) => e.state)
  assert.deepEqual(states, ["running", "idle"])
  assert.ok(events.some((e) => e.kind === "file" && e.path === "/root/out/a.md"))
  assert.deepEqual(events.filter((e) => e.kind === "text").map((e) => e.text), ["working", "wrote /root/out/a.md", "done"])
})

test("events not read before a watch ended come with the next one", async () => {
  const space = scriptedSpace(["awaiting_input"], ["wrote /root/out/a.md, see https://x.dev/a\nDeploy? [y/N]"])
  const thread = new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })
  const seen = []
  for await (const e of thread.events({ intervalMs: 1 })) {
    seen.push(e)
    break
  }
  for await (const e of thread.events({ intervalMs: 1 })) seen.push(e)
  assert.deepEqual(seen.map((e) => e.kind), ["text", "link", "file", "approval_request", "state"])
  assert.deepEqual(seen.map((e) => e.seq), [0, 1, 2, 3, 4])
})

test("event numbers grow over a whole thread, state events included", async () => {
  const space = scriptedSpace(["running", "idle"], ["one\n", "one\ntwo\n"])
  const thread = new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })
  const seqs = []
  // A second watch of the same thread goes on counting.
  for (let watch = 0; watch < 2; watch++) for await (const e of thread.events({ intervalMs: 1, maxPolls: 5 })) seqs.push(e.seq)
  assert.ok(seqs.length >= 4)
  for (let i = 1; i < seqs.length; i++) assert.ok(seqs[i] > seqs[i - 1], `seq ${seqs[i]} follows ${seqs[i - 1]}`)
})

test("an interval longer than a timer can hold waits instead of polling at once", async () => {
  for (const intervalMs of [Infinity, 2 ** 31]) {
    const controller = new AbortController()
    const space = scriptedSpace(["running"])
    const thread = new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })
    setTimeout(() => controller.abort(), 60)
    for await (const _ of thread.events({ intervalMs, signal: controller.signal }));
    assert.equal(space.calls.filter((c) => c[0] === "status").length, 1, `polls with an interval of ${intervalMs}`)
  }
})

test("events() is bounded even when the run never settles", async () => {
  const space = scriptedSpace(["running"])
  const thread = new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })
  let n = 0
  for await (const _ of thread.events({ intervalMs: 1, maxPolls: 5 })) n++
  assert.equal(space.calls.filter((c) => c[0] === "status").length, 5)
  assert.equal(n, 1, "one state event for an unchanging status")
})

test("send is refused while a turn runs and delivered once idle; stop reports what it witnessed", async () => {
  const space = scriptedSpace(["running", "idle"])
  const thread = new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })
  const refused = await thread.send("more")
  assert.equal(refused.state, "refused")
  assert.match(refused.reason, /running/)
  await thread.status() // advances the script to idle
  const delivered = await thread.send("more")
  assert.equal(delivered.state, "delivered")
  assert.deepEqual(await thread.stop(), { stopped: true, reason: "process gone" })
})

test("send follows the server's published acceptsMessage, not the status word", async () => {
  // A crashed run accepts (the server restarts it); an idle row the server
  // marks not accepting is refused without a message being sent.
  const crashed = scriptedSpace(["crashed"])
  const t1 = new Thread({ runId: "run-1", agent: "claude-code", space: crashed, spaces: scriptedSpaces(crashed), isolation: "space", deleteOnClose: false })
  assert.equal((await t1.status()).acceptsMessage, true)
  crashed.agentMessage = async (runId) => ({ runId, ok: true, reason: "restarted", json: "{}" })
  assert.equal((await t1.send("again")).state, "delivered")
  const space = scriptedSpace(["idle"])
  space.agentStatus = async (runId) => ({ runId, agent: "claude-code", status: "idle", reason: "held", acceptsMessage: false, json: "{}" })
  space.agentMessage = async () => assert.fail("no message when the server does not accept one")
  const t2 = new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })
  const refused = await t2.send("more")
  assert.deepEqual([refused.state, refused.reason], ["refused", "idle: held"])
})

test("closing a dedicated thread deletes the Space it created", async () => {
  const space = scriptedSpace(["running"])
  const spaces = scriptedSpaces(space)
  const thread = await startThread(spaces, { agent: "openai-codex", prompt: "go", placement: { type: "dedicated" } })
  assert.equal(thread.isolation, "space")
  await thread.close()
  assert.deepEqual(spaces.deleted, [space.id()])
})

test("an adopted run is not reported as isolated: its Space may be shared", async () => {
  const space = scriptedSpace(["running"])
  const spaces = scriptedSpaces(space)
  const started = await startThread(spaces, {
    agent: "claude-code",
    prompt: "go",
    placement: { type: "shared", space: space.id(), acknowledgeNoIsolation: true },
  })
  const adopted = await adoptThread(spaces, space.id(), started.runId)
  assert.equal(adopted.isolation, "none")
})

test("a dedicated thread asks for its Space with every option the binding requires", async () => {
  const space = scriptedSpace(["running"])
  const spaces = scriptedSpaces(space)
  const asked = []
  const create = spaces.create
  spaces.create = (options) => {
    asked.push(options)
    return create(options)
  }
  const start = (placement) => startThread(spaces, { agent: "claude-code", prompt: "go", placement: { type: "dedicated", ...placement } })
  await start({})
  await start({ image: "ubuntu:24.04", on: "local", kind: "vm", runtime: "auto" })
  // The binding reads these without a default: a missing one fails the create.
  const required = { env: new Map(), services: new Map(), labels: new Map(), volumes: [], durable: false, reuse: false }
  assert.deepEqual(asked, [
    { ...required, wait: true },
    { ...required, wait: true, image: "ubuntu:24.04", on: "local", kind: "vm", runtime: "auto" },
  ])
})

const keptThread = (space) =>
  new Thread({ runId: "run-1", agent: "claude-code", space, spaces: scriptedSpaces(space), isolation: "space", deleteOnClose: false })

test("closing a thread whose Space stays reports a run that did not stop", async () => {
  const unproven = scriptedSpace(["running"])
  unproven.agentStop = async (runId) => ({ runId, ok: false, reason: "still alive", json: "{}" })
  await assert.rejects(keptThread(unproven).close(), /run-1 may still be running: still alive/)
  const unreachable = scriptedSpace(["running"])
  unreachable.agentStop = async () => {
    throw new Error("could not reach the Space")
  }
  await assert.rejects(keptThread(unreachable).close(), /could not reach the Space/)
  await keptThread(scriptedSpace(["running"])).close()
})

test("aborting events() ends the wait between polls", async () => {
  const controller = new AbortController()
  const events = keptThread(scriptedSpace(["running"])).events({ intervalMs: 60_000, signal: controller.signal })
  assert.equal((await events.next()).value.kind, "state")
  const next = events.next()
  setTimeout(() => controller.abort(), 10)
  assert.equal((await bounded(next)).done, true)
  assert.equal(getEventListeners(controller.signal, "abort").length, 0)
})

const nativeError = (tag, message) => Object.assign(new Error(message), { tag })
const startDedicated = (spaces, placement = {}) =>
  startThread(spaces, { agent: "claude-code", prompt: "go", placement: { type: "dedicated", ...placement } })

test("a dedicated thread that fails to start deletes its Space and rethrows the start error", async () => {
  // deleteOnClose: false keeps the Space of a thread that closed; a caller
  // that never got a thread has no handle to keep.
  for (const placement of [{}, { deleteOnClose: false }]) {
    const space = scriptedSpace(["running"])
    const failure = nativeError("Unauthenticated", "no API key")
    space.agentStart = async () => {
      throw failure
    }
    const spaces = scriptedSpaces(space)
    await assert.rejects(startDedicated(spaces, placement), (e) => {
      assert.ok(isSpacesError(e, "auth"))
      assert.equal(e.message, "no API key")
      assert.equal(e.cause, failure)
      return true
    })
    assert.deepEqual(spaces.deleted, [space.id()])
  }
})

test("any failure between create and the returned thread deletes the Space", async () => {
  const unopened = scriptedSpaces(scriptedSpace(["running"]))
  unopened.space = async () => {
    throw nativeError("Transport", "connection reset")
  }
  await assert.rejects(startDedicated(unopened), (e) => isSpacesError(e, "transport"))
  assert.deepEqual(unopened.deleted, ["space://direct/scripted:1"])

  const pending = scriptedSpaces(scriptedSpace(["running"]))
  pending.create = async () => ({ space: undefined, pendingId: "space://direct/pending:1", reused: false })
  await assert.rejects(startDedicated(pending), (e) => isSpacesError(e, "protocol") && /did not become ready/.test(e.message))
  assert.deepEqual(pending.deleted, ["space://direct/pending:1"])
})

test("a failed start whose cleanup also fails reports both failures and the leftover Space", async () => {
  const space = scriptedSpace(["running"])
  const startFailure = nativeError("Unauthenticated", "no API key")
  const deleteFailure = nativeError("Transport", "daemon went away")
  space.agentStart = async () => {
    throw startFailure
  }
  const spaces = scriptedSpaces(space)
  spaces.delete_ = async () => {
    throw deleteFailure
  }
  await assert.rejects(startDedicated(spaces), (e) => {
    assert.ok(isSpacesError(e, "auth"), "keeps the start error's code")
    for (const part of ["no API key", "daemon went away", space.id()]) assert.ok(e.message.includes(part), part)
    assert.ok(e.cause instanceof AggregateError)
    assert.deepEqual(e.cause.errors.map((x) => x.code), ["auth", "transport"])
    assert.deepEqual(e.cause.errors.map((x) => x.cause), [startFailure, deleteFailure])
    return true
  })
})

test("a failed start never deletes a shared Space", async () => {
  const space = scriptedSpace(["running"])
  space.agentStart = async () => {
    throw nativeError("Unauthenticated", "no API key")
  }
  const spaces = scriptedSpaces(space)
  for (const target of [space, space.id()]) {
    await assert.rejects(
      startThread(spaces, {
        agent: "claude-code",
        prompt: "go",
        placement: { type: "shared", space: target, acknowledgeNoIsolation: true },
      }),
      (e) => isSpacesError(e, "auth"),
    )
  }
  assert.deepEqual(spaces.deleted, [])
})

// -- MCP session and transports --------------------------------------------

/** A Transport that answers from a function and records what it saw. */
function fakeTransport(answer) {
  const sent = []
  return {
    sent,
    kind: "fake",
    async send(message) {
      sent.push(message)
      if (!("id" in message)) return null
      return { jsonrpc: "2.0", id: message.id, ...answer(message) }
    },
    async close() {},
  }
}

test("McpSession handshakes once and turns isError into a ToolError with its kind", async () => {
  const t = fakeTransport((m) => {
    if (m.method === "initialize") return { result: { serverInfo: { name: "cua-spaces", version: "0" } } }
    if (m.params?.name === "stream_endpoint")
      return {
        result: {
          content: [{ type: "text", text: "error: no desktop_stream" }],
          isError: true,
          structuredContent: { error: { kind: "capability_missing", message: "no desktop_stream" } },
        },
      }
    return { result: { content: [{ type: "text", text: '[{"id":"space://direct/a:1"}]' }], isError: false } }
  })
  const s = new McpSession(t)
  assert.deepEqual(await s.callJson("list_spaces"), [{ id: "space://direct/a:1" }])
  await assert.rejects(s.call("stream_endpoint", { space: "x" }), (e) => e instanceof ToolError && e.kind === "capability_missing")
  assert.equal(t.sent.filter((m) => m.method === "initialize").length, 1)
})

test("McpSession re-initializes once when the server says the session expired", async () => {
  let expired = true
  const sent = []
  const t = {
    kind: "fake",
    async send(message) {
      sent.push(message.method)
      if (!("id" in message)) return null
      if (message.method === "tools/list" && expired) {
        expired = false
        throw new TransportError("expired", 404)
      }
      return { jsonrpc: "2.0", id: message.id, result: { tools: [{ name: "list_spaces" }] } }
    },
    async close() {},
  }
  const s = new McpSession(t)
  assert.deepEqual((await s.listTools()).map((x) => x.name), ["list_spaces"])
  assert.deepEqual(sent, ["initialize", "notifications/initialized", "tools/list", "initialize", "notifications/initialized", "tools/list"])
})

test("TauriTransport carries messages through invoke and maps a notification to null", async () => {
  const calls = []
  const invoke = async (command, args) => {
    calls.push([command, args])
    if (command !== "spaces_mcp_request") return undefined
    return "id" in args.message ? { jsonrpc: "2.0", id: args.message.id, result: {} } : null
  }
  const t = new TauriTransport({ invoke })
  assert.deepEqual(await t.send({ jsonrpc: "2.0", id: 7, method: "ping" }), { jsonrpc: "2.0", id: 7, result: {} })
  assert.equal(await t.send({ jsonrpc: "2.0", method: "notifications/initialized" }), null)
  await t.close()
  assert.deepEqual(calls.map((c) => c[0]), ["spaces_mcp_request", "spaces_mcp_request", "spaces_mcp_shutdown"])
})

test("TauriTransport drops its abort listener once a call ends", async () => {
  const controller = new AbortController()
  let fail = false
  const t = new TauriTransport({
    invoke: async () => {
      if (fail) throw new Error("bridge")
      return null
    },
  })
  await t.send({ jsonrpc: "2.0", method: "a" }, { signal: controller.signal })
  fail = true
  await assert.rejects(t.send({ jsonrpc: "2.0", method: "b" }, { signal: controller.signal }), /bridge/)
  assert.equal(getEventListeners(controller.signal, "abort").length, 0)
})

test("TauriTransport reports a refused invoke as a TransportError", async () => {
  // A Rust command's `Err(String)` rejects with that string, not with an Error.
  for (const refusal of ["no spaces server", new Error("no spaces server")]) {
    const t = new TauriTransport({ invoke: () => Promise.reject(refusal) })
    const refused = (e) => e instanceof TransportError && /^ping: .*no spaces server/.test(e.message)
    await assert.rejects(t.send({ jsonrpc: "2.0", id: 1, method: "ping" }), refused)
    const signal = new AbortController().signal
    await assert.rejects(t.send({ jsonrpc: "2.0", id: 2, method: "ping" }, { signal }), refused)
  }
})

/** A transport whose `initialize` waits for `release`, or for its signal. */
function slowHandshake() {
  const release = deferred()
  const sent = []
  return {
    release: release.resolve,
    sent,
    kind: "fake",
    async send(message, options = {}) {
      sent.push(message.method)
      if (message.method === "initialize") {
        await new Promise((resolve, reject) => {
          release.promise.then(resolve)
          options.signal?.addEventListener("abort", () => {
            sent.push("cancelled")
            reject(new TransportError("AbortError"))
          })
        })
      }
      return "id" in message ? { jsonrpc: "2.0", id: message.id, result: { tools: [{ name: "a" }] } } : null
    },
    async close() {},
  }
}

test("one caller giving up on the handshake does not fail the others", async () => {
  const t = slowHandshake()
  const s = new McpSession(t)
  const controller = new AbortController()
  const first = assert.rejects(s.listTools({ signal: controller.signal }), abortedFetch)
  const second = s.listTools()
  controller.abort()
  await bounded(first)
  t.release()
  assert.equal((await bounded(second)).length, 1)
  assert.deepEqual(t.sent, ["initialize", "notifications/initialized", "tools/list"])
  assert.equal(getEventListeners(controller.signal, "abort").length, 0)
})

test("a caller that joins a handshake keeps its own timeout", async () => {
  const t = slowHandshake()
  const s = new McpSession(t)
  const first = s.listTools()
  await assert.rejects(bounded(s.listTools({ timeoutSeconds: 0.02 })), /initialize timed out/)
  t.release()
  assert.equal((await bounded(first)).length, 1)
})

// A timer longer than 2^31-1 ms fires at once in Node and in browsers.
for (const timeoutSeconds of [Infinity, 30 * 24 * 3600]) {
  test(`a wait of ${timeoutSeconds} s does not end at once`, async () => {
    const t = slowHandshake()
    const s = new McpSession(t)
    const listed = s.listTools({ timeoutSeconds })
    const slowFetch = async (_url, { signal }) => {
      await new Promise((resolve) => setTimeout(resolve, 30))
      signal.throwIfAborted()
      return { status: 200, ok: true, headers: { get: () => null }, text: async () => '{"jsonrpc":"2.0","id":1,"result":{}}' }
    }
    const http = new McpHttpTransport({ url: "http://127.0.0.1:1", fetch: slowFetch })
    const sent = http.send({ jsonrpc: "2.0", id: 1, method: "ping" }, { timeoutSeconds })
    setTimeout(t.release, 30)
    const [tools, reply] = await Promise.allSettled([bounded(listed), bounded(sent)])
    assert.equal(tools.value?.length, 1, `McpSession: ${tools.reason}`)
    assert.deepEqual(reply.value?.result, {}, `McpHttpTransport: ${reply.reason}`)
  })
}

test("a handshake nobody waits for any more is cancelled and can be retried", async () => {
  const t = slowHandshake()
  const s = new McpSession(t)
  await assert.rejects(bounded(s.listTools({ timeoutSeconds: 0.02 })), TransportError)
  assert.deepEqual(t.sent, ["initialize", "cancelled"])
  t.release()
  assert.equal((await bounded(s.listTools())).length, 1)
})

test("concurrent calls on an expired session initialize again once", async () => {
  const replies = [deferred(), deferred()]
  let session = 0
  const seen = []
  const fetch = async (_url, init) => {
    const m = JSON.parse(init.body)
    const reply = (status, result, minted) => ({
      status,
      ok: status < 300,
      headers: { get: () => minted ?? null },
      text: async () => (result ? JSON.stringify({ jsonrpc: "2.0", id: m.id, result }) : ""),
    })
    seen.push(m.method)
    if (m.method === "initialize") return reply(200, {}, `s${++session}`)
    if (!("id" in m)) return reply(202)
    if (init.headers["mcp-session-id"] !== "s1") return reply(200, { tools: [{ name: "a" }] })
    await replies.shift().promise
    return reply(404)
  }
  const [early, late] = replies
  const s = new McpSession(new McpHttpTransport({ url: "http://127.0.0.1:1", fetch }))
  await s.initialize()
  const first = s.listTools()
  const second = s.listTools()
  early.resolve()
  assert.equal((await bounded(first)).length, 1)
  late.resolve() // the old session's 404 arrives after the new session started
  assert.equal((await bounded(second)).length, 1)
  assert.equal(seen.filter((m) => m === "initialize").length, 2)
  assert.equal(s.transport.sessionId, "s2")
})

test("a logged or serialized MCP client does not show the bearer", async () => {
  await withMcpServer(async (url) => {
    const s = new McpSession(new McpHttpTransport({ url, token: "daemon-token" }))
    await s.initialize()
    const shown = inspect(s, { depth: 9 }) + JSON.stringify(s)
    assert.doesNotMatch(shown, /daemon-token|sess-1/)
  })
})

test("a failed MCP request does not put a credential in its error", async () => {
  const message = { jsonrpc: "2.0", id: 1, method: "initialize" }
  // fetch quotes the header it refuses (a token pasted with a line break), and a URL with a password.
  for (const options of [
    { url: "http://127.0.0.1:9", token: "secret-1\nsecret-2\n" },
    { url: "https://user:secret-1@secret-2@127.0.0.1:9" },
  ]) {
    await assert.rejects(new McpHttpTransport(options).send(message), (e) => {
      assert.ok(e instanceof TransportError)
      assert.match(e.message, /initialize: the daemon at https?:.*127\.0\.0\.1:9\/mcp did not answer/)
      assert.doesNotMatch(inspect(e, { depth: 9 }), /secret-/)
      return true
    })
  }
})

test("closing an MCP client gives up on a daemon that does not answer", async (t) => {
  const deleting = deferred()
  const fetch = (_url, init) => {
    if (init.method === "DELETE") {
      deleting.resolve()
      return new Promise((_, reject) => init.signal?.addEventListener("abort", () => reject(init.signal.reason)))
    }
    return Promise.resolve({ status: 200, ok: true, headers: { get: () => "s1" }, text: async () => "" })
  }
  const client = new McpHttpTransport({ url: "http://127.0.0.1:1", fetch })
  await client.send({ jsonrpc: "2.0", id: 1, method: "initialize" })
  const realTimeout = setTimeout
  t.mock.timers.enable({ apis: ["setTimeout"] })
  const closed = client.close()
  await deleting.promise
  t.mock.timers.tick(5_000)
  await Promise.race([
    closed,
    new Promise((_, reject) => realTimeout(() => reject(new Error("close() is still waiting")), 1000).unref()),
  ])
})

/** A loopback stand-in for the daemon's `/mcp`. */
async function withMcpServer(body, reply) {
  const seen = []
  const server = createServer(async (req, res) => {
    const chunks = []
    for await (const c of req) chunks.push(c)
    const text = Buffer.concat(chunks).toString("utf8")
    seen.push({ method: req.method, url: req.url, auth: req.headers.authorization, session: req.headers["mcp-session-id"], text })
    if (req.headers.authorization !== "Bearer daemon-token") {
      res.writeHead(401).end("no")
      return
    }
    if (req.method === "DELETE") {
      res.writeHead(200).end()
      return
    }
    const m = JSON.parse(text)
    if (m.method === "initialize") {
      res.writeHead(200, { "content-type": "application/json", "mcp-session-id": "sess-1" })
      res.end(JSON.stringify({ jsonrpc: "2.0", id: m.id, result: { serverInfo: { name: "cua-spaces", version: "0" } } }))
      return
    }
    if (req.headers["mcp-session-id"] !== "sess-1") {
      res.writeHead(404).end("unknown session")
      return
    }
    if (reply?.(m, res)) return
    if (!("id" in m)) {
      res.writeHead(202).end()
      return
    }
    res.writeHead(200, { "content-type": "application/json" })
    const result = m.method === "tools/list"
      ? { tools: [{ name: "list_spaces" }] }
      : { content: [{ type: "text", text: "ok" }], isError: false }
    res.end(JSON.stringify({ jsonrpc: "2.0", id: m.id, result }))
  })
  await new Promise((r) => server.listen(0, "127.0.0.1", r))
  try {
    return await body(`http://127.0.0.1:${server.address().port}`, seen)
  } finally {
    server.closeAllConnections()
    await new Promise((r) => server.close(r))
  }
}

test("McpHttpTransport sends the bearer, keeps the session id, and ends it on close", async () => {
  await withMcpServer(async (url, seen) => {
    const t = new McpHttpTransport({ url, token: "daemon-token" })
    const s = new McpSession(t)
    assert.equal(await s.callText("list_spaces"), "ok")
    assert.equal(t.sessionId, "sess-1")
    await s.close()
    assert.deepEqual(seen.map((r) => r.method), ["POST", "POST", "POST", "DELETE"])
    assert.ok(seen.every((r) => r.url === "/mcp" && r.auth === "Bearer daemon-token"))
    assert.deepEqual(seen.slice(1).map((r) => r.session), ["sess-1", "sess-1", "sess-1"])
  })
})

test("McpHttpTransport reports a refused bearer as a 401 TransportError", async () => {
  await withMcpServer(async (url) => {
    const s = new McpSession(new McpHttpTransport({ url, token: "wrong" }))
    await assert.rejects(s.listTools(), (e) => e instanceof TransportError && e.code === 401)
  })
})

function deferred() {
  let resolve
  const promise = new Promise((r) => { resolve = r })
  return { promise, resolve }
}

// Only an external bound: expiry fails the test, it never aborts the SDK call
// or supplies a reply. withMcpServer destroys sockets on every exit path.
async function bounded(promise) {
  let timer
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error("test watchdog: SDK wait did not settle")), 1500)
      }),
    ])
  } finally {
    clearTimeout(timer)
  }
}

const abortedFetch = (error) => error instanceof TransportError && /AbortError/.test(error.message)
const abortedBody = (error) => error?.name === "AbortError"

test("McpHttpTransport rejects a pre-aborted listTools without sending it", async () => {
  await withMcpServer(async (url, seen) => {
    const s = new McpSession(new McpHttpTransport({ url, token: "daemon-token" }))
    await s.initialize()
    const controller = new AbortController()
    controller.abort()
    await assert.rejects(bounded(s.listTools({ signal: controller.signal })), abortedFetch)
    assert.equal(seen.filter((r) => JSON.parse(r.text).method === "tools/list").length, 0)
    assert.equal(getEventListeners(controller.signal, "abort").length, 0)
  })
})

test("McpHttpTransport aborts listTools while waiting for response headers", async () => {
  const requested = deferred()
  await withMcpServer(async (url) => {
    const s = new McpSession(new McpHttpTransport({ url, token: "daemon-token" }))
    await s.initialize()
    const controller = new AbortController()
    const rejected = assert.rejects(bounded(s.listTools({ signal: controller.signal })), abortedFetch)
    await bounded(requested.promise)
    controller.abort()
    await rejected
    assert.equal(getEventListeners(controller.signal, "abort").length, 0)
  }, (m) => {
    if (m.method !== "tools/list") return false
    requested.resolve()
    return true // Keep both headers and body held until fixture cleanup.
  })
})

for (const mode of ["caller abort", "timeout"]) {
  test(`McpHttpTransport keeps ${mode} active through a partial response body`, async () => {
    const headersReceived = deferred()
    let observeReplies = false
    let released = false
    let releaseBody
    await withMcpServer(async (url) => {
      // Observe headers from the actual native fetch, without replacing its
      // response, body reader, signal handling or errors. This makes the
      // header/body boundary deterministic; there is no mock fetch.
      const transport = new McpHttpTransport({ url, token: "daemon-token", fetch: async (...args) => {
        const response = await globalThis.fetch(...args)
        if (observeReplies) headersReceived.resolve()
        return response
      } })
      const s = new McpSession(transport)
      await s.initialize()
      observeReplies = true
      const controller = new AbortController()
      const options = mode === "caller abort"
        ? { signal: controller.signal }
        : { timeoutSeconds: 0.2, signal: controller.signal }
      const call = mode === "caller abort"
        ? s.listTools(options)
        : s.callText("list_spaces", {}, options)
      const rejected = assert.rejects(bounded(call), abortedBody)
      await bounded(headersReceived.promise)
      if (mode === "caller abort") controller.abort()
      await rejected
      assert.equal(released, false, "must reject before the server finishes its body")
      assert.equal(getEventListeners(controller.signal, "abort").length, 0)
      releaseBody()
    }, (m, res) => {
      if (!("id" in m)) return false
      const result = m.method === "tools/list"
        ? { tools: [{ name: "list_spaces" }] }
        : { content: [{ type: "text", text: "ok" }], isError: false }
      const text = JSON.stringify({ jsonrpc: "2.0", id: m.id, result })
      res.writeHead(200, { "content-type": "application/json" })
      res.write(text.slice(0, 15))
      releaseBody = () => {
        released = true
        res.end(text.slice(15))
      }
      // The valid remainder is released only after the SDK rejection is
      // asserted. The watchdog can only fail; cleanup destroys sockets.
      return true
    })
  })
}

test("McpHttpTransport succeeds with cancellation options and removes the listener", async () => {
  await withMcpServer(async (url) => {
    const s = new McpSession(new McpHttpTransport({ url, token: "daemon-token" }))
    await s.initialize()
    const controller = new AbortController()
    const options = { timeoutSeconds: 1, signal: controller.signal }
    assert.deepEqual((await s.listTools(options)).map((t) => t.name), ["list_spaces"])
    assert.equal(await s.callText("list_spaces", {}, options), "ok")
    assert.equal(getEventListeners(controller.signal, "abort").length, 0)
    controller.abort()
    assert.equal(await s.callText("list_spaces"), "ok")
  })
})

test("McpHttpTransport reinitializes once after a real HTTP 404", async () => {
  let expired = true
  await withMcpServer(async (url, seen) => {
    const s = new McpSession(new McpHttpTransport({ url, token: "daemon-token" }))
    assert.deepEqual((await s.listTools()).map((t) => t.name), ["list_spaces"])
    assert.deepEqual(seen.map((r) => JSON.parse(r.text).method), [
      "initialize", "notifications/initialized", "tools/list",
      "initialize", "notifications/initialized", "tools/list",
    ])
  }, (m, res) => {
    if (m.method !== "tools/list" || !expired) return false
    expired = false
    res.writeHead(404).end("unknown session")
    return true
  })
})

test("McpHttpTransport maps an accepted notification with a body to null", async () => {
  await withMcpServer(async (url) => {
    const transport = new McpHttpTransport({ url, token: "daemon-token" })
    const s = new McpSession(transport)
    await s.initialize()
    const controller = new AbortController()
    assert.equal(await transport.send({ jsonrpc: "2.0", method: "notifications/test" }, {
      signal: controller.signal, timeoutSeconds: 1,
    }), null)
    assert.equal(getEventListeners(controller.signal, "abort").length, 0)
  }, (m, res) => {
    if (m.method !== "notifications/test") return false
    res.writeHead(202).end("accepted")
    return true
  })
})

for (const status of [301, 302, 303, 307, 308]) {
  test(`McpHttpTransport does not follow a ${status}`, async () => {
    const elsewhere = []
    const other = createServer((req, res) => {
      elsewhere.push(req.url)
      res.writeHead(200, { "content-type": "application/json" }).end("{}")
    })
    await new Promise((r) => other.listen(0, "127.0.0.1", r))
    try {
      // Same origin and another one, on a call that carries the session id.
      for (const location of ["/other", `http://127.0.0.1:${other.address().port}/mcp`]) {
        await withMcpServer(async (url, seen) => {
          const t = new McpHttpTransport({ url, token: "daemon-token" })
          const s = new McpSession(t)
          await s.initialize()
          await assert.rejects(
            s.listTools(),
            (e) => e instanceof TransportError && e.code === status && /redirect, which is not followed/.test(e.message),
          )
          assert.equal(t.sessionId, "sess-1")
          assert.ok(seen.every((r) => r.url === "/mcp"), JSON.stringify(seen.map((r) => r.url)))
        }, (m, res) => {
          if (m.method !== "tools/list") return false
          res.writeHead(status, { location }).end()
          return true
        })
      }
      assert.deepEqual(elsewhere, [])
    } finally {
      other.closeAllConnections()
      await new Promise((r) => other.close(r))
    }
  })
}

test("McpHttpTransport does not follow a redirect when it ends the session", async () => {
  const seen = []
  const server = createServer((req, res) => {
    seen.push(`${req.method} ${req.url}`)
    req.resume()
    if (req.method === "DELETE") return res.writeHead(307, { location: "/other" }).end()
    res.writeHead(200, { "content-type": "application/json", "mcp-session-id": "sess-1" })
    res.end(JSON.stringify({ jsonrpc: "2.0", id: 1, result: {} }))
  })
  await new Promise((r) => server.listen(0, "127.0.0.1", r))
  try {
    const t = new McpHttpTransport({ url: `http://127.0.0.1:${server.address().port}`, token: "daemon-token" })
    await t.send({ jsonrpc: "2.0", id: 1, method: "initialize" })
    await t.close()
    assert.deepEqual(seen, ["POST /mcp", "DELETE /mcp"])
  } finally {
    server.closeAllConnections()
    await new Promise((r) => server.close(r))
  }
})

test("McpHttpTransport refuses redirects from an injected fetch too", async () => {
  const reply = { status: 200, ok: true, headers: { get: () => null }, text: async () => '{"jsonrpc":"2.0","id":1,"result":{}}' }
  const message = { jsonrpc: "2.0", id: 1, method: "ping" }
  // A browser's opaque reply, and a fetch that followed the redirect anyway.
  for (const fake of [{ ...reply, status: 0, ok: false, type: "opaqueredirect" }, { ...reply, redirected: true }]) {
    const inits = []
    const t = new McpHttpTransport({ url: "http://127.0.0.1:1", fetch: async (_url, init) => (inits.push(init), fake) })
    await assert.rejects(t.send(message), (e) => e instanceof TransportError && /redirect/.test(e.message))
    assert.deepEqual(inits.map((i) => i.redirect), ["manual"])
  }
  const t = new McpHttpTransport({ url: "http://127.0.0.1:1", fetch: async () => reply })
  assert.deepEqual((await t.send(message)).result, {})
})

test("McpHttpTransport takes a bearer only for https or a loopback host", async () => {
  const seen = []
  const fetch = async (url) => {
    seen.push(url)
    return { status: 200, ok: true, headers: { get: () => null }, text: async () => '{"jsonrpc":"2.0","id":1,"result":{}}' }
  }
  const ping = { jsonrpc: "2.0", id: 1, method: "ping" }
  for (const url of [
    "http://daemon.example.com:5123",
    "http://192.0.2.5:5123/mcp",
    "http://0.0.0.0:5123",
    "http://localhost.example.com",
    "http://127.0.0.1.example.com",
    "http://127.0.0.1@example.com",
    "ws://127.0.0.1:5123",
    "/daemon",
  ]) {
    assert.throws(
      () => new McpHttpTransport({ url, token: "daemon-token", fetch }),
      (e) => e instanceof TransportError && !e.message.includes("daemon-token"),
      url,
    )
  }
  assert.deepEqual(seen, [])
  for (const url of ["http://127.0.0.1:5123", "http://localhost:5123", "http://[::1]:5123", "https://daemon.example.com"]) {
    await new McpHttpTransport({ url, token: "daemon-token", fetch }).send(ping)
    assert.equal(seen.pop(), `${url}/mcp`)
  }
  // The rule is about the bearer: without one, any URL still works.
  await new McpHttpTransport({ url: "http://daemon.example.com", fetch }).send(ping)
  assert.deepEqual(seen, ["http://daemon.example.com/mcp"])
})

// -- host presentation ------------------------------------------------------

async function withControlServer(handler, body) {
  const requests = []
  const server = createServer(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    requests.push({ path: req.url, auth: req.headers.authorization, body: Buffer.concat(chunks).toString("utf8") })
    handler(req, res)
  })
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve))
  const token = "control-token"
  const dir = mkdtempSync(join(tmpdir(), "cua-control-"))
  const controlFile = join(dir, "spaces-control.json")
  writeFileSync(controlFile, JSON.stringify({ port: server.address().port, token }))
  try {
    return await body({ controlFile, requests, token })
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
}

const ok = (req, res) => {
  res.writeHead(200, { "content-type": "application/json" })
  res.end('{"ok":true}')
}

test("no control file means the app is not running, and that is said plainly", async () => {
  const host = new HostPresentation({ controlFile: "/nonexistent/spaces-control.json" })
  assert.equal(await host.available(), false)
  await assert.rejects(
    () => host.pin("space://local/vm"),
    (error) => isSpacesError(error, "host_unavailable") && /does not appear to be running/.test(error.message),
  )
})

test("a malformed control file is a protocol error, not a silent fallback", async () => {
  const path = join(mkdtempSync(join(tmpdir(), "cua-control-")), "spaces-control.json")
  writeFileSync(path, '{"port":"not a number"}')
  await assert.rejects(() => readControlEndpoint(path), (e) => isSpacesError(e, "protocol"))
  writeFileSync(path, "not json at all")
  await assert.rejects(() => readControlEndpoint(path), (e) => isSpacesError(e, "protocol"))
})

test("a malformed control file never puts its token in the error", async () => {
  const path = join(mkdtempSync(join(tmpdir(), "cua-control-")), "spaces-control.json")
  for (const text of ['{"token":"s3cret","port":1', 's3cret', '{"port":70000,"token":"s3cret"}', "null"]) {
    writeFileSync(path, text)
    await assert.rejects(
      () => readControlEndpoint(path),
      (e) => isSpacesError(e, "protocol") && !inspect(e, { depth: 9 }).includes("s3cret"),
      text,
    )
  }
})

const stream = { spaceId: "local:vm", windowId: "w1", rcdpToken: "rcdp-secret" }

test("a control server's refusal is not read as an acknowledgement", async () => {
  for (const reply of ['{"ok":false}', '{"error":"not \\"ok\\""}', '{"active":false}', '"ok"', "null"]) {
    await withControlServer((_req, res) => res.end(reply), async ({ controlFile }) => {
      await assert.rejects(
        () => new HostPresentation({ controlFile }).streamWindow(stream),
        (e) => isSpacesError(e, "protocol") && /unproven/.test(e.message),
        reply,
      )
    })
  }
})

test("a control server's redirect is not followed with the rcdp token", async () => {
  await withControlServer(ok, async (elsewhere) => {
    const { port } = JSON.parse(readFileSync(elsewhere.controlFile, "utf8"))
    const redirect = (_req, res) => res.writeHead(307, { location: `http://127.0.0.1:${port}/steal` }).end()
    await withControlServer(redirect, async ({ controlFile }) => {
      await assert.rejects(
        () => new HostPresentation({ controlFile }).streamWindow(stream),
        (e) => isSpacesError(e, "http") && e.status === 307,
      )
    })
    assert.deepEqual(elsewhere.requests, [])
  })
})

test("a control server that never answers is a timeout", async (t) => {
  await withControlServer(ok, async ({ controlFile }) => {
    let bound
    t.mock.method(AbortSignal, "timeout", (ms) => {
      bound = ms
      return AbortSignal.abort(new DOMException("timed out", "TimeoutError"))
    })
    const fetch = (_url, init) =>
      init.signal ? Promise.reject(init.signal.reason) : Promise.reject(new Error("no deadline"))
    await assert.rejects(
      () => new HostPresentation({ controlFile, fetch }).pin("local:vm"),
      (e) => isSpacesError(e, "timeout") && /30 s/.test(e.message),
    )
    assert.equal(bound, 30_000)
  })
})

test("a control server's endless reply is refused", async () => {
  let sent = 0
  const endless = new ReadableStream({
    pull(controller) {
      if (++sent > 64) controller.close()
      else controller.enqueue(new Uint8Array(1 << 16).fill(32))
    },
  })
  await withControlServer(ok, async ({ controlFile }) => {
    const host = new HostPresentation({ controlFile, fetch: async () => new Response(endless) })
    await assert.rejects(() => host.pin("local:vm"), (e) => isSpacesError(e, "protocol") && /more than/.test(e.message))
  })
  assert.ok(sent < 32, `read ${sent} chunks`)
})

test("pin sends the bearer the app wrote and the space id", async () => {
  await withControlServer(ok, async ({ controlFile, requests, token }) => {
    const host = new HostPresentation({ controlFile })
    assert.equal(await host.available(), true)
    await host.pin("space://local/cua-space-abc")
    await host.pin("local:legacy")
    assert.equal(requests.length, 2)
    assert.equal(requests[0].path, "/pip/pin")
    assert.equal(requests[0].auth, `Bearer ${token}`)
    assert.deepEqual(JSON.parse(requests[0].body), { space_id: "space://local/cua-space-abc" })
  })
})

test("a non-local id is refused here rather than sent for the app to reject with 400", async () => {
  await withControlServer(ok, async ({ controlFile, requests }) => {
    const host = new HostPresentation({ controlFile })
    for (const call of [
      () => host.pin("space://cloud/claim"),
      () => host.openViewer("cloud:claim"),
      () => host.streamWindow({ spaceId: "space://direct/h:1", windowId: "w", rcdpToken: "t" }),
    ]) {
      await assert.rejects(call, (e) => isSpacesError(e, "usage") && /local:<vm>/.test(e.message))
    }
    assert.equal(requests.length, 0, "nothing should have been sent")
  })
})

test("streamWindow requires a freshly-read token", async () => {
  await withControlServer(ok, async ({ controlFile }) => {
    const host = new HostPresentation({ controlFile })
    await assert.rejects(
      () => host.streamWindow({ spaceId: "local:vm", windowId: "w", rcdpToken: "" }),
      (e) => isSpacesError(e, "usage") && /rotates on every rcdpd restart/.test(e.message),
    )
  })
})

test("streamWindow passes the replica flag through", async () => {
  await withControlServer(ok, async ({ controlFile, requests }) => {
    await new HostPresentation({ controlFile }).streamWindow({
      spaceId: "local:vm",
      windowId: "w1",
      rcdpToken: "tok",
      appName: "Google Chrome",
      replica: true,
    })
    assert.deepEqual(JSON.parse(requests[0].body), {
      space_id: "local:vm",
      window_id: "w1",
      rcdp_token: "tok",
      app_name: "Google Chrome",
      title: "",
      replica: true,
    })
  })
})

test("an HTTP 200 without an acknowledgement is an unproven effect, not a success", async () => {
  const silent = (req, res) => {
    res.writeHead(200, { "content-type": "application/json" })
    res.end("{}")
  }
  await withControlServer(silent, async ({ controlFile }) => {
    await assert.rejects(
      () => new HostPresentation({ controlFile }).pin("local:vm"),
      (error) => isSpacesError(error, "protocol") && /unproven/.test(error.message),
    )
  })
})

test("a control-server error status surfaces with its status code", async () => {
  const bad = (req, res) => {
    res.writeHead(400, { "content-type": "application/json" })
    res.end('{"error":"space_id required"}')
  }
  await withControlServer(bad, async ({ controlFile }) => {
    await assert.rejects(
      () => new HostPresentation({ controlFile }).unpin("local:vm"),
      (error) => isSpacesError(error, "http") && error.status === 400,
    )
  })
})

test("a control server that has gone away reads as host_unavailable", async () => {
  const { controlFile } = await withControlServer(ok, async (context) => context)
  await assert.rejects(
    () => new HostPresentation({ controlFile }).pin("local:vm"),
    (error) => isSpacesError(error, "host_unavailable") && /may\s+have restarted/.test(error.message),
  )
})

// -- CUA_HOME ------------------------------------------------------------------

test("the control file lives under CUA_HOME, like the Rust core", async () => {
  assert.equal(cuaHome("/home/u", { CUA_HOME: "/tmp/cua-home" }), "/tmp/cua-home")
  assert.equal(cuaHome("/home/u/", {}), "/home/u/.cua")
  assert.equal(cuaHome("/home/u", { CUA_HOME: "" }), "/home/u/.cua")
  // readControlEndpoint without an explicit file reads $CUA_HOME, never ~/.cua.
  const home = mkdtempSync(join(tmpdir(), "cua-home-"))
  writeFileSync(join(home, "spaces-control.json"), JSON.stringify({ port: 4321, token: "t" }))
  const saved = process.env.CUA_HOME
  process.env.CUA_HOME = home
  try {
    const ep = await readControlEndpoint()
    assert.equal(ep.port, 4321)
  } finally {
    if (saved === undefined) delete process.env.CUA_HOME
    else process.env.CUA_HOME = saved
  }
})

// -- plan limit --------------------------------------------------------------

test("the relay's plan-limit refusal is a PlanLimitError with its numbers and the upgrade link", () => {
  const sentence = "You have 5 of 5 computers in use at once on Pro. Close one or upgrade to Teams."
  const native = Object.assign(new Error(`${sentence} Upgrade: https://app.cua.ai/buy/teams?from=plan_limit`), { tag: "Http" })
  const error = toSpacesError(native)
  assert.ok(error instanceof PlanLimitError)
  assert.ok(isSpacesError(error, "plan_limit"))
  assert.equal(error.message, sentence)
  assert.equal(error.kind, "sessions")
  assert.equal(error.plan, "pro")
  assert.equal(error.used, 5)
  assert.equal(error.limit, 5)
  assert.equal(error.status, 429)
  assert.equal(error.upgradeUrl, "https://app.cua.ai/buy/teams?from=plan_limit")
  assert.equal(error.cause, native)
})

test("the old live-sessions sentence from an older relay still reads", () => {
  const old = "You're using 5 of 5 live sessions on Pro. Close one or upgrade to Teams."
  const p = parsePlanLimit(`relay: ${old} Upgrade: https://app.cua.ai/buy/teams?from=plan_limit`)
  assert.deepEqual(p, {
    kind: "sessions",
    plan: "pro",
    used: 5,
    limit: 5,
    upgradeUrl: "https://app.cua.ai/buy/teams?from=plan_limit",
    message: old,
  })
})

test("remote hours on the free plan, with no link", () => {
  const p = parsePlanLimit("relay: You've used 20.5 of 20 remote hours this month on the free plan. Upgrade to Pro for more.")
  assert.deepEqual(p, {
    kind: "hours",
    plan: "free",
    used: 20.5,
    limit: 20,
    upgradeUrl: undefined,
    message: "You've used 20.5 of 20 remote hours this month on the free plan. Upgrade to Pro for more.",
  })
})

test("other errors are not plan limits", () => {
  assert.equal(parsePlanLimit("timed out"), undefined)
  const e = toSpacesError(Object.assign(new Error("http 500"), { tag: "Http" }))
  assert.ok(!(e instanceof PlanLimitError))
  assert.equal(e.code, "http")
})
