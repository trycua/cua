// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// Which log a Space belongs to, and what a driver does when it cannot tell
// what happened to a Space or a checkpoint: a Space is never shared by two logs
// by accident, never rebuilt because it could not be read, and checkpoints are
// deleted only when nothing refers to them.

import assert from "node:assert/strict"
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { createBashTool } from "@earendil-works/pi-durable/tools"
import {
  CheckpointConflictError,
  CheckpointNotFoundError,
  DirectoryCheckpointStore,
  durableSpaces,
  getExecRecord,
  HaltError,
  IdentityDoc,
  openFencedSqlite,
  runDurableSession,
  SpaceDoc,
  StaleEpochError,
  WorkspaceSnapshots,
} from "../dist/index.js"
import { open } from "./fixture.mjs"
import { CountingSnapshots, LocalSpacesd, localSpaces, workspaceListing } from "./local-space.mjs"
import { context, fakeApi, wrapped } from "./wrapped.mjs"

const asRoot = process.getuid?.() === 0 && "root can read everything"
const modeOf = (path) => statSync(path).mode & 0o777
const BASH = (command) => ({ name: "bash", arguments: { command } })

function space() {
  const dir = mkdtempSync(join(tmpdir(), "pdv2-own-"))
  const cwd = join(dir, "ws")
  mkdirSync(cwd)
  return { dir, cwd, spacesd: new LocalSpacesd(join(dir, "space")) }
}

/** Spaces that remember which names were asked for. */
function named(spacesd) {
  const names = new Set()
  return { names, ...localSpaces(spacesd), exists: async (name) => names.has(name), ensure: async (name) => void names.add(name) }
}

/** `durableSpaces` of one log on `t`'s Space. */
function driver(t, options = {}) {
  const halts = []
  const durable = durableSpaces({
    spaces: localSpaces(t.spacesd),
    snapshots: new CountingSnapshots(),
    cwd: t.cwd,
    incarnationMarker: join(t.dir, "incarnation"),
    mode: "transactional",
    onHalt: (e) => halts.push(e),
    ...options,
  })
  return { durable, halts, bash: wrapped(durable, createBashTool()) }
}

test("two logs whose conversations have the same id get different Spaces by default; a log keeps its own", async () => {
  const t = space()
  const spaces = named(t.spacesd)
  const logs = [fakeApi(), fakeApi()]
  const used = []
  for (const api of [...logs, logs[0]]) {
    // Each log's Space has its own markers, as separate machines do.
    const d = driver(t, { spaces, incarnationMarker: join(t.dir, `life-${logs.indexOf(api)}`, "incarnation") })
    await d.bash.execute({ command: "true" }, Object.assign(api, { callId: `c${used.length}`, taskId: 100 + used.length }), context)
    used.push(d.durable.spaceOf(7))
    await d.durable.close()
  }
  assert.match(used[0], /^pi-[0-9a-f]{32}$/)
  assert.notEqual(used[0], used[1])
  assert.equal(used[2], used[0])
  assert.notEqual(logs[0].docs.get(IdentityDoc.definition.kind).id, logs[1].docs.get(IdentityDoc.definition.kind).id)
  assert.equal(spaces.names.size, 2)
})

test("through real logs: a default Space name survives a restart and no other log arrives at it", async () => {
  const t = space()
  const names = []
  for (const log of ["one", "two", "one"]) {
    const dir = join(t.dir, log)
    mkdirSync(dir, { recursive: true })
    const durable = durableSpaces({ spaces: localSpaces(t.spacesd), snapshots: new CountingSnapshots(), cwd: t.cwd, incarnationMarker: join(dir, "incarnation"), mode: "transactional" })
    const s = await open({ dir, cwd: t.cwd, spacesd: t.spacesd, durableOverride: durable, plan: [BASH("true")] })
    await s.run(`run-${names.length}`)
    await s.harness.snapshot(IdentityDoc, context).then((doc) => assert.match(doc.id, /^[0-9a-f-]{36}$/))
    names.push((await s.harness.snapshot(SpaceDoc, s.root.id, context)).space)
    await s.close()
  }
  assert.equal(names[0], names[2])
  assert.notEqual(names[0], names[1])
})

test("a conversation that recorded its Space before logs had an identity keeps it and claims it", async () => {
  const t = space()
  writeFileSync(join(t.dir, "incarnation"), "earlier-life\n")
  const api = fakeApi()
  api.docs.set("cua.space:7", { owner: 7, space: "pi-0123456789abcdef", epoch: 1 })
  const d = driver(t)
  await d.bash.execute({ command: "echo hi > a.txt" }, api, context)
  assert.equal(d.durable.spaceOf(7), "pi-0123456789abcdef")
  assert.equal(readFileSync(join(t.dir, "owner"), "utf8").trim(), api.docs.get("cua.space.identity").id)
  assert.equal(readFileSync(join(t.dir, "incarnation"), "utf8").trim(), "earlier-life")
  await d.durable.close()
})

for (const epoch of [undefined, 5]) {
  test(`a Space owned by another log is refused for good and left exactly as it was (${epoch ? "session epoch" : "no session epoch"})`, async () => {
    const t = space()
    const first = driver(t, { spaceName: () => "shared" })
    await first.bash.execute({ command: "echo mine > a.txt" }, fakeApi(), context)
    const before = [workspaceListing(t.cwd), readFileSync(join(t.dir, "owner"), "utf8"), t.spacesd.epoch()]
    const second = driver(t, { spaceName: () => "shared", ...(epoch ? { epoch } : {}) })
    const refused = (e) => e instanceof HaltError && e.permanent && /belongs to another conversation log/.test(e.message)
    await assert.rejects(second.bash.execute({ command: "echo theirs > a.txt" }, fakeApi(), context), refused)
    if (epoch) {
      const log = fakeApi()
      await driver(t, { epoch }).durable.raiseEpoch("shared") // whose log this is shows only at first use
      await assert.rejects(driver(t, { epoch }).durable.raiseEpoch("shared", log, context), refused)
    }
    assert.equal(second.halts.length, 1)
    assert.deepEqual([workspaceListing(t.cwd), readFileSync(join(t.dir, "owner"), "utf8"), t.spacesd.epoch()], before)
    // The owner is not disturbed.
    await first.bash.execute({ command: "echo more >> a.txt" }, fakeApi({ callId: "c2", taskId: 101 }), context)
    assert.equal(readFileSync(join(t.cwd, "a.txt"), "utf8"), "mine\nmore\n")
    await first.durable.close()
    await second.durable.close()
  })
}

test("two logs racing for a new Space: exactly one gets it", async () => {
  const t = space()
  const drivers = [1, 2, 3].map(() => driver(t, { spaceName: () => "shared" }))
  const results = await Promise.allSettled(drivers.map((d, i) => d.bash.execute({ command: `echo ${i} >> who.txt` }, fakeApi(), context)))
  assert.equal(results.filter((r) => r.status === "fulfilled").length, 1, JSON.stringify(results.map((r) => String(r.reason))))
  for (const r of results.filter((r) => r.status === "rejected")) assert.match(String(r.reason), /belongs to another conversation log/)
  assert.equal(readFileSync(join(t.cwd, "who.txt"), "utf8").trim().split("\n").length, 1)
  for (const d of drivers) await d.durable.close()
})

test("a leased Space passes to a session with a newer epoch, which cuts the earlier one off", async () => {
  const t = space()
  assert.throws(() => driver(t, { spaceOwnership: "leased" }), /needs a session epoch/)
  const options = { spaceName: () => "durable", spaceOwnership: "leased" }
  const first = driver(t, { ...options, epoch: 1 })
  const firstLog = fakeApi()
  await first.bash.execute({ command: "echo one > a.txt" }, firstLog, context)
  const second = driver(t, { ...options, epoch: 2 })
  const secondLog = fakeApi()
  await second.bash.execute({ command: "echo two > b.txt" }, secondLog, context)
  assert.equal(readFileSync(join(t.dir, "owner"), "utf8").trim(), secondLog.docs.get("cua.space.identity").id)
  await assert.rejects(first.bash.execute({ command: "echo late > late.txt" }, fakeApi({ callId: "c2", taskId: 101 }), context), StaleEpochError)
  assert.deepEqual(Object.keys(workspaceListing(t.cwd)).sort(), ["a.txt", "b.txt"])
  await first.durable.close()
  await second.durable.close()
})

test("a marker that cannot be read stops the call; the Space is not taken for a new one and rebuilt", { skip: asRoot }, async () => {
  const t = space()
  const snapshots = new CountingSnapshots()
  const api = fakeApi()
  const options = { snapshots, mode: "checkpoint", spaceName: () => "s", epoch: 1 }
  const first = driver(t, options)
  await first.bash.execute({ command: "echo one > a.txt" }, api, context)
  await first.durable.close()
  snapshots.calls.length = 0
  chmodSync(join(t.dir, "incarnation"), 0)
  const again = () => driver(t, { ...options, epoch: 2 })
  const call = Object.assign(api, { callId: "c2", taskId: 101 })
  await assert.rejects(again().bash.execute({ command: "echo two > b.txt" }, call, context), /cannot read .*incarnation/)
  assert.deepEqual(snapshots.calls, [], "neither restored nor checkpointed")
  assert.deepEqual(Object.keys(workspaceListing(t.cwd)), ["a.txt"])
  // Readable again: the same life goes on.
  chmodSync(join(t.dir, "incarnation"), 0o600)
  await again().bash.execute({ command: "echo two > b.txt" }, call, context)
  assert.ok(!snapshots.calls.some(([op]) => op === "fork"))
})

/** A session with one recorded checkpoint whose Space was then lost. */
async function lostSpace(t, snapshots) {
  const api = fakeApi()
  const first = driver(t, { snapshots, mode: "checkpoint", spaceName: () => "s", epoch: 1 })
  await first.bash.execute({ command: "echo one > a.txt" }, api, context)
  await first.durable.close()
  rmSync(join(t.dir, "incarnation"))
  return Object.assign(api, { callId: "c2", taskId: 101 })
}

test("a checkpoint store that fails briefly is read again; one that stays down halts this attempt only", async () => {
  for (const failures of [2, 99]) {
    const t = space()
    const snapshots = new CountingSnapshots()
    const api = await lostSpace(t, snapshots)
    let tries = 0
    snapshots.fork = async () => {
      // The words of a missing checkpoint, but not the type.
      if (++tries <= failures) throw new Error("EIO: no such file or directory (volume detached)")
    }
    const d = driver(t, { snapshots, mode: "checkpoint", spaceName: () => "s", epoch: 2 })
    const running = d.bash.execute({ command: "echo two > b.txt" }, api, context)
    if (failures === 2) {
      await running
      assert.equal(tries, 3)
      assert.deepEqual(d.halts, [])
    } else {
      await assert.rejects(running, (e) => e instanceof HaltError && !e.permanent && /volume detached/.test(e.message))
      assert.equal(existsSync(join(t.dir, "incarnation")), false, "the Space is still not taken for restored")
    }
    await d.durable.close()
  }
})

test("a checkpoint that no longer exists ends the session at once", async () => {
  const t = space()
  const snapshots = new CountingSnapshots()
  const api = await lostSpace(t, snapshots)
  let tries = 0
  snapshots.fork = async (id) => {
    tries++
    throw new CheckpointNotFoundError(id, "gone")
  }
  const d = driver(t, { snapshots, mode: "checkpoint", spaceName: () => "s", epoch: 2 })
  await assert.rejects(d.bash.execute({ command: "true" }, api, context), (e) => e instanceof HaltError && e.permanent)
  assert.equal(tries, 1)
  await d.durable.close()
})

/** Keeps the ids it holds and can fail to delete. */
class HoldingSnapshots extends CountingSnapshots {
  held = new Set()
  failRemove = 0
  async checkpoint(space, label, writer) {
    this.held.add(label)
    return super.checkpoint(space, label, writer)
  }
  async remove(_space, id) {
    if (this.failRemove > 0) {
      this.failRemove--
      throw new Error("busy")
    }
    this.held.delete(id)
  }
}

const steps = (n) => Array.from({ length: n }, (_, i) => BASH(`echo ${i} > f${i}`))
const recorded = async (s) => (await s.harness.snapshot(SpaceDoc, s.root.id, context)).checkpoints.map((c) => c.id)

async function session(t, snapshots, plan, epoch, options = {}) {
  const log = await openFencedSqlite(join(t.dir, "log.db"), epoch)
  const durable = durableSpaces({ spaces: localSpaces(t.spacesd), snapshots, cwd: t.cwd, spaceName: () => "test-space", incarnationMarker: join(t.dir, "incarnation"), mode: "checkpoint", epoch, fence: log.fence, ...options })
  return open({ dir: t.dir, cwd: t.cwd, spacesd: t.spacesd, plan, storageOverride: log.storage, durableOverride: durable })
}

test("every recorded checkpoint is kept by default; with a retention older ones go, and a failed deletion is tried again", async () => {
  const everything = new HoldingSnapshots()
  const a = await session(space(), everything, steps(4), 1)
  await a.run()
  assert.equal(everything.held.size, 5, "base and four calls")
  await a.close()

  const snapshots = new HoldingSnapshots()
  snapshots.failRemove = 1
  const b = await session(space(), snapshots, steps(5), 1, { checkpointRetention: 2 })
  await b.run()
  assert.deepEqual([...snapshots.held].sort(), (await recorded(b)).sort())
  assert.equal(snapshots.held.size, 2)
  assert.equal(snapshots.failRemove, 0, "the failure happened")
  await b.close()
})

test("a checkpoint another conversation still refers to is kept", async () => {
  const t = space()
  const snapshots = new HoldingSnapshots()
  const s = await session(t, snapshots, steps(4), 1, { checkpointRetention: 1 })
  // A conversation of the same log whose record (as a fork's before its first call) names the base checkpoint.
  let base
  const record = snapshots.checkpoint.bind(snapshots)
  let other
  snapshots.checkpoint = async (space, label, writer) => {
    if (base === undefined) {
      base = label
      await s.harness.commit(async (tx) => {
        const conversation = await tx.createConversation({ ownership: { kind: "ownerless" } })
        other = conversation.id ?? conversation
        const doc = await tx.doc(SpaceDoc, other)
        doc.checkpoints = [{ id: label }]
      }, context)
    }
    return record(space, label, writer)
  }
  await s.run()
  assert.ok(snapshots.held.has(base), "still referred to")
  assert.deepEqual([...snapshots.held].sort(), [base, ...(await recorded(s))].sort())
  await s.close()
})

test("a checkpoint whose call was cut off before recording it is deleted once the conversation goes on", async () => {
  const t = space()
  const snapshots = new HoldingSnapshots()
  const api = fakeApi()
  const options = { snapshots, mode: "checkpoint", spaceName: () => "s" }
  const first = driver(t, { ...options, epoch: 1 })
  await first.bash.execute({ command: "true" }, api, context)
  // The second call's driver dies after the checkpoint is taken: its record is never committed.
  const commit = api.commit
  api.commit = async (change, ctx) => {
    if (snapshots.held.size === 3) throw new Error("killed")
    return commit(change, ctx)
  }
  await assert.rejects(first.bash.execute({ command: "true" }, Object.assign(api, { callId: "c2", taskId: 101 }), context), /killed/)
  api.commit = commit
  await first.durable.close()
  const orphan = [...snapshots.held].at(-1)
  const second = driver(t, { ...options, epoch: 2 })
  await second.bash.execute({ command: "true" }, Object.assign(api, { callId: "c3", taskId: 102 }), context)
  assert.ok(!snapshots.held.has(orphan))
  assert.deepEqual([...snapshots.held].sort(), api.docs.get("cua.space:7").checkpoints.map((c) => c.id).sort())
  await second.durable.close()
})

test("a label that turns out to be taken is replaced by a fresh one, and the other checkpoint is never deleted", async () => {
  const t = space()
  const snapshots = new HoldingSnapshots()
  const refused = []
  const take = snapshots.checkpoint.bind(snapshots)
  snapshots.checkpoint = async (space, label, writer) => {
    if (refused.length === 0) {
      refused.push(label)
      snapshots.held.add(label) // someone else's
      throw new CheckpointConflictError(label, "taken")
    }
    return take(space, label, writer)
  }
  const api = fakeApi()
  const d = driver(t, { snapshots, mode: "checkpoint", spaceName: () => "s" })
  await d.bash.execute({ command: "true" }, api, context)
  const ids = api.docs.get("cua.space:7").checkpoints.map((c) => c.id)
  assert.equal(ids.length, 2)
  assert.ok(!ids.includes(refused[0]))
  assert.ok(snapshots.held.has(refused[0]))
  await d.durable.close()
})

test("a driver's state directory and log are private, and what an earlier version left open is tightened", async () => {
  const t = space()
  const stateDir = join(t.dir, "state")
  mkdirSync(stateDir, { mode: 0o755 })
  chmodSync(stateDir, 0o755)
  // An earlier version's log, still open so that its side files exist.
  const old = await openFencedSqlite(join(stateDir, "log.db"), 1)
  for (const name of readdirSync(stateDir)) chmodSync(join(stateDir, name), 0o644)
  let seen
  await runDurableSession({
    env: { CUA_SESSION: "s", CUA_SESSION_EPOCH: "2", CUA_SESSION_STATE_DIR: stateDir },
    start: async () => ({
      wait: async () => {
        seen = Object.fromEntries(readdirSync(stateDir).map((name) => [name, modeOf(join(stateDir, name))]))
        return { status: "done" }
      },
      close: async () => {},
    }),
  })
  await old.database.close()
  assert.equal(modeOf(stateDir), 0o700)
  assert.ok("log.db" in seen && "log.db-wal" in seen, JSON.stringify(seen))
  assert.deepEqual([...new Set(Object.values(seen))], [0o600], JSON.stringify(seen))
})

test("checkpoint mode end to end: a lost Space is rebuilt under a new epoch, from a store, and stays this log's", async () => {
  const t = space()
  const snapshots = () => new WorkspaceSnapshots({ spaces: localSpaces(t.spacesd), root: t.cwd, guestDir: join(t.dir, "guest"), store: new DirectoryCheckpointStore(join(t.dir, "store")) })
  const plan = steps(3)
  const first = await session(t, snapshots(), plan.slice(0, 2), 1)
  await first.run()
  await first.close()
  for (const path of ["guest", "owner", "incarnation"]) rmSync(join(t.dir, path), { recursive: true })
  rmSync(t.cwd, { recursive: true })
  mkdirSync(t.cwd)
  const second = await session(t, snapshots(), plan, 2)
  try {
    await second.run("again")
    assert.deepEqual(Object.keys(workspaceListing(t.cwd)).sort(), ["f0", "f1", "f2"])
    assert.equal(readFileSync(join(t.dir, "owner"), "utf8").trim(), (await second.harness.snapshot(IdentityDoc, context)).id)
    assert.equal((await getExecRecord(t.spacesd, "probe")).epoch, 2)
  } finally {
    await second.close()
  }
})
