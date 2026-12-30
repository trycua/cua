// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

import assert from "node:assert/strict"
import { test } from "node:test"
import { SpacesExecutionEnv } from "../dist/env.js"
import { context, exit, FakeSpacesd, out } from "./fakes.mjs"

test("a command whose working directory cannot be resolved does not run elsewhere", async () => {
  // The file daemon that resolves paths cannot start.
  const spacesd = new FakeSpacesd((command) =>
    command.program === "/pi-env" ? new Error("no pi-env") : [exit({ code: 0 })],
  )
  const env = new SpacesExecutionEnv({ spacesd, id: "cua-space:test", cwd: "/work", epoch: () => 1, piEnvPath: "/pi-env" })
  const result = await env.exec("rm -rf build", { cwd: "sub" }, context)
  assert.equal(result.ok, false)
  assert.equal(result.error.code, "spawn_error")
  const commands = () => spacesd.spawned.filter((c) => c.program !== "/pi-env").map((c) => c.cwd)
  assert.deepEqual(commands(), [])
  // An absolute one needs no resolving.
  assert.equal((await env.exec("true", { cwd: "/elsewhere" }, context)).ok, true)
  assert.deepEqual(commands(), ["/elsewhere"])
})

test("after reconnect() the file daemon is deployed to the Space that is there now", async () => {
  // Each Space reports what was uploaded to it, and refuses to run a daemon it does not have.
  const machine = () => {
    const has = { uploaded: 0, refused: 0 }
    const spacesd = new FakeSpacesd((command) => {
      const script = command.args.at(-1)
      if (command.program.includes("cua-pi-env")) {
        if (has.uploaded === 0) has.refused++
        return new Error("the daemon does not start in this test")
      }
      if (script.startsWith("uname")) return [out("Linux\nx86_64\n"), exit({ code: 0 })]
      return [exit({ code: script.startsWith("test -x") ? 1 : 0 })]
    })
    spacesd.upload = async () => void has.uploaded++
    return { has, spacesd }
  }
  const [before, after] = [machine(), machine()]
  let current = before
  const env = new SpacesExecutionEnv({ spacesd: async () => current.spacesd, id: "cua-space:test", cwd: "/work", epoch: () => 1 })
  assert.equal((await env.exists("/work/a", context)).ok, false)
  assert.equal(before.has.uploaded, 1)
  current = after
  await env.reconnect()
  assert.equal((await env.exists("/work/a", context)).ok, false)
  assert.deepEqual(after.has, { uploaded: 1, refused: 0 })
})
