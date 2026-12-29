// What belongs to one Space stays with it: teleport approvals, presence,
// routines and the selection itself; and a slow page cannot grow the server.
import assert from "node:assert/strict"
import { randomBytes } from "node:crypto"
import { connect } from "node:net"
import { test } from "node:test"
import { startServer } from "../dist/server/app.js"
import { FakeSpaces } from "./fake.mjs"

const pause = (ms) => new Promise((r) => setTimeout(r, ms))

async function until(what, ok) {
  for (let i = 0; i < 200; i++) {
    if (await ok()) return
    await pause(10)
  }
  assert.fail(`timed out: ${what}`)
}

/** A server over two fake Spaces, `a` (selected) and `b`. */
async function withServer(t, options = {}) {
  const spaces = new FakeSpaces()
  const srv = await startServer({ spaces, stream: () => ({}) }, { pollMs: 5, ...options })
  t.after(() => srv.close())
  const call = async (path, body) => {
    const r = await fetch(`${srv.url}/api/${path}`, {
      method: body === undefined ? "GET" : "POST",
      headers: { authorization: `Bearer ${srv.token}`, "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    })
    return { status: r.status, body: await r.json() }
  }
  const b = (await call("spaces/add", { url: "b", name: "b" })).body.id
  const a = (await call("spaces/add", { url: "a", name: "a" })).body.id
  return { srv, spaces, call, a, b, spaceA: spaces.byId.get(a), spaceB: spaces.byId.get(b) }
}

/** Counts a fake Space's presence joins and leaves. */
function countPresence(space, { leaveFails = false, eventsFail = false } = {}) {
  const n = { joined: 0, left: 0 }
  const join = space.joinPresence.bind(space)
  space.joinPresence = async (identity) => {
    n.joined += 1
    const session = await join(identity)
    if (eventsFail) session.nextEvent = async () => { throw new Error("connection lost") }
    session.leave = async () => {
      n.left += 1
      if (leaveFails) throw new Error("unreachable")
    }
    return session
  }
  return n
}

test("a teleport approved for one Space is never sent to another", async (t) => {
  const { call, a, b, spaceB, spaceA } = await withServer(t)
  const { body: shown } = await call("teleport/manifest", { app: "firefox" })
  await call("spaces/select", { id: b })
  const approval = { manifestId: shown.manifestId, include: ["cookies.sqlite"], acknowledgeSensitive: true }
  assert.equal((await call("teleport", approval)).status, 400)
  assert.equal(spaceB.lastDecision, undefined, "nothing reached the other Space")
  await call("spaces/select", { id: a })
  const { body: again } = await call("teleport/manifest", { app: "firefox" })
  assert.equal((await call("teleport", { ...approval, manifestId: again.manifestId })).status, 200)
  assert.equal(spaceA.lastDecision.acknowledgeSensitive, true)
})

test("a manifest that arrives after the Space changed approves nothing there", async (t) => {
  const { call, b, spaceA, spaceB } = await withServer(t)
  let release
  const manifest = spaceA.manifest
  spaceA.teleportManifest = () => new Promise((r) => (release = () => r(manifest)))
  const pending = call("teleport/manifest", { app: "firefox" })
  await until("the manifest request", () => release)
  await call("spaces/select", { id: b })
  release()
  const { body: shown } = await pending
  assert.equal((await call("teleport", { manifestId: shown.manifestId, acknowledgeSensitive: true })).status, 400)
  assert.equal(spaceB.lastDecision, undefined)
})

test("an item that became sensitive after it was shown is not approved", async (t) => {
  const { call, spaceA } = await withServer(t)
  const { body: shown } = await call("teleport/manifest", { app: "firefox" })
  spaceA.manifest = { ...spaceA.manifest, items: spaceA.manifest.items.map((i) => ({ ...i, isSensitive: true })) }
  assert.equal((await call("teleport", { manifestId: shown.manifestId, acknowledgeSensitive: true })).status, 500)
  assert.equal(spaceA.lastDecision, undefined)
})

test("a slow selection cannot replace a later one", async (t) => {
  const { call, spaces, a, b, spaceA } = await withServer(t)
  let release
  const open = spaces.space.bind(spaces)
  spaces.space = (id) => (id === a ? new Promise((r) => (release = () => r(spaceA))) : open(id))
  const slow = call("spaces/select", { id: a })
  await until("the slow selection", () => release)
  await call("spaces/select", { id: b })
  release()
  await slow
  assert.equal((await call("spaces")).body.selected, b)
})

test("changing or deleting the Space leaves its presence", async (t) => {
  const { call, a, b, spaceA, spaceB } = await withServer(t)
  const inA = countPresence(spaceA)
  const inB = countPresence(spaceB)
  await call("presence/join", { displayName: "Me" })
  await call("spaces/select", { id: a })
  assert.deepEqual(inA, { joined: 1, left: 0 }, "selecting the same Space keeps it")
  await call("spaces/select", { id: b })
  await until("A to be left", () => inA.left === 1)
  assert.equal((await call("presence/cursor", { x: 0, y: 0 })).status, 409)
  await call("presence/join", { displayName: "Me" })
  await call("spaces/delete", { id: b })
  await until("B to be left", () => inB.left === 1)
  assert.equal((await call("presence")).body.me, null)
})

test("presence ends when its Space is lost or cannot be told", async (t) => {
  const { call, b, spaceA, spaceB } = await withServer(t)
  countPresence(spaceA, { leaveFails: true })
  await call("presence/join", { displayName: "Me" })
  await call("presence/leave", {})
  assert.equal((await call("presence")).body.me, null, "a failed leave does not stick")
  await call("spaces/select", { id: b })
  const lost = countPresence(spaceB, { eventsFail: true })
  await call("presence/join", { displayName: "Me" })
  await until("the lost session to end", async () => (await call("presence")).body.me === null)
  assert.equal(lost.left, 1)
})

test("a removed Space's routines start no agents on it", async (t) => {
  const { call, a, spaceA } = await withServer(t)
  const { body: hired } = await call("bots", { name: "Koala", prompt: "hi" })
  const { body: r } = await call("routines", { botID: hired.botId, title: "T", prompt: "p", schedule: { kind: "everyMinutes", minutes: 1 } })
  await until("the first turn to settle", async () => (await call("state")).body.bots[0].state === "idle")
  await call("spaces/delete", { id: a })
  spaceA.calls.length = 0
  const { body: fired } = await call(`routines/${r.id}/run`, {})
  assert.deepEqual(spaceA.calls.filter((c) => c !== "agentStatus"), [])
  assert.equal(JSON.stringify(fired).includes("no Space is selected"), true, JSON.stringify(fired))
})

test("a page that stops reading does not pile up snapshots in the server", async (t) => {
  const { srv, call, spaceA } = await withServer(t)
  const size = 2 * 1024 * 1024
  spaceA.startEvents = [{ kind: "message", text: "x".repeat(size) }]
  await call("bots", { name: "Koala", prompt: "hi" })
  await until("a large snapshot", async () => JSON.stringify((await call("state")).body).length > size)
  let ticks = 0
  const list = spaceA.agentList.bind(spaceA)
  spaceA.agentList = () => (ticks++, list())
  const socket = connect(Number(new URL(srv.url).port), "127.0.0.1")
  t.after(() => socket.destroy())
  let received = 0
  socket.on("data", (d) => (received += d.length))
  socket.pause()
  socket.write(
    `GET /events?token=${srv.token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n` +
      `Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: ${randomBytes(16).toString("base64")}\r\n\r\n`,
  )
  await until("40 snapshots", () => ticks >= 40)
  // The server's backlog is what arrives once reading resumes with no new ticks.
  spaceA.agentList = () => new Promise(() => {})
  socket.resume()
  let before = -1
  await until("the backlog to drain", async () => {
    const same = received === before && received > 0
    before = received
    await pause(50)
    return same
  })
  assert.ok(received < 10 * size, `${Math.round(received / size)} snapshots were queued`)
})
