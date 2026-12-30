// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The slice of the cua SDK's `SpacesdClient` (`@trycua/cua`) this package
 * uses, typed structurally so tests can stand in a fake and the adapter never
 * reaches past the SDK into the wire protocol.
 */

import { randomBytes } from "node:crypto"
import { StaleEpochError, staleEpochOf } from "./fence.js"

/** `ProcessEventKind` of `@trycua/cua`: stdout, stderr, PTY, exit (in that order, from 0). */
export const EVENT_STDOUT = 0
export const EVENT_STDERR = 1
export const EVENT_PTY = 2
export const EVENT_EXIT = 3

export interface ExitInfoLike {
  code?: number
  signal?: string
  /** The terminating signal's number on the guest's OS, also for one `signal` has no name for (SIGSEGV). */
  signalNumber?: number
  signalName?: string
  timedOut: boolean
  error?: string
  success: boolean
}

export interface ProcessEventLike {
  kind: number
  offset: bigint
  data: ArrayBuffer
  exit?: ExitInfoLike
}

export interface SpacesdProcessLike {
  pid(): number
  nextEvent(): Promise<ProcessEventLike | undefined>
  writeStdin(data: ArrayBuffer): Promise<void>
  closeStdin(): Promise<void>
  detach(): Promise<void>
}

/** `SpacesdCommand` of `@trycua/cua`. */
export interface SpacesdCommandLike {
  program: string
  args: string[]
  env: Map<string, string>
  cwd?: string
  timeoutMs?: number
  tag?: string
  stdin: boolean
  requestId?: string
  epoch?: bigint
}

export interface SpacesdLike {
  spawn(command: SpacesdCommandLike): Promise<SpacesdProcessLike>
  /** A unary `cua.env.v1` RPC with proto3-JSON in and out. */
  callJson(method: string, requestJson: string): Promise<string>
  upload(
    path: string,
    data: ArrayBuffer,
    options: { createNew: boolean; append: boolean; permissions: number; createParents: boolean } | undefined,
  ): Promise<unknown>
  download(path: string): Promise<ArrayBuffer>
}

/** What the guest's exec ledger knows about one request id (`ExecRecord`). */
export interface ExecRecord {
  state: "running" | "exited" | "lost"
  epoch: number
  exitCode?: number
  signal?: string
  timedOut: boolean
  error?: string
  outputBytes: number
  outputSha256?: string
}

const STATES: Record<string, ExecRecord["state"]> = {
  EXEC_STATE_RUNNING: "running",
  EXEC_STATE_EXITED: "exited",
  EXEC_STATE_LOST: "lost",
}

interface RecordJson {
  state?: string
  epoch?: string | number
  end?: { exitCode?: number; signal?: string; timedOut?: boolean; error?: string; lost?: boolean }
  outputBytes?: string | number
  outputSha256?: string
}

/** `ProcessService.GetExecRecord`: the record of `requestId` and the Space's current epoch. */
export async function getExecRecord(
  spacesd: SpacesdLike,
  requestId: string,
): Promise<{ record: ExecRecord | undefined; epoch: number }> {
  const raw = JSON.parse(
    await spacesd.callJson("ProcessService/GetExecRecord", JSON.stringify({ requestId })),
  ) as { record?: RecordJson; epoch?: string | number }
  const epoch = Number(raw.epoch ?? 0)
  const r = raw.record
  const state = r?.state ? STATES[r.state] : undefined
  if (!r || !state) return { record: undefined, epoch }
  const end = r.end ?? {}
  const record: ExecRecord = {
    state,
    epoch: Number(r.epoch ?? 0),
    timedOut: end.timedOut ?? false,
    outputBytes: Number(r.outputBytes ?? 0),
  }
  if (end.exitCode !== undefined) record.exitCode = end.exitCode
  if (end.signal !== undefined && end.signal !== "SIGNAL_UNSPECIFIED") record.signal = end.signal
  if (end.error) record.error = end.error
  if (r.outputSha256) record.outputSha256 = r.outputSha256
  return { record, epoch }
}

/**
 * `epoch` as the fencing token of a mutating request. cua-spacesd reads epoch 0
 * (and an absent one) as "unfenced", which would let a superseded driver write,
 * so anything but a positive safe integer is a bug in the caller and throws.
 */
export function fencingEpoch(epoch: number): bigint {
  if (!Number.isSafeInteger(epoch) || epoch < 1) {
    throw new TypeError(`a change to a Space needs a positive fencing epoch, got ${String(epoch)}`)
  }
  return BigInt(epoch)
}

/** `ProcessService.AdvanceEpoch`: raises the fencing epoch, killing older fenced processes. */
export async function advanceEpoch(
  spacesd: SpacesdLike,
  epoch: number,
): Promise<{ epoch: number; killed: number }> {
  const raw = JSON.parse(
    await spacesd.callJson("ProcessService/AdvanceEpoch", JSON.stringify({ epoch: String(fencingEpoch(epoch)) })),
  ) as { epoch?: string | number; killed?: number }
  return { epoch: Number(raw.epoch ?? 0), killed: raw.killed ?? 0 }
}

/** SIGKILL to a managed process's whole group, by tag. Never throws. */
export async function killGroup(spacesd: SpacesdLike, tag: string): Promise<void> {
  try {
    await spacesd.callJson(
      "ProcessService/SignalProcess",
      JSON.stringify({ process: { tag }, signal: "SIGNAL_KILL", processGroup: true }),
    )
  } catch {
    // Already gone.
  }
}

/** Whether `error` is the daemon's refusal of a stale fencing epoch. */
export function isStaleEpoch(error: unknown): boolean {
  const text = String((error as { message?: unknown })?.message ?? error)
  return /older than the Space's current epoch|STALE_EPOCH|StaleEpoch/i.test(text)
}

/** A `StaleEpochError` for cua-spacesd's "epoch N is older than the Space's current epoch M" refusal. */
export function staleFromMessage(epoch: number, message: string): StaleEpochError {
  const floor = /current epoch (\d+)/i.exec(message)?.[1]
  return new StaleEpochError(epoch, floor === undefined ? 0 : Number(floor), "space", { cause: new Error(message) })
}

/** What a helper command did. */
export interface ShResult {
  code: number | undefined
  stdout: string
  stderr: string
  error?: string
}

async function drain(process: SpacesdProcessLike, onStdout: (data: Buffer) => void): Promise<Omit<ShResult, "stdout">> {
  const err: Buffer[] = []
  for (;;) {
    const event = await process.nextEvent()
    if (event === undefined) return { code: undefined, stderr: Buffer.concat(err).toString("utf8"), error: "no exit" }
    if (event.kind === EVENT_STDOUT || event.kind === EVENT_PTY) onStdout(Buffer.from(event.data))
    else if (event.kind === EVENT_STDERR) err.push(Buffer.from(event.data))
    else if (event.kind === EVENT_EXIT) {
      const result: Omit<ShResult, "stdout"> = { code: event.exit?.code, stderr: Buffer.concat(err).toString("utf8") }
      if (event.exit?.error) result.error = event.exit.error
      return result
    }
  }
}

function shell(script: string, timeoutMs: number | undefined): SpacesdCommandLike {
  const command: SpacesdCommandLike = { program: "/bin/sh", args: ["-c", script], env: new Map(), stdin: false }
  if (timeoutMs !== undefined) command.timeoutMs = timeoutMs
  return command
}

/**
 * Runs `script` with `/bin/sh -c` to completion without a fencing epoch. Only
 * for scripts that read: anything that changes the Space goes through `sh`.
 */
export async function probe(
  spacesd: SpacesdLike,
  script: string,
  options: { timeoutMs?: number; onStdout?: (data: Buffer) => void } = {},
): Promise<ShResult> {
  const out: Buffer[] = []
  const done = await drain(
    await spacesd.spawn(shell(script, options.timeoutMs)),
    options.onStdout ?? ((data) => void out.push(data)),
  )
  return { ...done, stdout: Buffer.concat(out).toString("utf8") }
}

/**
 * Runs `script`, which may change the Space, with `/bin/sh -c` to completion
 * under the fencing `epoch`. The Space refuses it (`StaleEpochError`) once a
 * newer driver raised the epoch, and kills it if that happens while it runs.
 */
export async function sh(
  spacesd: SpacesdLike,
  script: string,
  options: { epoch: number; timeoutMs?: number },
): Promise<ShResult> {
  const command = shell(script, options.timeoutMs)
  command.epoch = fencingEpoch(options.epoch)
  let process: SpacesdProcessLike
  try {
    process = await spacesd.spawn(command)
  } catch (error) {
    if (staleEpochOf(error) === undefined && isStaleEpoch(error)) {
      throw staleFromMessage(options.epoch, String((error as { message?: unknown })?.message ?? error))
    }
    throw error
  }
  const out: Buffer[] = []
  const done = await drain(process, (data) => void out.push(data))
  return { ...done, stdout: Buffer.concat(out).toString("utf8") }
}

/**
 * What a guest path that must be a file is: there, or not there. A path that
 * cannot be looked at (permissions, an I/O error) throws, so a brief failure is
 * never taken for "it is gone".
 */
export async function fileState(spacesd: SpacesdLike, path: string): Promise<"present" | "missing"> {
  const file = quote(path)
  const seen = await probe(
    spacesd,
    `if [ -f ${file} ]; then exit 0; fi
why=$(LC_ALL=C ls -ld ${file} 2>&1) && { echo "not a regular file" >&2; exit 21; }
case "$why" in *"No such file or directory"*|*"Not a directory"*) exit 20 ;; esac
printf '%s\n' "$why" >&2; exit 21`,
  )
  if (seen.code === 0) return "present"
  if (seen.code === 20) return "missing"
  throw new Error(`cannot read ${path} in the Space: ${seen.stderr.trim() || seen.error || seen.code}`)
}

/** Reads one-line files; a missing or empty one is undefined and one that cannot be read throws. */
export async function readLines(spacesd: SpacesdLike, paths: readonly string[]): Promise<Array<string | undefined>> {
  const seen = await probe(
    spacesd,
    `look() {
  if v=$(LC_ALL=C cat "$1" 2>&1); then printf 'P%s\n' "$v"; return; fi
  case "$v" in *"No such file or directory"*|*"Not a directory"*) echo M; return ;; esac
  printf '%s\n' "$v" >&2; exit 21
}
${paths.map((path) => `look ${quote(path)}`).join("\n")}`,
  )
  const lines = seen.stdout.split("\n").filter((line) => line !== "")
  if (seen.code !== 0 || lines.length !== paths.length) {
    throw new Error(`cannot read ${paths.join(", ")} in the Space: ${seen.stderr.trim() || seen.error || seen.code}`)
  }
  return lines.map((line) => (line.startsWith("P") && line.length > 1 ? line.slice(1).trim() : undefined))
}

/** Where uploads wait in the Space until a fenced command moves them into place. */
export const DEFAULT_STAGING_DIR = "/var/tmp/cua-pi-durable/staging"

/**
 * Uploads under a fencing epoch. cua-spacesd's file transfer does not carry an
 * epoch, so a transfer alone could overwrite a newer driver's file. The bytes
 * therefore only ever go to a fresh name in a private staging directory, and a
 * fenced command (`sh`) moves them into place: a superseded driver can leave a
 * stray staged file, never change one that is in use.
 */
export class StagedUploads {
  readonly #spacesd: SpacesdLike
  readonly #dir: string
  readonly #epoch: number
  #prepared: Promise<void> | undefined

  constructor(spacesd: SpacesdLike, epoch: number, dir: string = DEFAULT_STAGING_DIR) {
    fencingEpoch(epoch)
    this.#spacesd = spacesd
    this.#epoch = epoch
    this.#dir = dir
  }

  /** The private directory exists, without what drivers of older epochs left in it. */
  async #prepare(): Promise<void> {
    const dir = quote(this.#dir)
    const done = await sh(
      this.#spacesd,
      `umask 077
mkdir -p ${dir} && chmod 700 ${dir} && cd ${dir} || exit 1
for f in e*-*; do
  [ -f "$f" ] || continue
  n=\${f#e}; n=\${n%%-*}
  case "$n" in ''|*[!0-9]*) continue ;; esac
  if [ "$n" -lt ${this.#epoch} ]; then rm -f -- "./$f" || exit 1; fi
done`,
      { epoch: this.#epoch },
    )
    if (done.code !== 0) throw new Error(`preparing ${this.#dir} in the Space failed: ${done.stderr || done.error || done.code}`)
  }

  /** Uploads `bytes` to a new staged file (mode 0600) and returns its path. */
  async stage(bytes: ArrayBuffer | Uint8Array): Promise<string> {
    this.#prepared ??= this.#prepare()
    await this.#prepared
    const path = `${this.#dir}/e${this.#epoch}-${randomBytes(12).toString("hex")}`
    const data =
      bytes instanceof ArrayBuffer
        ? bytes
        : (bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer)
    await this.#spacesd.upload(path, data, { createNew: true, append: false, permissions: 0o600, createParents: true })
    return path
  }

  /** Uploads `bytes` and moves them to `path` under the epoch. */
  async write(path: string, bytes: ArrayBuffer | Uint8Array, mode: number): Promise<void> {
    const staged = await this.stage(bytes)
    const done = await sh(this.#spacesd, `set -e\n${moveInto(staged, path, mode)}`, { epoch: this.#epoch })
    if (done.code !== 0) throw new Error(`writing ${path} in the Space failed: ${done.stderr || done.error || done.code}`)
  }
}

/** Shell text (for a script under `set -e`) that moves the staged file into place with `mode`. */
export function moveInto(staged: string, path: string, mode: number): string {
  const to = quote(path)
  const parent = path.slice(0, Math.max(1, path.lastIndexOf("/")))
  return [
    path.includes("/") ? `mkdir -p -- ${quote(parent)}` : ":",
    // Moving onto a link to a directory would land inside the directory.
    `if [ -L ${to} ]; then rm -f -- ${to}; elif [ -d ${to} ]; then echo ${quote(`${path} is a directory`)} >&2; exit 1; fi`,
    `chmod ${mode.toString(8).padStart(3, "0")} ${quote(staged)}`,
    `mv -f -- ${quote(staged)} ${to}`,
  ].join("\n")
}

/** A POSIX shell word. */
export function quote(text: string): string {
  return `'${text.replaceAll("'", "'\\''")}'`
}
