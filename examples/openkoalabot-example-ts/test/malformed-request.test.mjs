// Malformed requests must get a 400 and leave the server running. They are
// sent over raw sockets because `fetch` and `WebSocket` normalize URLs. An
// uncaught exception or unhandled rejection in the server fails this file.
import assert from "node:assert/strict"
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { connect } from "node:net"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { after, before, test } from "node:test"
import { startServer } from "../dist/server/app.js"
import { FakeSpaces } from "./fake.mjs"

const BAD_TARGETS = ["/%", "/%E0%A4%A", "/%zz", "/%C0%AF", "//", "http://[::1", "http://a:99999/"]

let dir
let withWeb
let withoutWeb
before(async () => {
  dir = mkdtempSync(join(tmpdir(), "openkoalabots-web-"))
  mkdirSync(join(dir, "web"))
  writeFileSync(join(dir, "web", "index.html"), "<h1>koala</h1>")
  writeFileSync(join(dir, "web", "a b.js"), "1")
  const backend = () => ({ spaces: new FakeSpaces(), stream: () => ({}) })
  withWeb = await startServer(backend(), { webRoot: join(dir, "web") })
  withoutWeb = await startServer(backend())
})
after(async () => {
  await withWeb.close()
  await withoutWeb.close()
  rmSync(dir, { recursive: true, force: true })
})

/** Sends raw bytes and resolves with everything read once the server closes the socket. */
const raw = (srv, lines) =>
  new Promise((resolve, reject) => {
    const socket = connect({ port: Number(new URL(srv.url).port), host: "127.0.0.1", allowHalfOpen: true })
    let text = ""
    socket.setTimeout(5_000, () => socket.destroy(new Error(`the server left the socket open after: ${text}`)))
    socket.on("data", (d) => (text += d))
    socket.on("error", reject)
    socket.on("end", () => (socket.end(), resolve(text)))
    socket.write([...lines, "", ""].join("\r\n"))
  })

const request = (srv, target, { method = "GET", headers = [] } = {}) =>
  raw(srv, [`${method} ${target} HTTP/1.1`, "Host: 127.0.0.1", "Connection: close", ...headers])

const UPGRADE = ["Host: 127.0.0.1", "Connection: Upgrade", "Upgrade: websocket", "Sec-WebSocket-Version: 13"]
const KEY = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ=="
const upgrade = (srv, target, headers = [KEY]) => raw(srv, [`GET ${target} HTTP/1.1`, ...UPGRADE, ...headers])

const status = (text) => Number(/^HTTP\/1\.1 (\d{3}) /.exec(text)?.[1])

async function assertServing(srv) {
  const r = await fetch(`${srv.url}/api/state`, { headers: { authorization: `Bearer ${srv.token}` } })
  assert.equal(r.status, 200)
  await r.json()
  const ws = new WebSocket(`${srv.url.replace("http", "ws")}/events?token=${srv.token}`)
  const first = await new Promise((resolve, reject) => {
    ws.onmessage = (e) => resolve(JSON.parse(e.data))
    ws.onerror = reject
  })
  assert.equal(first.type, "state")
  ws.close()
}

test("a malformed URL is a 400 without a bearer, with or without a web root", async () => {
  for (const srv of [withWeb, withoutWeb]) {
    for (const target of BAD_TARGETS) {
      assert.equal(status(await request(srv, target)), 400, target)
      await assertServing(srv)
    }
  }
})

test("a malformed id in an API path is a 400", async () => {
  const headers = [`Authorization: Bearer ${withWeb.token}`, "Content-Length: 0"]
  for (const path of ["bots/%/message", "bots/%E0%A4%A/stop", "routines/%", "routines/%/run", "routines/%/delete", "groups/%/send", "groups/%/add", "groups/%/delete"]) {
    assert.equal(status(await request(withWeb, `/api/${path}`, { method: "POST", headers })), 400, path)
  }
  await assertServing(withWeb)
})

test("a bad Host header is ignored or refused, never fatal", async () => {
  assert.equal(status(await raw(withWeb, ["GET / HTTP/1.1", "Connection: close"])), 400, "no Host")
  assert.equal(status(await raw(withWeb, ["GET / HTTP/1.1", "Host: %[::", "Connection: close"])), 200, "Host is never parsed")
  await assertServing(withWeb)
})

test("well-formed URLs still work", async () => {
  assert.match(await request(withWeb, "/"), /^HTTP\/1\.1 200 [^]*<h1>koala<\/h1>/)
  assert.match(await request(withWeb, "/a%20b.js"), /^HTTP\/1\.1 200 [^]*text\/javascript/)
  assert.equal(status(await request(withoutWeb, "/")), 404)
  assert.equal(status(await request(withWeb, "/api/state")), 401)
})

test("a malformed upgrade URL is a 400 and the socket is closed", async () => {
  for (const target of BAD_TARGETS) {
    assert.equal(status(await upgrade(withWeb, target)), 400, target)
    await assertServing(withWeb)
  }
  assert.equal(status(await upgrade(withWeb, "/events?token=%")), 401, "a bad token is still a 401")
  assert.equal(status(await upgrade(withWeb, `/events?token=${withWeb.token}`, [])), 400, "no Sec-WebSocket-Key")
  await assertServing(withWeb)
})

test("a client that resets during an upgrade does not end the server", async () => {
  for (let i = 0; i < 20; i++) {
    await new Promise((resolve, reject) => {
      const socket = connect(Number(new URL(withWeb.url).port), "127.0.0.1")
      socket.on("error", reject)
      socket.on("close", resolve)
      socket.write(["GET /% HTTP/1.1", ...UPGRADE, KEY, "", ""].join("\r\n"), () => socket.resetAndDestroy())
    })
  }
  await assertServing(withWeb)
})

test("a malformed frame closes its event socket, not the server", async () => {
  const text = await new Promise((resolve, reject) => {
    const socket = connect(Number(new URL(withWeb.url).port), "127.0.0.1")
    let sent = false
    let read = ""
    socket.setTimeout(5_000, () => socket.destroy(new Error("the server left the socket open")))
    socket.on("error", reject)
    socket.on("close", () => resolve(read))
    socket.on("data", (d) => {
      read += d.toString("latin1")
      // An unmasked frame with reserved bits set, which RFC 6455 forbids.
      if (!sent) socket.write(Buffer.from([0xff, 0x00]))
      sent = true
    })
    socket.write([`GET /events?token=${withWeb.token} HTTP/1.1`, ...UPGRADE, KEY, "", ""].join("\r\n"))
  })
  assert.equal(status(text), 101)
  await assertServing(withWeb)
})
