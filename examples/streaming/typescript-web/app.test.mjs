// A run that fails leaves no media session open: app.js in Node with a stub
// page, SDK and socket. node --test app.test.mjs
import assert from "node:assert/strict"
import { registerHooks } from "node:module"
import { test } from "node:test"

const elements = {}
const element = () => ({ value: "", textContent: "", append() {}, getContext: () => ({}), addEventListener() {} })
globalThis.document = { getElementById: (id) => (elements[id] ??= element()) }

const calls = []
const targets = [
  { display: { id: "d1", primary: true }, available: true },
  { window: { ref: { id: "w1" }, title: "CUA Fixture Grid" }, available: true },
]
const text = (s) => ({ exit: { code: 0 }, stdout: new TextEncoder().encode(s) })
globalThis.sdkStub = {
  initialize: async () => {},
  Cua: {
    embedded: () => ({
      spacesd: async () => ({
        health: async () => "ok",
        sh: async (command) => {
          if (command.startsWith("cat ")) throw new Error("guest shell failed")
          return text("")
        },
        callJson: async (method, body) => {
          calls.push([method, JSON.parse(body)])
          if (method.endsWith("ListTargets")) return JSON.stringify({ targets })
          return JSON.stringify({ mediaSessionId: `m${calls.length}`, ticket: "t" })
        },
      }),
    }),
  },
}
registerHooks({
  resolve: (specifier, context, next) =>
    specifier === "/sdk/index.js"
      ? { url: "data:text/javascript,export const { Cua, initialize } = globalThis.sdkStub", shortCircuit: true }
      : next(specifier, context),
})

let socketOpens = true
globalThis.WebSocket = class {
  constructor() {
    setTimeout(() => (socketOpens ? this.onopen() : this.onerror()), 0)
  }
  close() {
    this.onclose({})
  }
}

let runs = 0
/** Runs the page's scenario once; resolves to its exit code. */
async function run() {
  calls.length = 0
  let done
  const finished = new Promise((ok) => (done = ok))
  globalThis.window = {
    __CUA_CONFIG: { env: "http://127.0.0.1:1", token: "t", seconds: 0.05 },
    cuaReport: (kind, data) => kind === "done" && done(data),
  }
  await import(`./app.js?run=${runs++}`)
  return finished
}

/** The ids of sessions opened and closed, in order. */
const sessions = () => ({
  opened: calls.filter(([m]) => m.endsWith("OpenMedia")).length,
  closed: calls.filter(([m]) => m.endsWith("CloseMedia")).length,
})

test("a step that fails while a stream is open closes the stream", async () => {
  assert.equal(await run(), 1)
  assert.deepEqual(sessions(), { opened: 2, closed: 2 })
})

test("a session whose socket never opens is closed", async () => {
  socketOpens = false
  assert.equal(await run(), 1)
  assert.deepEqual(sessions(), { opened: 1, closed: 1 })
})
