#!/usr/bin/env node
// The `cua` command: runs the Rust CLI shipped in the matching
// @trycua/cua-<platform> package.
import { spawn } from "node:child_process"
import { existsSync } from "node:fs"
import { createRequire } from "node:module"
import { dirname, join } from "node:path"
import { isatty } from "node:tty"

const arch = process.arch
const triple =
  process.platform === "linux"
    ? `linux-${arch}-gnu`
    : process.platform === "win32"
      ? `win32-${arch}-msvc`
      : `${process.platform}-${arch}`
const exe = process.platform === "win32" ? "cua.exe" : "cua"
const require = createRequire(import.meta.url)

let binary
try {
  binary = join(dirname(require.resolve(`@trycua/cua-${triple}/package.json`)), exe)
} catch {
  binary = undefined
}
if (!binary || !existsSync(binary)) {
  console.error(
    `cua: no CLI binary for ${triple}; install @trycua/cua on a supported platform, ` +
      "or build it with `cargo install --locked --path libs/cua/crates/cua-cli`.",
  )
  process.exit(127)
}
// This process stands in for the CLI: a signal sent to it goes on to the CLI
// instead of leaving it behind. The terminal already sends Ctrl-C and Ctrl-\
// to both, so those are passed on only without one. Register handlers before
// spawn so a fast child cannot report ready while the default disposition
// still applies, and use isatty so process.stdin is not opened lazily.
const terminal = isatty(0) || isatty(1) || isatty(2)
let child
let pendingSignal
for (const signal of ["SIGTERM", "SIGHUP", "SIGINT", "SIGQUIT"]) {
  const fromTerminal = terminal && (signal === "SIGINT" || signal === "SIGQUIT")
  process.on(signal, () => {
    if (fromTerminal) return
    if (child) child.kill(signal)
    else pendingSignal = signal
  })
}
child = spawn(binary, process.argv.slice(2), { stdio: "inherit" })
if (pendingSignal) child.kill(pendingSignal)
child.on("error", (error) => {
  console.error(`cua: ${error.message}`)
  process.exit(127)
})
child.on("exit", (code, signal) => {
  if (signal === null) process.exit(code ?? 1)
  // End the way the CLI did, so the caller sees the same signal.
  process.removeAllListeners(signal)
  process.kill(process.pid, signal)
})
