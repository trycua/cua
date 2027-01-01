// `@trycua/cua/spaces/routines`, `/groups` and `/presence`: the scheduler's
// clock, persistence and firing; group bounds, fan-out and attribution; the
// presence roster fold. Pure: no native library, no Space.
import assert from "node:assert/strict"
import { chmodSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"

import { routineFileStorage } from "../dist/spaces/routines-file.js"
import {
  RoutineStore,
  RoutineStoreError,
  isDue,
  isoSeconds,
  memoryStorage,
  nextFireDate,
  parseRoutines,
  routineTurnText,
  scheduleLabel,
} from "../dist/spaces/routines.js"
import { GROUP_MAX_BOTS, GroupChat, GroupChatError, GroupChatStore, canCreateGroup, frameGroupMessage } from "../dist/spaces/groups.js"
import { PRESENCE_PALETTE, PresenceRoster, agentIdentity, presenceColor, presenceTextColor, waitForPresence } from "../dist/spaces/presence.js"

const t0 = new Date(2026, 8, 25, 9, 30, 0) // local: Friday 25 September 2026, 9:30

class Runner {
  fired = []
  outcome = () => ({ kind: "started", runId: `run-${this.fired.length - 1}` })
  async fire(r) {
    this.fired.push(r)
    return this.outcome(r)
  }
}

test("schedules: next slot is strictly after the reference, in local time", () => {
  assert.equal(nextFireDate({ kind: "everyMinutes", minutes: 5 }, t0).getTime(), t0.getTime() + 300_000)
  assert.equal(nextFireDate({ kind: "everyMinutes", minutes: 0 }, t0), undefined)
  const daily = nextFireDate({ kind: "dailyAt", hour: 8, minute: 0 }, t0)
  assert.deepEqual([daily.getDate(), daily.getHours(), daily.getMinutes()], [26, 8, 0])
  const later = nextFireDate({ kind: "dailyAt", hour: 10, minute: 15 }, t0)
  assert.deepEqual([later.getDate(), later.getHours(), later.getMinutes()], [25, 10, 15])
  const exact = nextFireDate({ kind: "dailyAt", hour: 9, minute: 30 }, t0)
  assert.equal(exact.getDate(), 26, "a slot equal to the reference is not after it")
  // weekday 2 = Monday; 25 Sep 2026 is a Friday.
  const weekly = nextFireDate({ kind: "weeklyOn", weekday: 2, hour: 9, minute: 0 }, t0)
  assert.deepEqual([weekly.getDay(), weekly.getDate()], [1, 28])
  const sameDayLater = nextFireDate({ kind: "weeklyOn", weekday: 6, hour: 17, minute: 0 }, t0)
  assert.deepEqual([sameDayLater.getDay(), sameDayLater.getDate(), sameDayLater.getHours()], [5, 25, 17])
})

test("labels match the other SDKs", () => {
  assert.equal(scheduleLabel({ kind: "everyMinutes", minutes: 1 }), "Every minute")
  assert.equal(scheduleLabel({ kind: "everyMinutes", minutes: 15 }), "Every 15 minutes")
  assert.equal(scheduleLabel({ kind: "everyMinutes", minutes: 60 }), "Every hour")
  assert.equal(scheduleLabel({ kind: "everyMinutes", minutes: 120 }), "Every 2 hours")
  assert.equal(scheduleLabel({ kind: "dailyAt", hour: 0, minute: 5 }), "Every day at 12:05 AM")
  assert.equal(scheduleLabel({ kind: "weeklyOn", weekday: 2, hour: 13, minute: 0 }), "Every Monday at 1:00 PM")
  assert.equal(routineTurnText({ title: "Sweep", prompt: "Triage" }), "[routine] Sweep: Triage")
})

test("a routine is due once its first slot passes, measured from the last firing", () => {
  const r = { id: "a", botID: "b", title: "t", prompt: "p", schedule: { kind: "everyMinutes", minutes: 1 }, isEnabled: true, createdAt: isoSeconds(t0) }
  assert.equal(isDue(r, new Date(t0.getTime() + 59_000)), false)
  assert.equal(isDue(r, new Date(t0.getTime() + 60_000)), true)
  const fired = { ...r, lastFiredAt: isoSeconds(new Date(t0.getTime() + 600_000)) }
  assert.equal(isDue(fired, new Date(t0.getTime() + 630_000)), false)
  assert.equal(isDue({ ...r, isEnabled: false }, new Date(t0.getTime() + 3_600_000)), false)
})

test("the store fires what is due, once, and persists the firing", async () => {
  const storage = memoryStorage()
  const runner = new Runner()
  const store = new RoutineStore(storage, runner)
  const r = store.create({ botID: "inbox", title: "Sweep", prompt: "Triage", schedule: { kind: "everyMinutes", minutes: 1 }, now: t0 })
  assert.deepEqual(await store.tick(new Date(t0.getTime() + 30_000)), [])
  const wake = new Date(t0.getTime() + 12 * 3_600_000) // asleep overnight
  const fired = await store.tick(wake)
  assert.equal(fired.length, 1, "a backlog fires once, not once per missed slot")
  assert.equal(runner.fired[0].id, r.id)
  assert.deepEqual(await store.tick(wake), [])
  const reloaded = new RoutineStore(storage)
  const saved = reloaded.routine(r.id)
  assert.equal(saved.lastFiredAt, isoSeconds(wake))
  assert.equal(saved.lastRunID, "run-0")
  assert.equal(saved.lastOutcome, "started run run-0")
  assert.equal(reloaded.due(wake).length, 0)
})

test("a refusal uses the slot and is logged; no runner is a failure", async () => {
  const runner = new Runner()
  runner.outcome = () => ({ kind: "refused", reason: "mid-turn" })
  const store = new RoutineStore(memoryStorage(), runner)
  const r = store.create({ botID: "b", title: "T", prompt: "p", schedule: { kind: "everyMinutes", minutes: 1 }, now: t0 })
  const at = new Date(t0.getTime() + 61_000)
  const [rec] = await store.tick(at)
  assert.deepEqual(rec.firing, { kind: "refused", reason: "mid-turn" })
  assert.equal(store.routine(r.id).lastOutcome, "refused: mid-turn")
  assert.equal(store.due(at).length, 0)
  const bare = new RoutineStore(memoryStorage())
  const r2 = bare.create({ botID: "b", title: "T", prompt: "p", schedule: { kind: "everyMinutes", minutes: 1 } })
  assert.equal((await bare.fire(r2)).firing.kind, "failed")
})

test("the saved shape is the portable one; corrupt input is reported", () => {
  const storage = memoryStorage()
  const store = new RoutineStore(storage)
  store.create({ botID: "b", title: "T", prompt: "p", schedule: { kind: "weeklyOn", weekday: 2, hour: 9, minute: 0 }, now: t0 })
  const [row] = JSON.parse(storage.value)
  assert.deepEqual(Object.keys(row).sort(), ["botID", "createdAt", "id", "isEnabled", "prompt", "schedule", "title"])
  assert.match(row.createdAt, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/)
  // What the Swift app writes (JSONEncoder, iso8601, sorted keys).
  const swift = `[{"botID":"b","createdAt":"2026-09-25T09:30:00Z","id":"X","isEnabled":false,"lastFiredAt":"2026-09-25T10:30:00Z","prompt":"p","schedule":{"hour":8,"kind":"dailyAt","minute":0},"title":"T"}]`
  const [parsed] = parseRoutines(swift)
  assert.equal(parsed.isEnabled, false)
  assert.deepEqual(parsed.schedule, { kind: "dailyAt", hour: 8, minute: 0 })
  const bad = new RoutineStore(memoryStorage("{nope"))
  assert.equal(bad.routines.length, 0)
  assert.match(bad.log[0].firing.reason, /could not be read/)
})

test("the scheduler loop fires a due routine without being ticked by hand", async () => {
  const runner = new Runner()
  const store = new RoutineStore(memoryStorage(), runner)
  store.create({ botID: "b", title: "T", prompt: "p", schedule: { kind: "everyMinutes", minutes: 1 }, now: new Date(Date.now() - 61_000) })
  store.startScheduler(20)
  for (let i = 0; i < 100 && runner.fired.length === 0; i++) await new Promise((r) => setTimeout(r, 10))
  await new Promise((r) => setTimeout(r, 80))
  store.stopScheduler()
  assert.equal(runner.fired.length, 1)
  assert.equal(store.isSchedulerRunning, false)
})

// The list all three SDKs are tested with: two routines (one with fields of a
// newer SDK) and one entry whose schedule this version does not know.
const preservation = readFileSync(new URL("../../crates/cua-spaces/assets/routines-preservation.json", import.meta.url), "utf8")
const everyMinute = { kind: "everyMinutes", minutes: 1 }
const input = { botID: "inbox", title: "New", prompt: "p", schedule: everyMinute, now: t0 }
const code = (c) => (e) => e instanceof RoutineStoreError && e.code === c
const settled = () => new Promise((r) => setTimeout(r, 30))

/** Runs `fn` with the path of a routines file in a directory of its own. */
async function withFile(text, fn) {
  const dir = mkdtempSync(join(tmpdir(), "cua-routines-"))
  const file = join(dir, "routines.json")
  if (text !== undefined) writeFileSync(file, text)
  try {
    return await fn(file, dir)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

test("every change keeps the entries and fields this version does not know", () =>
  withFile(preservation, async (file) => {
    const before = JSON.parse(preservation)
    // The source text, digits past 2^53 included.
    const unknown = preservation.slice(preservation.lastIndexOf('{\n    "id"'), preservation.lastIndexOf("}") + 1)
    const store = new RoutineStore(routineFileStorage(file), new Runner())
    assert.deepEqual(store.routines.map((r) => r.title), ["Morning sweep", "Weekly report"])
    assert.match(store.log[0].firing.reason, /1 saved entry this version cannot read/)

    const added = store.create(input)
    let saved = readFileSync(file, "utf8")
    assert.deepEqual(JSON.parse(saved).slice(0, 3), before)
    assert.equal(JSON.parse(saved)[3].id, added.id)
    assert.ok(saved.includes(unknown), saved)

    const [sweep, report] = before
    store.setEnabled(report.id, true)
    store.update({ ...store.routine(sweep.id), title: "Sweep", schedule: { kind: "dailyAt", hour: 7, minute: 5 } })
    await store.fire(added, t0)
    store.delete(added.id)
    saved = readFileSync(file, "utf8")
    assert.deepEqual(JSON.parse(saved), [
      { ...sweep, title: "Sweep", schedule: { ...sweep.schedule, hour: 7, minute: 5 } },
      { ...report, isEnabled: true },
      before[2],
    ])
    assert.ok(saved.includes(unknown) && saved.includes("9007199254740993"), saved)
    // A different kind of schedule leaves nothing of the old one.
    store.update({ ...store.routine(sweep.id), schedule: everyMinute })
    assert.deepEqual(JSON.parse(readFileSync(file, "utf8"))[0].schedule, everyMinute)
  }))

test("a file that cannot be read refuses every change and is left as it is", () =>
  withFile(undefined, (file) => {
    const id = JSON.parse(preservation)[0].id
    const change = [(s) => s.create(input), (s) => s.update({ ...JSON.parse(preservation)[0] }), (s) => s.setEnabled(id, false), (s) => s.delete(id), (s) => s.save()]
    const bad = [preservation.slice(0, -20), '{"version":2,"routines":[]}', Buffer.from([0x5b, 0x22, 0xff, 0x22, 0x5d])]
    for (const bytes of bad) {
      writeFileSync(file, bytes)
      const store = new RoutineStore(routineFileStorage(file))
      assert.match(store.log[0].firing.reason, /could not be read/)
      for (const c of change) assert.throws(() => c(store), code("unreadable"))
      assert.deepEqual(readFileSync(file), Buffer.from(bytes))
      assert.deepEqual(store.routines, [])
      // Repaired: the same store works again.
      writeFileSync(file, preservation)
      store.create(input)
      assert.equal(JSON.parse(readFileSync(file, "utf8")).length, 4)
      // Damaged after it was read: still not written over.
      writeFileSync(file, bytes)
      for (const c of change) assert.throws(() => c(store), code("unreadable"))
      assert.deepEqual(readFileSync(file), Buffer.from(bytes))
    }
    // Any read error but "no such file".
    const denied = { load: () => { throw new Error("EACCES") }, save: () => assert.fail("saved") }
    assert.throws(() => new RoutineStore(denied).create(input), code("unreadable"))
  }))

test("the file is written whole and private, and a missing one is a first run", () =>
  withFile(undefined, (_, dir) => {
    const file = join(dir, "new", "deep", "routines.json")
    const store = new RoutineStore(routineFileStorage(file))
    assert.deepEqual([store.routines, store.log], [[], []])
    store.create(input)
    store.create(input)
    assert.deepEqual(readdirSync(join(dir, "new", "deep")), ["routines.json"])
    if (process.platform !== "win32") {
      assert.equal(statSync(file).mode & 0o777, 0o600)
      assert.equal(statSync(join(dir, "new", "deep")).mode & 0o777, 0o700)
      chmodSync(file, 0o644)
      store.create(input)
      assert.equal(statSync(file).mode & 0o777, 0o600)
    }
  }))

test("a failed save is thrown and changes nothing; another writer's changes are kept", () => {
  const storage = memoryStorage()
  const store = new RoutineStore(storage)
  const r = store.create(input)
  const text = storage.value
  const save = storage.save
  storage.save = () => {
    throw new Error("disk full")
  }
  for (const c of [() => store.create(input), () => store.delete(r.id), () => store.setEnabled(r.id, false), () => store.update({ ...r, title: "x" })]) {
    assert.throws(c, (e) => code("save")(e) && /disk full/.test(e.message))
  }
  assert.deepEqual(store.routines, [r])
  assert.equal(storage.value, text)
  storage.save = save
  assert.throws(() => store.create({ ...input, schedule: { kind: "everyMinutes", minutes: 1.5 } }), code("invalid"))
  const other = new RoutineStore(storage).create({ ...input, title: "Other process" })
  const mine = store.create(input)
  assert.deepEqual(JSON.parse(storage.value).map((x) => x.id), [r.id, other.id, mine.id])
})

test("the claim is saved before the runner is called, and never fires twice", async () => {
  const storage = memoryStorage()
  const at = new Date(t0.getTime() + 61_000)
  let calls = 0
  const crashed = new RoutineStore(storage, {
    fire: (r) => {
      calls++
      const [saved] = JSON.parse(storage.value)
      assert.equal(saved.lastFiredAt, isoSeconds(at))
      assert.equal(saved.lastClaimID, r.lastClaimID)
      assert.ok(r.lastClaimID)
      return new Promise(() => {}) // the process dies here
    },
  })
  crashed.fireTimeoutSeconds = 1 // the abandoned timer ends with the test
  const r = crashed.create(input)
  void crashed.tick(at)
  await settled()
  assert.equal(calls, 1)
  const runner = new Runner()
  const restarted = new RoutineStore(storage, runner)
  assert.equal(restarted.routine(r.id).lastOutcome, "starting")
  assert.deepEqual(await restarted.tick(at), [])
  // Saving a copy from before the firing does not bring the slot back.
  restarted.update({ ...r, title: "Edited" })
  assert.equal(restarted.routine(r.id).title, "Edited")
  assert.deepEqual(await restarted.tick(at), [])
  // Two stores that both think it is due: one fires.
  const later = new Date(at.getTime() + 61_000)
  const twin = new RoutineStore(storage, runner)
  assert.equal(twin.due(later).length, 1)
  const fired = (await Promise.all([restarted.tick(later), twin.tick(later)])).flat()
  assert.equal(fired.length, 1)
  assert.equal(runner.fired.length, 1)
  // No claim, no firing.
  storage.save = () => {
    throw new Error("disk full")
  }
  const [failed] = await twin.tick(new Date(later.getTime() + 61_000))
  assert.match(failed.firing.reason, /not started: .*disk full/)
  assert.equal(runner.fired.length, 1)
  assert.equal((await twin.fire({ ...r, id: "gone" })).firing.reason, "there is no such routine")
})

test("a stuck routine times out, holds up no other Bot, and does not overlap itself", async () => {
  let release
  let aborted = false
  const seen = []
  const store = new RoutineStore(memoryStorage(), {
    fire: (r, signal) => {
      seen.push(r.title)
      if (r.title !== "Stuck") return Promise.resolve({ kind: "started", runId: `run-${r.title}` })
      signal.addEventListener("abort", () => (aborted = true))
      return new Promise((resolve) => (release = () => resolve({ kind: "started", runId: "run-late" })))
    },
  })
  store.fireTimeoutSeconds = 60
  const stuck = store.create({ ...input, title: "Stuck", timeoutSeconds: 1 })
  assert.equal(JSON.parse(store.storage.load())[0].timeoutSeconds, 1)
  store.create({ ...input, title: "Same Bot" })
  const other = store.create({ ...input, title: "Other", botID: "sales" })
  const at = new Date(t0.getTime() + 61_000)
  const tick = store.tick(at)
  await settled()
  assert.equal(store.routine(other.id).lastRunID, "run-Other", "another Bot is not held up")
  assert.deepEqual(seen, ["Stuck", "Other"])
  const fired = await tick
  assert.deepEqual(seen, ["Stuck", "Other", "Same Bot"])
  assert.deepEqual(fired.find((f) => f.title === "Stuck").firing, { kind: "failed", reason: "timed out after 1 s" })
  assert.ok(aborted)
  assert.equal(store.routine(stuck.id).lastOutcome, "failed: timed out after 1 s")
  assert.equal((await store.fire(store.routine(stuck.id), at)).firing.kind, "refused")
  assert.equal(seen.filter((t) => t === "Stuck").length, 1)
  release()
  await settled()
  assert.equal(store.routine(stuck.id).lastRunID, "run-late", "a late start is recorded")
})

test("stop and start during a tick leave one loop, and a stopped loop starts nothing", async () => {
  let release
  const seen = []
  const store = new RoutineStore(memoryStorage(), {
    fire: (r) => {
      seen.push(r.title)
      return new Promise((resolve) => (release = () => resolve({ kind: "started", runId: "x" })))
    },
  })
  store.create({ ...input, title: "A" })
  store.create({ ...input, title: "B" })
  let ticks = 0
  const at = new Date(t0.getTime() + 61_000)
  const clock = () => {
    ticks++
    return at
  }
  store.startScheduler(40, clock)
  await settled()
  assert.deepEqual(seen, ["A"])
  store.stopScheduler()
  assert.equal(store.isSchedulerRunning, false)
  release()
  await settled()
  assert.deepEqual(seen, ["A"], "nothing new fires once stopped")
  // Restart three times while B is being fired: one loop goes on.
  store.startScheduler(40, clock)
  await settled()
  assert.deepEqual(seen, ["A", "B"])
  for (let i = 0; i < 3; i++) store.startScheduler(40, clock)
  release()
  await settled()
  ticks = 0
  await new Promise((r) => setTimeout(r, 400))
  assert.ok(ticks >= 2 && ticks <= 11, `${ticks} ticks in 400 ms at one per 40 ms`)
  store.stopScheduler()
  ticks = 0
  await new Promise((r) => setTimeout(r, 100))
  assert.equal(ticks, 0)
})

test("a failing subscriber neither undoes a change nor crashes the process", async (t) => {
  const unhandled = []
  const onUnhandled = (e) => unhandled.push(e)
  process.on("unhandledRejection", onUnhandled)
  t.after(() => process.off("unhandledRejection", onUnhandled))
  let release
  const store = new RoutineStore(memoryStorage(), { fire: () => new Promise((resolve) => (release = resolve)) })
  store.fireTimeoutSeconds = 0.02
  let told = 0
  store.subscribe(() => {
    throw new Error("broken view")
  })
  store.subscribe(() => told++)
  store.create({ botID: "bot", title: "A", prompt: "p", schedule: { kind: "everyMinutes", minutes: 1 }, now: t0 })
  assert.equal(told, 1, "the other subscribers still hear of it")
  assert.equal(store.routines.length, 1)
  const fired = await store.tick(new Date(t0.getTime() + 61_000))
  assert.deepEqual(fired.map((f) => f.firing.kind), ["failed"])
  // The runner answers after its time limit: nobody awaits this any more.
  release({ kind: "started", runId: "late" })
  await new Promise((r) => setTimeout(r, 20))
  assert.deepEqual(unhandled, [])
  assert.equal(store.routines[0].lastRunID, "late")
  assert.ok(store.log.some((l) => l.firing.kind === "failed" && /broken view/.test(l.firing.reason)))
})

class Messenger {
  delivered = []
  replies = new Map()
  busy = new Set()
  refuse = new Set()
  names = { ada: "Ada", bo: "Bo", cy: "Cy" }
  async deliver(text, botID) {
    this.delivered.push({ text, botID })
    return this.refuse.has(botID) ? { botID, accepted: false, reason: "mid-turn" } : { botID, accepted: true, reason: "delivered" }
  }
  async latestReply(botID) {
    return this.replies.get(botID)
  }
  isWorking(botID) {
    return this.busy.has(botID)
  }
  displayName(botID) {
    return this.names[botID] ?? botID
  }
}

test("group bounds: 2..6, deduplicated, enforced on every mutation", () => {
  assert.throws(() => new GroupChat("x", ["ada"]), (e) => e instanceof GroupChatError && e.code === "tooFewBots")
  assert.throws(() => new GroupChat("x", ["a", "b", "c", "d", "e", "f", "g"]), (e) => e.code === "tooManyBots")
  assert.throws(() => new GroupChat("x", ["ada", "ada"]), (e) => e.code === "tooFewBots")
  assert.equal(canCreateGroup(["a", "a", "b"]), true)
  assert.equal(canCreateGroup(["a"]), false)
  const store = new GroupChatStore(new Messenger())
  const full = store.create("Full", ["a", "b", "c", "d", "e", "f"])
  assert.equal(full.membershipLabel, `6 of ${GROUP_MAX_BOTS} bots`)
  assert.throws(() => store.add("g", full.id), (e) => e.code === "full")
  assert.equal(full.messages.at(-1).undelivered, true)
  assert.match(store.lastError, /6 bots is the limit/)
  const pair = store.create("Pair", ["ada", "bo"])
  assert.throws(() => store.remove("ada", pair.id), (e) => e.code === "atFloor")
  store.add("cy", pair.id)
  assert.equal(pair.messages.at(-1).text, "Cy joined, 3 of 6 bots.")
  assert.equal(store.lastError, undefined)
})

test("one message reaches every member, framed with the room; refusals are shown", async () => {
  const m = new Messenger()
  m.refuse.add("bo")
  const store = new GroupChatStore(m)
  const chat = store.create("Launch", ["ada", "bo", "cy"])
  const ds = await store.send("Status?", chat.id)
  assert.deepEqual(
    ds.map((d) => [d.botID, d.accepted]),
    [
      ["ada", true],
      ["bo", false],
      ["cy", true],
    ],
  )
  assert.equal(m.delivered[0].text, frameGroupMessage("Status?", "ada", chat, (id) => m.displayName(id)))
  assert.match(m.delivered[0].text, /^\[group:Launch\] You are in a group chat with the user and Bo, Cy\./)
  assert.equal(m.delivered[0].text.split("\n").at(-1), "Status?")
  const refused = chat.messages.find((l) => l.undelivered)
  assert.deepEqual(refused.speaker, { kind: "bot", botID: "bo" })
  assert.match(refused.text, /Did not receive that message: mid-turn/)
})

test("replies are attributed, never duplicated, and drive the typing row", async () => {
  const m = new Messenger()
  const store = new GroupChatStore(m)
  const chat = store.create("Launch", ["ada", "bo"])
  m.replies.set("ada", " shipped \n")
  m.busy.add("bo")
  const added = await store.collectReplies(chat.id)
  assert.deepEqual(added.map((l) => [l.speaker.botID, l.text]), [["ada", "shipped"]])
  assert.deepEqual(store.workingBots(chat.id), ["bo"])
  assert.equal((await store.collectReplies(chat.id)).length, 0)
  m.replies.set("ada", "and tested")
  assert.equal((await store.collectReplies(chat.id)).length, 1)
  store.react("+1", chat.id)
  assert.equal(chat.messages.at(-1).reaction, "+1")
})

const P = (id, kind = "human") => ({ participantId: id, principalId: `u-${id}`, displayName: id.toUpperCase(), color: "", kind })

test("presence roster: join, cursor, leave; others excludes me", () => {
  const r = PresenceRoster.from(P("me"), [{ participant: P("me") }, { participant: P("bot", "agent"), cursor: { displayId: "", x: 0.1, y: 0.2, visible: true } }])
  assert.deepEqual(r.others.map((e) => [e.participantId, e.agent, e.cursor?.x]), [["bot", true, 0.1]])
  assert.equal(r.entries[0].participantId, "me")
  assert.equal(r.apply({ kind: "joined", participant: P("koala", "agent") }), true)
  assert.equal(r.apply({ kind: "joined", participant: P("koala", "agent") }), false)
  assert.equal(r.apply({ kind: "cursor_moved", participantId: "koala", cursor: { displayId: "", x: 0.25, y: 0.75, visible: true } }), true)
  assert.deepEqual(r.get("koala").cursor, { x: 0.25, y: 0.75, visible: true })
  assert.equal(r.get("koala").color, "#3b82f6")
  assert.equal(r.apply({ kind: "cursor_moved", participantId: "ghost", cursor: { displayId: "", x: 0, y: 0, visible: true } }), false)
  assert.equal(r.apply({ kind: "keep_alive" }), false)
  assert.equal(r.apply({ kind: "left", participantId: "koala" }), true)
  assert.equal(r.get("koala"), undefined)
})

test("waitForPresence folds into the roster and is bounded", async () => {
  const queue = [{ kind: "joined", participant: P("k") }, { kind: "cursor_moved", participantId: "k", cursor: { displayId: "", x: 0.5, y: 0.5, visible: true } }]
  const session = { nextEvent: async () => queue.shift() }
  const r = PresenceRoster.from(P("me"))
  const e = await waitForPresence(session, (e) => e.kind === "cursor_moved", 1_000, 10, r)
  assert.equal(e.participantId, "k")
  assert.equal(r.get("k").cursor.x, 0.5)
  await assert.rejects(waitForPresence(session, () => true, 50, 3), /no matching event/)
})

test("waitForPresence takes a fractional and an unlimited timeout", async () => {
  for (const timeoutMs of [1_000.5, Infinity]) {
    const waits = []
    const session = {
      nextEvent: async (ms) => {
        waits.push(ms)
        return { kind: "keep_alive" }
      },
    }
    assert.equal((await waitForPresence(session, () => true, timeoutMs)).kind, "keep_alive")
    assert.ok(waits.length === 1 && waits[0] > 0n)
  }
})

test("presence colors: stable per id, pinned to the Rust core's values, readable text", async () => {
  assert.deepEqual(["ada", "bo", "koala", "inbox", "sales"].map(presenceColor), ["#bcf60c", "#4363d8", "#46f0f0", "#bcf60c", "#f58231"])
  assert.ok(PRESENCE_PALETTE.includes(presenceColor("ünïcode-bot")))
  assert.equal(presenceTextColor("#000075"), "#ffffff")
  assert.equal(presenceTextColor("#bcf60c"), "#000000")
  assert.equal(presenceTextColor("#800000"), "#ffffff")
  assert.equal(presenceTextColor("nope"), "#000000")
  assert.deepEqual(agentIdentity("ada", "Ada"), { id: "ada", displayName: "Ada", color: "#bcf60c", agent: true })
  // The native binding (the Rust core) agrees, when it is staged.
  let native
  try {
    native = await import("../dist/native/index.js")
  } catch {
    return
  }
  for (const id of ["ada", "bo", "koala", "openkoalabots-routine-1", "ünïcode-bot", ""]) {
    assert.equal(presenceColor(id), native.presenceColor(id), id)
    assert.equal(presenceTextColor(presenceColor(id)), native.presenceTextColor(presenceColor(id)), id)
  }
})

test("the roster's assigned color wins over the stable one, for avatar and cursor alike", () => {
  const stable = presenceColor("koala")
  const me = { participantId: "me", principalId: "operator", displayName: "Op", color: stable, kind: "human" }
  const r = PresenceRoster.from(me)
  assert.equal(r.colorOf("koala"), stable, "before it joins: the stable color")
  // The operator holds Koala's stable color, so the server assigned another.
  r.apply({ kind: "joined", participant: { participantId: "k", principalId: "koala", displayName: "Koala", color: "#123456", kind: "agent" } })
  assert.equal(r.colorOf("koala"), "#123456")
  assert.equal(r.get("k").color, r.colorOf("koala"))
  r.apply({ kind: "left", participantId: "k" })
  assert.equal(r.colorOf("koala"), stable, "after it leaves: the stable color again")
})

test("a member that cannot be read does not hold back the others' replies", async () => {
  const m = new Messenger()
  const latestReply = m.latestReply.bind(m)
  m.latestReply = async (botID) => {
    if (botID === "ada") throw new Error("ada is unreachable")
    return latestReply(botID)
  }
  m.replies.set("bo", "done")
  const store = new GroupChatStore(m)
  const chat = store.create("Launch", ["ada", "bo"])
  await assert.rejects(store.collectReplies(chat.id), /ada is unreachable/)
  assert.equal(chat.messages.at(-1).text, "done")
})

test("a scheduler interval longer than a timer can hold does not spin", async () => {
  const store = new RoutineStore(memoryStorage(), new Runner())
  let ticks = 0
  store.startScheduler(Infinity, () => {
    ticks++
    return t0
  })
  await new Promise((r) => setTimeout(r, 60))
  store.stopScheduler()
  assert.equal(ticks, 1)
})

test("a bot removed while a message goes out does not get it", async () => {
  const told = []
  let release
  const store = new GroupChatStore({
    deliver: async (_text, botID) => {
      told.push(botID)
      if (botID === "ada") await new Promise((resolve) => (release = resolve))
      return { botID, accepted: true, reason: "" }
    },
    latestReply: async () => undefined,
    isWorking: () => false,
    displayName: (id) => id,
  })
  const chat = store.create("Launch", ["ada", "bo", "cy"])
  const sending = store.send("the new password is in the vault", chat.id)
  store.remove("bo", chat.id)
  store.add("di", chat.id)
  release()
  const deliveries = await sending
  assert.deepEqual(told, ["ada", "cy"], "bo left, and di was not there when it was said")
  assert.deepEqual(deliveries.map((d) => d.botID), ["ada", "cy"])

  // A group deleted meanwhile tells nobody else.
  told.length = 0
  const last = store.send("one more thing", chat.id)
  store.delete(chat.id)
  release()
  await last
  assert.deepEqual(told, ["ada"])
})

/** A messenger whose reads wait: `reads[i].answer(text)` ends the i-th one. */
function slowReplies() {
  const reads = []
  return {
    reads,
    deliver: async (_text, botID) => ({ botID, accepted: true, reason: "" }),
    latestReply: (botID) => new Promise((answer) => reads.push({ botID, answer })),
    isWorking: () => false,
    displayName: (id) => id,
  }
}
const settle = () => new Promise((resolve) => setImmediate(resolve))
const said = (chat) => chat.messages.filter((l) => l.speaker.kind === "bot").map((l) => `${l.speaker.botID}: ${l.text}`)

for (const [name, first, second] of [
  ["the older poll answers last", 1, 0],
  ["the newer poll answers last", 0, 1],
]) {
  test(`overlapping polls add a reply once and in order: ${name}`, async () => {
    const m = slowReplies()
    const store = new GroupChatStore(m)
    const chat = store.create("Launch", ["ada", "bo"])
    const polls = [store.collectReplies(chat.id), store.collectReplies(chat.id)]
    // Both ask ada; the one that answers first saw her newer reply.
    m.reads[first].answer("tested")
    await settle()
    m.reads[second].answer("shipped")
    await settle()
    for (const r of m.reads.slice(2)) r.answer(undefined)
    const added = (await Promise.all(polls)).flat()
    assert.deepEqual(said(chat), ["ada: tested"], "an outdated reply is not added after a newer one")
    assert.deepEqual(added.map((l) => l.text), ["tested"])

    const next = store.collectReplies(chat.id)
    m.reads.at(-1).answer("tested")
    await settle()
    m.reads.at(-1).answer(undefined)
    assert.deepEqual(await next, [], "the newest reply is not added again")
    assert.deepEqual(said(chat), ["ada: tested"])
  })
}

test("a poll that never ends does not hold back the next one", async () => {
  const m = slowReplies()
  const store = new GroupChatStore(m)
  const chat = store.create("Launch", ["ada", "bo"])
  void store.collectReplies(chat.id)
  const next = store.collectReplies(chat.id)
  m.reads[1].answer("shipped")
  await settle()
  m.reads[2].answer("reviewed")
  assert.equal((await next).length, 2)
  assert.deepEqual(said(chat), ["ada: shipped", "bo: reviewed"])
})

test("a bot removed while replies are read adds nothing to the chat it left", async () => {
  const m = slowReplies()
  const store = new GroupChatStore(m)
  const chat = store.create("Launch", ["ada", "bo", "cy", "di"])
  const poll = store.collectReplies(chat.id)
  store.remove("ada", chat.id)
  store.remove("bo", chat.id)
  m.reads[0].answer("from ada, after leaving")
  await settle()
  assert.deepEqual(m.reads.map((r) => r.botID), ["ada", "cy"], "bo left before being asked")
  m.reads[1].answer("shipped")
  await settle()

  // A group deleted meanwhile takes no more lines, and asks nobody else.
  store.delete(chat.id)
  m.reads[2].answer("too late")
  assert.deepEqual((await poll).map((l) => l.text), ["shipped"])
  assert.deepEqual(said(chat), ["cy: shipped"])
})
