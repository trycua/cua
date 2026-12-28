// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { createConnection } from "node:net"
import { test } from "node:test"
import { GuestPipe } from "../dist/pipe.js"
import { exit, FakeProcess, FakeSpacesd, out } from "./fakes.mjs"

test("a local child's stdio reaches the guest process byte for byte", async () => {
  let guest
  const spacesd = new FakeSpacesd(() => {
    // Echoes stdin back on stdout; exits on "bye".
    guest = new FakeProcess([], {
      stdin: (bytes, self) => {
        const text = new TextDecoder().decode(bytes)
        self.push(out(text))
        if (text.includes("bye")) self.push(exit({ code: 0 }))
      },
    })
    return guest
  })
  const pipe = new GuestPipe({
    spacesd: async () => spacesd,
    program: async () => "/var/tmp/cua-pi-env/pi-env",
    cwd: "/work",
    epoch: () => 4,
  })
  try {
    const [program, ...args] = await pipe.command()
    const child = spawn(program, [...args, "serve", "--token", "abc"], { stdio: ["pipe", "pipe", "inherit"] })
    let echoed = ""
    child.stdout.on("data", (chunk) => (echoed += chunk.toString("utf8")))
    const exited = new Promise((resolve) => child.on("exit", resolve))
    child.stdin.write("hello ")
    await new Promise((resolve) => setTimeout(resolve, 100))
    child.stdin.write("bye")
    assert.equal(await exited, 0)
    assert.equal(echoed, "hello bye")
    const [command] = spacesd.spawned
    assert.equal(command.program, "/var/tmp/cua-pi-env/pi-env")
    assert.deepEqual(command.args, ["serve", "--token", "abc"])
    assert.equal(command.stdin, true)
    assert.equal(command.epoch, 4n)
    assert.equal(command.cwd, "/work")
    assert.match(command.tag, /^pi-env:/)
  } finally {
    await pipe.close()
  }
})

/** Connects to the pipe's socket as the local child does, without a child process. */
async function connect(pipe) {
  const [, , , socketPath] = await pipe.command()
  const socket = createConnection(socketPath)
  await new Promise((resolve) => socket.once("connect", resolve))
  socket.write(`${JSON.stringify(["serve"])}\n`)
  return socket
}

const until = async (check, what) => {
  for (let i = 0; i < 300; i++) {
    if (check()) return
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  assert.fail(`timed out waiting for: ${what}`)
}

const kills = (spacesd) => spacesd.calls.filter(([method]) => method === "ProcessService/SignalProcess")

test("a local side that closes while the guest process starts does not leave it running", async () => {
  let started
  const guest = new FakeProcess([])
  const spacesd = new FakeSpacesd(() => new Promise((resolve) => (started = () => resolve(guest))))
  const pipe = new GuestPipe({ spacesd: async () => spacesd, program: async () => "pi-env", cwd: "/work", epoch: () => 1 })
  try {
    const socket = await connect(pipe)
    await until(() => started, "the spawn")
    socket.destroy()
    await new Promise((resolve) => setTimeout(resolve, 50))
    started()
    await until(() => kills(spacesd).length === 1, "the guest being killed")
    assert.equal(kills(spacesd)[0][1].process.tag, spacesd.spawned[0].tag)
    await until(() => guest.detached, "the stream being dropped")
  } finally {
    await pipe.close()
  }
})

test("closing ends a bridge that waits for output, and one that waits for a full socket to drain", async () => {
  for (const flood of [false, true]) {
    const guest = new FakeProcess([])
    if (flood) {
      const chunk = out("x".repeat(1024 * 1024))
      for (let i = 0; i < 32; i++) guest.events.push(chunk)
    }
    const spacesd = new FakeSpacesd(() => guest)
    const pipe = new GuestPipe({ spacesd: async () => spacesd, program: async () => "pi-env", cwd: "/work", epoch: () => 1 })
    try {
      const socket = await connect(pipe)
      socket.pause()
      await until(() => spacesd.spawned.length === 1, "the spawn")
      await new Promise((resolve) => setTimeout(resolve, 100))
      assert.equal(guest.detached, false)
      socket.destroy()
      await until(() => guest.detached, "the bridge ending")
      assert.equal(kills(spacesd).length, 1)
    } finally {
      await pipe.close()
    }
  }
})
