// `bin/cua.js`, the npm `cua` command, around a stand-in for the Rust CLI.
import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { once } from "node:events"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { fileURLToPath } from "node:url"

const { arch, platform } = process
const skip = platform === "win32" && "the stand-in CLI is a shell script"
const triple = platform === "linux" ? `linux-${arch}-gnu` : `${platform}-${arch}`

function shim(t, script) {
  const root = mkdtempSync(join(tmpdir(), "cua-shim-"))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const pkg = join(root, "node_modules", "@trycua", `cua-${triple}`)
  mkdirSync(pkg, { recursive: true })
  writeFileSync(join(root, "package.json"), '{"type":"module"}')
  writeFileSync(join(pkg, "package.json"), "{}")
  writeFileSync(join(pkg, "cua"), `#!/bin/sh\n${script}\n`)
  chmodSync(join(pkg, "cua"), 0o755)
  copyFileSync(fileURLToPath(new URL("../bin/cua.js", import.meta.url)), join(root, "cua.js"))
  return (...args) => spawn(process.execPath, [join(root, "cua.js"), ...args], { stdio: ["ignore", "pipe", "inherit"] })
}

test("the cua command passes arguments and the exit code through", { skip }, async (t) => {
  const child = shim(t, 'echo "$1"; exit 7')("a b")
  let out = ""
  child.stdout.on("data", (chunk) => {
    out += chunk
  })
  assert.deepEqual(await once(child, "close"), [7, null])
  assert.equal(out, "a b\n")
})

test("a signal to the cua command reaches the CLI", { skip }, async (t) => {
  // The loop ends by itself, so a CLI left behind does not outlive the test.
  const child = shim(
    t,
    `trap 'echo stopped; exit 3' TERM; echo ready; i=0; while [ $i -lt 40 ]; do sleep 0.05; i=$((i+1)); done; echo orphaned`,
  )()
  let out = ""
  let sent = false
  child.stdout.on("data", (chunk) => {
    out += chunk
    if (!sent && out.includes("ready\n")) {
      sent = true
      child.kill("SIGTERM")
    }
  })
  const [status] = await once(child, "close")
  assert.equal(out, "ready\nstopped\n")
  assert.equal(status, 3)
})

test("the cua command ends by the signal that ended the CLI", { skip }, async (t) => {
  assert.deepEqual(await once(shim(t, "kill -TERM $$")(), "exit"), [null, "SIGTERM"])
})
