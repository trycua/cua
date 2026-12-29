// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

import assert from "node:assert/strict"
import { test } from "node:test"
import { SpacesExecutionEnv } from "../dist/env.js"
import { context, exit, FakeSpacesd } from "./fakes.mjs"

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
