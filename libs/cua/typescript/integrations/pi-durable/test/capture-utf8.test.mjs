// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// Captured tool output decodes multi-byte UTF-8 sequences split across
// Uint8Array chunks without inserting replacement characters.

import assert from "node:assert/strict"
import { mkdirSync, mkdtempSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { durableSpaces } from "../dist/index.js"
import { CountingSnapshots, LocalSpacesd, localSpaces } from "./local-space.mjs"
import { context, fakeApi, wrapped } from "./wrapped.mjs"

function setup() {
  const dir = mkdtempSync(join(tmpdir(), "pdv2-utf8-"))
  const cwd = join(dir, "ws")
  mkdirSync(cwd, { recursive: true })
  const spacesd = new LocalSpacesd(join(dir, "space"))
  const durable = durableSpaces({
    spaces: localSpaces(spacesd),
    snapshots: new CountingSnapshots(),
    cwd,
    spaceName: () => "s",
    incarnationMarker: join(dir, "incarnation"),
    epoch: 1,
    mode: "transactional",
  })
  return { durable }
}

test("multi-byte UTF-8 split across Uint8Array chunks is recorded intact", async () => {
  const { durable } = setup()
  try {
    const text = "hello 世界 🚀\n"
    const bytes = new TextEncoder().encode(text)
    // Split inside the 3-byte '世' (bytes 6..8) and inside the 4-byte '🚀' (bytes 13..16).
    const chunks = [bytes.subarray(0, 7), bytes.subarray(7, 15), bytes.subarray(15)]
    const fake = {
      name: "bash",
      replay: "unsafe",
      async execute(_args, api) {
        for (const chunk of chunks) api.output(chunk)
        return { content: [{ type: "text", text: "ok" }] }
      },
    }
    const api = fakeApi()
    const tool = wrapped(durable, fake)
    await tool.execute({}, api, context)
    const outcome = api.docs.get("cua.space.call:100")?.outcome
    assert.equal(outcome?.output, text)
  } finally {
    await durable.close()
  }
})

test("skipped chunk resets pending decoder state before decoding new chunks", async () => {
  const { durable } = setup()
  try {
    const emoji = new TextEncoder().encode("🚀")
    const after = new TextEncoder().encode("ok 世界\n")
    const fake = {
      name: "bash",
      replay: "unsafe",
      async execute(_args, api) {
        // Leave the first two bytes of a 4-byte character buffered.
        api.output(emoji.subarray(0, 2))
        // Upstream drops prior output and starts fresh with a split multi-byte sequence.
        api.output(after.subarray(0, 4), { bytes: 10, newlines: 1, endsWithNewline: true })
        api.output(after.subarray(4))
        return { content: [{ type: "text", text: "ok" }] }
      },
    }
    const api = fakeApi()
    const tool = wrapped(durable, fake)
    await tool.execute({}, api, context)
    const outcome = api.docs.get("cua.space.call:100")?.outcome
    assert.equal(outcome?.output, "ok 世界\n")
  } finally {
    await durable.close()
  }
})

test("trailing incomplete UTF-8 bytes are flushed when recording the outcome", async () => {
  const { durable } = setup()
  try {
    const truncated = new Uint8Array([0x61, 0xe4, 0xb8]) // "a" + first 2 bytes of '世'
    const fake = {
      name: "bash",
      replay: "unsafe",
      async execute(_args, api) {
        api.output(truncated)
        return { content: [{ type: "text", text: "ok" }] }
      },
    }
    const api = fakeApi()
    const tool = wrapped(durable, fake)
    await tool.execute({}, api, context)
    const outcome = api.docs.get("cua.space.call:100")?.outcome
    assert.equal(outcome?.output, "a\uFFFD")
  } finally {
    await durable.close()
  }
})
