// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

import assert from "node:assert/strict"
import fsPromises from "node:fs/promises"
import { syncBuiltinESMExports } from "node:module"
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import {
  advanceEpoch,
  CheckpointConflictError,
  checkpointLabel,
  CheckpointNotFoundError,
  CuaSandboxSpaces,
  DirectoryCheckpointStore,
  SandboxSnapshots,
  StaleEpochError,
  WorkspaceSnapshots,
} from "../dist/index.js"
import { LocalSpacesd, localSpaces } from "./local-space.mjs"

const writer = { epoch: 1 }

/** The cua SDK's Sandboxes, as far as checkpoints go, in memory. */
class FakeSandboxes {
  constructor() {
    this.sandboxes = new Map([["space", "s0"]])
    this.saved = new Map()
    this.calls = []
    this.failCheckpointAfterSaving = false
  }
  async get(name) {
    if (!this.sandboxes.has(name)) throw Object.assign(new Error(`sandbox ${name} not found`), { tag: "NotFound" })
    return { name }
  }
  async checkpoint(name, checkpoint) {
    this.calls.push(["checkpoint", name, checkpoint])
    this.saved.set(checkpoint, { state: this.sandboxes.get(name), source: name })
    if (this.failCheckpointAfterSaving) throw new Error("connection lost")
    return { name: checkpoint }
  }
  async checkpoints() {
    return [...this.saved].map(([name, { source }]) => ({ name, source }))
  }
  async fork(source, name) {
    this.calls.push(["fork", source, name])
    if (this.sandboxes.has(name)) throw new Error(`${name} exists`)
    this.sandboxes.set(name, this.saved.get(source).state)
    return { name }
  }
  async delete_(name) {
    this.calls.push(["delete", name])
    this.sandboxes.delete(name)
  }
  async deleteCheckpoint(name) {
    this.saved.delete(name)
  }
}

test("machine checkpoints are idempotent by label and survive a lost reply", async () => {
  const sandboxes = new FakeSandboxes()
  const snapshots = new SandboxSnapshots({ sandboxes })
  const id = await snapshots.checkpoint("space", "Space-Call 1", writer)
  assert.equal(id, checkpointLabel("space", "Space-Call 1"))
  assert.equal(await snapshots.checkpoint("space", "Space-Call 1", writer), id)
  assert.equal(sandboxes.calls.filter(([op]) => op === "checkpoint").length, 1)
  sandboxes.failCheckpointAfterSaving = true
  assert.equal(await snapshots.checkpoint("space", "other", writer), "other")
})

test("a machine restore replaces the Space with a fork of the checkpoint, and rebuilds a lost one", async () => {
  const sandboxes = new FakeSandboxes()
  const snapshots = new SandboxSnapshots({ sandboxes })
  const id = await snapshots.checkpoint("space", "c1", writer)
  sandboxes.sandboxes.set("space", "s1")
  await snapshots.restore("space", id, writer)
  assert.equal(sandboxes.sandboxes.get("space"), "s0")
  assert.deepEqual(sandboxes.calls.slice(-2), [["delete", "space"], ["fork", id, "space"]])
  // The Space is gone (its machine was lost): fork(id, name, name) builds it again.
  sandboxes.sandboxes.delete("space")
  await snapshots.fork(id, "space", "space", writer)
  assert.equal(sandboxes.sandboxes.get("space"), "s0")
  // A fork to a new name; done again it keeps the existing one.
  await snapshots.fork(id, "space", "child", writer)
  await snapshots.fork(id, "space", "child", writer)
  assert.equal(sandboxes.calls.filter(([op, , name]) => op === "fork" && name === "child").length, 1)
  await assert.rejects(snapshots.restore("space", "missing", writer), /no checkpoint missing/)
})

test("a directory checkpoint store writes atomically and reads back", async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-store-"))
  try {
    const store = new DirectoryCheckpointStore(join(dir, "nested"))
    assert.equal(await store.has("c1"), false)
    assert.equal(await store.get("c1"), undefined)
    await store.put("c1", new Uint8Array([1, 2, 3]))
    assert.equal(await store.has("c1"), true)
    assert.deepEqual([...(await store.get("c1"))], [1, 2, 3])
    await store.remove("c1")
    assert.equal(await store.has("c1"), false)
    await assert.rejects(store.put("../escape", new Uint8Array()), /invalid checkpoint id/)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

const root = process.getuid?.() === 0 && "root can read everything"
const modeOf = (path) => statSync(path).mode & 0o777

test("labels of long Space names differ however late the names differ, and stay within the daemon's limit", () => {
  const long = "customer-".repeat(12)
  const labels = [`${long}a`, `${long}b`].flatMap((space) => ["7-call-1", "7-call-2"].map((call) => checkpointLabel(space, call)))
  assert.equal(new Set(labels).size, 4)
  for (const label of labels) assert.match(label, /^[0-9a-f]{32}-[a-z0-9-]*[a-z0-9]$/)
  assert.ok(labels.every((label) => label.length <= 63), String(labels.map((l) => l.length)))
  // The two parts are hashed apart: moving a character between them is another label.
  assert.notEqual(checkpointLabel("a-b", "c"), checkpointLabel("a", "b-c"))
})

test("a label taken by other content is refused, never reused", async () => {
  const sandboxes = new FakeSandboxes()
  sandboxes.sandboxes.set("other", "o0")
  const machine = new SandboxSnapshots({ sandboxes })
  await machine.checkpoint("other", "same-label", writer)
  await assert.rejects(machine.checkpoint("space", "same-label", writer), CheckpointConflictError)

  const dir = mkdtempSync(join(tmpdir(), "pi-conflict-"))
  const store = new DirectoryCheckpointStore(join(dir, "store"))
  await store.put("c1", new Uint8Array([1]))
  await store.put("c1", new Uint8Array([1]))
  await assert.rejects(store.put("c1", new Uint8Array([2])), CheckpointConflictError)
  assert.deepEqual([...(await store.get("c1"))], [1])

  const cwd = join(dir, "ws")
  mkdirSync(cwd)
  writeFileSync(join(cwd, "a.txt"), "mine")
  const snapshots = new WorkspaceSnapshots({ spaces: localSpaces(new LocalSpacesd(join(dir, "space"))), root: cwd, guestDir: join(dir, "guest"), store })
  await assert.rejects(snapshots.checkpoint("s", "c1", writer), CheckpointConflictError)
})

test("a store that cannot be read is an error, not a missing checkpoint", { skip: root }, async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-eacces-"))
  const store = new DirectoryCheckpointStore(dir)
  await store.put("c1", new Uint8Array([1]))
  chmodSync(join(dir, "c1.tar"), 0)
  await assert.rejects(store.get("c1"), { code: "EACCES" })
  chmodSync(dir, 0)
  await assert.rejects(store.has("c1"), { code: "EACCES" })
  chmodSync(dir, 0o700)
  assert.equal(await store.get("absent"), undefined)

  const cwd = join(dir, "ws")
  mkdirSync(cwd)
  const snapshots = new WorkspaceSnapshots({ spaces: localSpaces(new LocalSpacesd(join(dir, "space"))), root: cwd, guestDir: join(dir, "guest"), store })
  await assert.rejects(snapshots.restore("s", "c1", writer), (e) => !(e instanceof CheckpointNotFoundError) && e.code === "EACCES")
  await assert.rejects(snapshots.restore("s", "absent", writer), CheckpointNotFoundError)
})

test("only a typed not-found says a sandbox does not exist", async () => {
  const failing = (error) => ({ get: async () => { throw error } })
  const spaces = (error) => new CuaSandboxSpaces({ sandboxes: failing(error), createOptions: () => ({}) })
  assert.equal(await spaces(Object.assign(new Error("x"), { tag: "NotFound" })).exists("s"), false)
  // A resolver that is briefly down says "not found" too.
  await assert.rejects(spaces(new Error("dns error: host not found")).exists("s"), /dns error/)
  const calls = []
  const machine = new SandboxSnapshots({
    sandboxes: { ...failing(new Error("connection refused")), checkpoints: async () => [{ name: "c1" }], fork: async () => calls.push("fork"), delete_: async () => calls.push("delete") },
  })
  await assert.rejects(machine.restore("s", "c1", writer), /connection refused/)
  assert.deepEqual(calls, [])
})

test("a machine is only replaced after the driver was checked, and never when it is stale", async () => {
  const sandboxes = new FakeSandboxes()
  const snapshots = new SandboxSnapshots({ sandboxes })
  await snapshots.checkpoint("space", "c1", writer)
  sandboxes.calls.length = 0
  const stale = { epoch: 1, verify: async () => { throw new StaleEpochError(1, 2, "space") } }
  await assert.rejects(snapshots.restore("space", "c1", stale), StaleEpochError)
  await assert.rejects(snapshots.fork("c1", "space", "child", stale), StaleEpochError)
  await assert.rejects(snapshots.remove("space", "c1", stale), StaleEpochError)
  await assert.rejects(snapshots.checkpoint("space", "c2", stale), StaleEpochError)
  await assert.rejects(snapshots.restore("space", "c1", { epoch: 0 }), /positive fencing epoch/)
  assert.deepEqual(sandboxes.calls, [])
  assert.ok(sandboxes.sandboxes.has("space"))
})

test("a stale driver can neither checkpoint, restore, delete a checkpoint nor overwrite one", async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-stale-ws-"))
  const cwd = join(dir, "ws")
  mkdirSync(cwd)
  writeFileSync(join(cwd, "a.txt"), "old")
  const spacesd = new LocalSpacesd(join(dir, "space"))
  const guest = join(dir, "guest")
  const store = new DirectoryCheckpointStore(join(dir, "store"))
  const snapshots = new WorkspaceSnapshots({ spaces: localSpaces(spacesd), root: cwd, guestDir: guest, store })
  const id = await snapshots.checkpoint("s", "c1", { epoch: 1 })
  writeFileSync(join(cwd, "a.txt"), "the newer driver's")
  await advanceEpoch(spacesd, 2)
  await assert.rejects(snapshots.restore("s", id, { epoch: 1 }), StaleEpochError)
  await assert.rejects(snapshots.remove("s", id, { epoch: 1 }), StaleEpochError)
  await assert.rejects(snapshots.checkpoint("s", "c2", { epoch: 1 }), StaleEpochError)
  assert.equal(readFileSync(join(cwd, "a.txt"), "utf8"), "the newer driver's")
  assert.ok(await store.has(id))
  // Even with the archive missing, so that it would be uploaded: nothing is placed.
  rmSync(join(guest, `${id}.tar`))
  await assert.rejects(snapshots.restore("s", id, { epoch: 1 }), StaleEpochError)
  assert.equal(existsSync(join(guest, `${id}.tar`)), false)
  await snapshots.restore("s", id, { epoch: 2 })
  assert.equal(readFileSync(join(cwd, "a.txt"), "utf8"), "old")
})

test("checkpoints cannot be kept inside the tree a restore empties", () => {
  const spaces = localSpaces(new LocalSpacesd(mkdtempSync(join(tmpdir(), "pi-nested-"))))
  for (const options of [
    { root: "/work", guestDir: "/work/.checkpoints" },
    { root: "/work/", guestDir: "/work" },
    { root: "/work", guestDir: "/other/../work/.checkpoints" },
    { root: "/work", guestDir: "/work/..checkpoints" },
    { root: "/var/tmp" },
    { root: "/" },
  ]) {
    assert.throws(() => new WorkspaceSnapshots({ spaces, ...options }), /inside the workspace/, JSON.stringify(options))
  }
  new WorkspaceSnapshots({ spaces, root: "/work", guestDir: "/work-checkpoints" })
  new WorkspaceSnapshots({ spaces, root: "/work/tree", guestDir: "/work" })
})

test("a damaged archive leaves the workspace as it was", async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-damaged-"))
  const cwd = join(dir, "ws")
  mkdirSync(cwd)
  writeFileSync(join(cwd, "a.txt"), "x".repeat(50_000))
  const guest = join(dir, "guest")
  const snapshots = new WorkspaceSnapshots({ spaces: localSpaces(new LocalSpacesd(join(dir, "space"))), root: cwd, guestDir: guest })
  const id = await snapshots.checkpoint("s", "c1", writer)
  const archive = join(guest, `${id}.tar`)
  writeFileSync(archive, readFileSync(archive).subarray(0, 20_000))
  await assert.rejects(snapshots.restore("s", id, writer))
  assert.equal(readFileSync(join(cwd, "a.txt"), "utf8").length, 50_000)
})

test("checkpoints are private in the Space and in the store, and existing ones are tightened", async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-modes-"))
  const [cwd, guest, stored] = [join(dir, "ws"), join(dir, "guest"), join(dir, "store")]
  for (const path of [cwd, guest, stored]) mkdirSync(path, { mode: 0o755 })
  for (const path of [guest, stored]) writeFileSync(join(path, "older.tar"), "x", { mode: 0o644 })
  writeFileSync(join(cwd, "run.sh"), "#!/bin/sh\n")
  chmodSync(join(cwd, "run.sh"), 0o755)
  const store = new DirectoryCheckpointStore(stored)
  const snapshots = new WorkspaceSnapshots({ spaces: localSpaces(new LocalSpacesd(join(dir, "space"))), root: cwd, guestDir: guest, store })
  const id = await snapshots.checkpoint("s", "c1", writer)
  rmSync(join(guest, `${id}.tar`)) // so that the restore uploads it
  await snapshots.restore("s", id, writer)
  for (const path of [guest, stored]) {
    assert.equal(modeOf(path), 0o700, path)
    assert.deepEqual(readdirSync(path).filter((name) => name.endsWith(".tar")).sort(), [`${id}.tar`, "older.tar"].sort())
    for (const name of [`${id}.tar`, "older.tar"]) assert.equal(modeOf(join(path, name)), 0o600, join(path, name))
  }
  assert.equal(modeOf(join(cwd, "run.sh")), 0o755, "restored modes are the workspace's own")
})

test("a checkpoint that fails leaves no partial archive behind", { skip: root }, async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-partial-"))
  const [cwd, guest] = [join(dir, "ws"), join(dir, "guest")]
  mkdirSync(cwd)
  writeFileSync(join(cwd, "a.txt"), "x".repeat(50_000))
  writeFileSync(join(cwd, "b.txt"), "unreadable", { mode: 0 })
  const snapshots = new WorkspaceSnapshots({ spaces: localSpaces(new LocalSpacesd(join(dir, "space"))), root: cwd, guestDir: guest })
  await assert.rejects(snapshots.checkpoint("s", "c1", writer), /checkpoint .* failed/)
  assert.deepEqual(readdirSync(guest), [])
  chmodSync(join(cwd, "b.txt"), 0o600)
  const id = await snapshots.checkpoint("s", "c1", writer)
  assert.deepEqual(readdirSync(guest), [`${id}.tar`])
})

test("a stored checkpoint's name is on disk before put resolves", { skip: process.platform === "win32" && "no directory sync" }, async () => {
  const dir = mkdtempSync(join(tmpdir(), "pi-sync-"))
  const synced = []
  const open = fsPromises.open
  fsPromises.open = async (path, ...rest) => {
    const file = await open(path, ...rest)
    const sync = file.sync.bind(file)
    file.sync = async () => {
      // What a sync of this path makes durable: for a directory, the names in it now.
      synced.push([String(path), statSync(path).isDirectory() ? readdirSync(path) : []])
      return sync()
    }
    return file
  }
  syncBuiltinESMExports()
  try {
    const stored = join(dir, "new", "store")
    const store = new DirectoryCheckpointStore(stored)
    await store.put("c1", new Uint8Array([1]))
    const holds = (path, name) => synced.some(([at, names]) => at === path && names.includes(name))
    assert.ok(holds(stored, "c1.tar"), JSON.stringify(synced))
    assert.ok(holds(join(dir, "new"), "store") && holds(dir, "new"), "the directories made for the store")
    // A repeated put (the first one's caller died before the sync) makes it durable too.
    synced.length = 0
    await store.put("c1", new Uint8Array([1]))
    assert.ok(holds(stored, "c1.tar"), JSON.stringify(synced))
  } finally {
    fsPromises.open = open
    syncBuiltinESMExports()
  }
})
