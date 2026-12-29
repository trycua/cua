// The SDK stream path closes the session it opened, whatever fails.
import assert from "node:assert/strict"
import { test } from "node:test"
import { nativeDesktopStream } from "../dist/core/runtime.js"

const opts = { maxFps: 5, maxDimension: 800, pollMs: 1, maxPolls: 3 }

function space(attachStream) {
  const closed = []
  return { closed, openStream: async () => ({ mediaSessionId: "m1" }), attachStream, closeStream: async (id) => void closed.push(id) }
}

test("a session that cannot be attached is closed on the Space", async () => {
  const s = space(async () => { throw new Error("socket refused") })
  await assert.rejects(nativeDesktopStream(s, opts), /socket refused/)
  assert.deepEqual(s.closed, ["m1"])
})

test("a failing local close still closes the session on the Space", async () => {
  const s = space(async () => ({ stats: () => ({}), requestKeyframe: async () => {}, close: async () => { throw new Error("already gone") } }))
  await assert.rejects(nativeDesktopStream(s, opts), /already gone/)
  assert.deepEqual(s.closed, ["m1"])
})
