// The page's server and its stream clean-up, without the SDK, a browser or a
// network beyond loopback: node --test serve.test.mjs
import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { copyFileSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs"
import { request } from "node:http"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { after, before, test } from "node:test"
import { fileURLToPath } from "node:url"

let root
let child
let url
let printed = ""
before(async () => {
  root = realpathSync(mkdtempSync(join(tmpdir(), "cua-stream-web-")))
  const site = join(root, "site")
  mkdirSync(join(site, "node_modules/@trycua/cua/browser"), { recursive: true })
  mkdirSync(join(root, "site-private"))
  writeFileSync(join(root, "site-private/notes.txt"), "private")
  writeFileSync(join(site, "index.html"), "<p>page</p>")
  writeFileSync(join(site, "node_modules/@trycua/cua/browser/index.js"), "export {}")
  copyFileSync(fileURLToPath(new URL("./serve.mjs", import.meta.url)), join(site, "serve.mjs"))
  child = spawn(process.execPath, [join(site, "serve.mjs"), "0"], { stdio: ["ignore", "pipe", "ignore"] })
  await new Promise((ok, fail) => {
    child.once("exit", () => fail(new Error("the server did not start")))
    child.stdout.on("data", (d) => {
      printed += d
      url = printed.match(/http:\/\/127\.0\.0\.1:\d+/)?.[0]
      if (url && printed.endsWith("\n")) ok()
    })
  })
})
after(() => {
  child.kill()
  rmSync(root, { recursive: true, force: true })
})

/** GETs `path` exactly as written (fetch would normalize it). */
const get = (path) =>
  new Promise((ok, fail) => {
    const { hostname, port } = new URL(url)
    request({ hostname, port, path }, (res) => {
      let body = ""
      res.on("data", (d) => (body += d))
      res.on("end", () => ok({ status: res.statusCode, type: res.headers["content-type"], body }))
    })
      .on("error", fail)
      .end()
  })

test("serves the page and the SDK mount", async () => {
  assert.deepEqual(await get("/"), { status: 200, type: "text/html; charset=utf-8", body: "<p>page</p>" })
  assert.equal((await get("/sdk/index.js")).body, "export {}")
})

test("a malformed URL is a 404 and the server keeps running", async () => {
  assert.equal((await get("/%")).status, 404)
  assert.equal((await get("/")).status, 200)
})

test("a directory whose name starts like the page's is not served", async () => {
  const r = await get("/..%2fsite-private/notes.txt")
  assert.equal(r.status, 404)
  assert.doesNotMatch(r.body, /private/)
})

test("the printed URL has no place for the token", () => {
  assert.doesNotMatch(printed, /token=/)
})
