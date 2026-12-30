// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Keeps a Space consistent with a Pi Durable conversation log across crashes.
 *
 * Pi Durable records a tool call's intent before running it and its result
 * entry after. A crash in between leaves the call's effect on the sandbox
 * unknown; by default Pi then reports the call as interrupted and the sandbox
 * keeps whatever partial state the crash left. `durableSpaces()` closes that
 * gap for the tools it wraps (by default `bash`, `write` and `edit`):
 *
 * - Mutating calls run one at a time per Space. After a call's effects and
 *   before its result entry is committed, the Space is checkpointed and the
 *   checkpoint recorded in the conversation's `cua.space` document, keyed by
 *   the call (and, once known, its result entry). The state before a call is
 *   therefore always the newest recorded checkpoint.
 * - Every command carries an idempotency key and the Space's fencing epoch.
 *   cua-spacesd records each key in its exec ledger before the command starts.
 * - When Pi recovers an interrupted call, the wrapper asks the ledger: an
 *   exited command's recorded outcome is adopted, a running one is reattached,
 *   and a command that was never started simply runs. Only when the outcome
 *   is unknown (the command was lost with its daemon, or a file tool was cut
 *   off mid-write) is the Space restored to the checkpoint before the call,
 *   with a new epoch that fences anything still running from the old one.
 *   The call then reruns (tools listed in `rerun`) or ends with an
 *   `interrupted` result that says the sandbox was restored.
 * - A forked conversation gets its own Space, forked from the checkpoint its
 *   parent recorded at or before the fork entry.
 *
 * That is checkpoint mode. Transactional mode (see `mode`) replaces the
 * per-call checkpoint with a diff of the workspace committed in the same log
 * transaction as the call's outcome: the log holds a content-addressed image
 * of the workspace, recovery makes the Space equal to it, and nothing is
 * checkpointed per call. `mode: "auto"` (the default) picks transactional mode
 * for small workspaces and falls back to checkpoint mode, permanently, when a
 * limit is crossed.
 *
 * A Space belongs to one log. Each log gets a random id, kept in its
 * `cua.space.identity` document; default Space names derive from it, and a
 * marker in the Space names the log that owns it. A Space that belongs to
 * another log is refused before anything in it changes.
 *
 * Both modes are fenced by the session epoch (`epoch`, or `CUA_SESSION_EPOCH`):
 * commands carry at least that epoch, the Space is advanced to it when first
 * used, and a refusal by the Space or the log as stale halts the driver with
 * `StaleEpochError` instead of becoming a tool result.
 */

import { createHash, randomUUID } from "node:crypto"
import type { Context, JsonValue } from "@earendil-works/chord"
import { BACKGROUND_CONTEXT } from "@earendil-works/chord/context"
import {
  type ConversationId,
  defineDoc,
  defineExtension,
  type EnvTarget,
  type Extension,
  type HarnessOptions,
  type Session,
  type ToolExecutionApi,
  type ToolExecutionResult,
  type ToolRegistration,
  wrapTool,
} from "@earendil-works/pi-durable"
import type { ExecutionEnv } from "@earendil-works/pi-durable/env"
import { SpacesExecutionEnv, type SpacesExecutionEnvOptions } from "./env.js"
import { type Fence, HaltError, haltOf, type StaleEpochError, staleEpochOf } from "./fence.js"
import {
  CheckpointConflictError,
  checkpointLabel,
  CheckpointNotFoundError,
  type SnapshotProvider,
  type SpaceProvider,
  type SpaceWriter,
} from "./providers.js"
import { advanceEpoch, getExecRecord, isStaleEpoch, quote, readLines, sh, staleFromMessage } from "./spacesd.js"
import {
  applyDiff,
  backgroundProcesses,
  capture,
  DEFAULT_TRANSACTIONAL_LIMITS,
  diff,
  filesOf,
  type ImageState,
  type Manifest,
  reconcile,
  scan,
  type TransactionalLimits,
  TransactionalLimitExceeded,
  TransactionalUnsupported,
} from "./transactional.js"

/** One recorded checkpoint of a conversation's Space. */
export type CheckpointRecord = {
  /** Checkpoint id (`SnapshotProvider`). */
  id: string
  /** The tool call whose effects it captures; absent for the base state. */
  callId?: string
  /** The tool task of that call. */
  taskId?: number
  /** That call's result entry, filled in once committed. */
  entryId?: number
}

/** The `cua.space` document: which Space a conversation uses and its recorded checkpoints. */
export type SpaceState = {
  owner?: number
  space?: string
  epoch?: number
  checkpoints?: CheckpointRecord[]
  /** A restore in progress: redone on recovery before anything else. */
  restoring?: { to: string; epoch: number }
  /** Set once this conversation has fallen back to checkpoint mode for good, and why. */
  mode?: "checkpoint"
  modeReason?: string
}

/**
 * Rewindable and forked as of the fork entry, so a fork sees exactly the
 * checkpoints its parent had recorded at that entry.
 */
export const SpaceDoc = defineDoc<SpaceState>({
  kind: "cua.space",
  version: 1,
  scope: "conversation",
  history: "rewindable",
  fork: "asOf",
  initial: () => ({}),
})

/**
 * Transactional mode's image of the workspace: rewindable and forked as of
 * the fork entry, like `SpaceDoc`, so a fork rebuilds its own Space from the
 * workspace its parent had at that entry.
 */
export const ImageDoc = defineDoc<ImageState>({
  kind: "cua.space.image",
  version: 1,
  scope: "conversation",
  history: "rewindable",
  fork: "asOf",
  initial: () => ({}),
})

/**
 * The log's identity: random, generated once, first writer wins. Conversation
 * ids start at the same number in every log, so they cannot tell logs apart.
 */
export const IdentityDoc = defineDoc<{ id?: string }>({
  kind: "cua.space.identity",
  version: 1,
  scope: "session",
  initial: () => ({}),
})

/** A checkpoint some Space holds. */
type HeldCheckpoint = { space: string; id: string }

/**
 * Checkpoints to account for besides the recorded ones: `pending` are being
 * taken (noted before they are, so a crash cannot leak one), `garbage` are no
 * longer referenced and stay listed until the provider has deleted them.
 */
type CheckpointLedger = {
  pending?: Array<HeldCheckpoint & { conversation: number }>
  garbage?: HeldCheckpoint[]
}

const LedgerDoc = defineDoc<CheckpointLedger>({
  kind: "cua.space.checkpoints",
  version: 1,
  scope: "session",
  initial: () => ({}),
})

/** What durable Spaces need of the log outside a tool call. */
type SpaceLog = Pick<Session, "snapshot"> & Partial<Pick<Session, "commit">>

/** Per tool call: whether effects started, and the outcome once known. Retired with the task. */
type CallState = {
  /** Effects may have started, under this epoch, in this incarnation of the Space. */
  started?: {
    epoch: number
    incarnation?: string
    /** Transactional mode: the Space must be made equal to the image before this call runs (again). */
    undo?: { rerun: boolean }
    /** The epoch of the call's idempotency keys when it differs from `epoch` (the session epoch moved on after the call started). */
    keyEpoch?: number
  }
  /** The tool's result, its streamed output (tail) and last details, or the error it threw. */
  outcome?: {
    result?: JsonValue
    output?: string
    dropped?: Skip
    details?: JsonValue
    thrown?: string
    incarnation?: string
  }
  /** This call's outcome was unknown, so the Space was restored to `to` under `epoch`; `rerun` says what follows. */
  restored?: { to: CheckpointRecord; epoch: number; rerun: boolean }
}

type Skip = { bytes: number; newlines: number; endsWithNewline: boolean }

/** Streamed output kept to replay an adopted outcome; the tool keeps at most a tail of this. */
const MAX_CAPTURE = 1024 * 1024

const CallDoc = defineDoc<CallState>({
  kind: "cua.space.call",
  version: 1,
  scope: "task",
  initial: () => ({}),
})

export interface DurableSpacesOptions {
  spaces: SpaceProvider
  snapshots: SnapshotProvider
  /** Working directory in each Space (and the default agent `cwd`). */
  cwd: string
  /**
   * The Space of a conversation. Default `pi-<hash of the log's random id, the
   * namespace and the conversation id>`, which no other log uses. A conversation
   * that already recorded its Space keeps that name.
   */
  spaceName?: (conversationId: ConversationId) => string
  /** Separates the default Space names of several `durableSpaces()` on one log. Default `"default"`. */
  namespace?: string
  /**
   * Who may use a Space. Default `"exclusive"`: the first log to use a Space owns
   * it for good, and any other log is refused with a permanent `HaltError`.
   * `"leased"` is for a coordinator that leases one durable Space to one session
   * at a time: a session with a newer epoch takes the Space over from the log
   * that had it. Needs a session epoch.
   */
  spaceOwnership?: "exclusive" | "leased"
  /** Tools to wrap. Default `["bash", "write", "edit"]`. */
  tools?: readonly string[]
  /**
   * Tools that rerun after a restore when their outcome is unknown. Default
   * `["write", "edit"]`: given the restored state they are deterministic. A
   * tool whose own `replay` is `"safe"` also reruns. Others end with an
   * `interrupted` result.
   */
  rerun?: readonly string[]
  /** Passed to each `SpacesExecutionEnv`. */
  env?: Pick<SpacesExecutionEnvOptions, "shell" | "piEnvPath" | "onLog">
  /**
   * How a Space is kept consistent with the log. Default `"auto"`.
   * - `"checkpoint"`: a Space (or workspace) checkpoint per call.
   * - `"transactional"`: the call's workspace diff is committed with its
   *   outcome; no per-call checkpoint. Refuses a workspace over `transactional`'s
   *   limits instead of falling back.
   * - `"auto"`: transactional while the Space is container-like, the workspace
   *   is within the limits and no wrapped command leaves processes running;
   *   otherwise checkpoint, for good from that call on. A conversation that
   *   already has checkpoints keeps using them.
   */
  mode?: "auto" | "transactional" | "checkpoint"
  /** Limits of transactional mode: files (1000), bytes (16 MiB) and paths left out of the image. */
  transactional?: Partial<TransactionalLimits>
  /**
   * The session epoch, a number that only grows (the coordinator issues one
   * per drive attempt). Default: `CUA_SESSION_EPOCH`. Commands carry at least
   * this epoch and a Space is advanced to it when first used, so any older
   * driver is cut off.
   */
  epoch?: number
  /**
   * The fence of the log this driver writes to (`openFencedSqlite().fence`).
   * It is checked before each call and before live output is forwarded; once
   * it reports a newer epoch the call halts with `StaleEpochError`.
   */
  fence?: Fence
  /**
   * Called once when the Space or the log refuses this driver as stale (a newer
   * epoch owns the session). The error is also thrown up through the tool; Pi
   * may still try to record it, which the fenced log then refuses, so a driver
   * should stop on this callback (see `runDurableSession`).
   */
  onStale?: (error: StaleEpochError) => void
  /**
   * Called once when the driver must halt for a reason other than staleness
   * (see `HaltError`). The error is also thrown; Pi may record that throw as a
   * tool result unless the log's fence is halted too, which `runDurableSession`
   * does from this callback.
   */
  onHalt?: (error: HaltError) => void
  /**
   * How many of a conversation's newest checkpoints to keep; older ones are
   * deleted once no conversation of the log refers to them. Rewinding or forking
   * to an entry whose checkpoint was deleted then fails. Default: keep every
   * recorded checkpoint, since the history can still reach it. Checkpoints that
   * were taken but never recorded are always deleted.
   */
  checkpointRetention?: number
  /**
   * Where a Space records which life it is in. Default
   * `/var/tmp/cua-pi-durable/incarnation`. The Space's owner marker and the
   * upload staging directory are kept next to it.
   */
  incarnationMarker?: string
  /** Observes recovery decisions (for logs and tests). */
  onRecovery?: (event: RecoveryEvent) => void
  /**
   * Called at each step of a wrapped call (`call`, `started`, `outcome`,
   * `checkpointed`, `recorded`), for logs and fault-injection tests.
   */
  trace?: (point: string, callId: string) => void
}

export type RecoveryEvent = (
  | { kind: "adopted"; conversationId: number; callId: string; via: "result" | "ledger" }
  | { kind: "reattached"; conversationId: number; callId: string }
  | { kind: "restored"; conversationId: number; callId: string; checkpoint: string; epoch: number }
  | { kind: "forked"; conversationId: number; space: string; from: string }
  | { kind: "rebuilt"; conversationId: number; space: string; from: string }
  /** Transactional mode: the Space was made equal to the log's image (`files` written or deleted) under `epoch`. */
  | { kind: "reverted"; conversationId: number; callId: string; files: number; epoch: number }
  /** Transactional mode: the Space was rebuilt from the log's image (lost, replaced or forked). */
  | { kind: "reimaged"; conversationId: number; callId: string; files: number }
  /** The conversation fell back to checkpoint mode, for good. */
  | { kind: "mode"; conversationId: number; callId: string; to: "checkpoint"; reason: string }
) & {
  /** The mode the decision was taken in. */
  mode: "checkpoint" | "transactional"
}

/** One Space as used by one process: its environment and a lock that serializes mutating calls. */
class Binding {
  readonly name: string
  readonly env: SpacesExecutionEnv
  epoch: number
  /**
   * Which life of the Space this is: it changes when a lost Space is rebuilt
   * from a stored checkpoint, so effects recorded in an earlier life are
   * known to be gone.
   */
  readonly incarnation: string
  /** A refusal of this Space's epoch fence seen by its environment: a newer driver owns the session. */
  stale: StaleEpochError | undefined
  /** The Space's kind (`container`, `microvm`, ...), once asked. */
  kind: Promise<string | undefined> | undefined
  #tail: Promise<unknown> = Promise.resolve()

  constructor(
    name: string,
    epoch: number,
    incarnation: string,
    make: (binding: Binding) => SpacesExecutionEnv,
  ) {
    this.name = name
    this.epoch = epoch
    this.incarnation = incarnation
    this.env = make(this)
  }

  /** Run `work` after every earlier call on this Space. */
  serialize<T>(work: () => Promise<T>): Promise<T> {
    const run = this.#tail.then(work, work)
    this.#tail = run.catch(() => {})
    return run
  }
}

export interface DurableSpaces {
  /** For `HarnessOptions.env`. */
  env: NonNullable<HarnessOptions["env"]>
  /** Install in the Harness registry; wraps the mutating tools. */
  extension: Extension
  /**
   * Raises the epoch of the existing Space `name` to this driver's session
   * epoch now (not at first use), cutting off older drivers' processes at
   * once. A Space already at or above the epoch is left alone; no-op when the
   * Space does not exist or no session epoch is configured. Throws
   * `StaleEpochError` if the Space refuses the epoch as stale. `log` (the
   * Harness) tells whose log this is: without it, a Space that already has an
   * owner is left for the first use, which checks the owner first (unless
   * `spaceOwnership` is `"leased"`).
   */
  raiseEpoch(name: string, log?: Pick<Session, "snapshot" | "commit">, context?: Context): Promise<void>
  /**
   * Makes the Space of `conversationId` exist and match the log now, without
   * a tool call: a lost Space is rebuilt from the conversation's newest
   * checkpoint (checkpoint mode) or from the log's workspace image
   * (transactional mode). Call it before reporting a conversation done, since
   * a Space lost after the last call would otherwise never be touched. `reader`
   * is the Harness (or any `Session`).
   */
  ensureSpace(
    reader: Pick<Session, "snapshot" | "commit">,
    conversationId: ConversationId,
    context: Context,
  ): Promise<void>
  /** The Space name of a conversation in this process. */
  spaceOf(conversationId: ConversationId): string | undefined
  /** Stop every file daemon pipe. */
  close(): Promise<void>
}

function hash(text: string): string {
  return createHash("sha256").update(text).digest("hex").slice(0, 32)
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

type EventBody = RecoveryEvent extends infer E ? (E extends unknown ? Omit<E, "mode"> : never) : never

/** The session epoch from `CUA_SESSION_EPOCH`, if set to a positive integer. */
function sessionEpochFromEnv(): number | undefined {
  const value = Number(process.env.CUA_SESSION_EPOCH)
  return Number.isSafeInteger(value) && value > 0 ? value : undefined
}

/** How often streamed output re-reads the log's fence. */
const FENCE_INTERVAL_MS = 200

/** Pauses between attempts of a checkpoint operation that failed for a reason that may pass. */
const RETRY_DELAYS_MS = [100, 400, 1600]

/** Checkpoint records kept in the document itself; older ones stay readable through its history. */
const MAX_RECORDS = 64

/** Most unreferenced checkpoints deleted after one call. */
const SWEEP = 8

/** Builds the environment factory and the extension that keep Spaces consistent with the log. */
export function durableSpaces(options: DurableSpacesOptions): DurableSpaces {
  const mode = options.mode ?? "auto"
  const limits: TransactionalLimits = {
    ...DEFAULT_TRANSACTIONAL_LIMITS,
    ...Object.fromEntries(Object.entries(options.transactional ?? {}).filter(([, v]) => v !== undefined)),
  }
  const sessionEpoch = options.epoch ?? sessionEpochFromEnv()
  const leased = options.spaceOwnership === "leased"
  if (leased && sessionEpoch === undefined) {
    throw new TypeError('spaceOwnership "leased" needs a session epoch (`epoch` or CUA_SESSION_EPOCH)')
  }
  const retention = options.checkpointRetention
  if (retention !== undefined && (!Number.isSafeInteger(retention) || retention < 1)) {
    throw new TypeError(`checkpointRetention must be a positive integer, got ${retention}`)
  }
  /**
   * Where a Space records which life it is in. A Space without one is new:
   * just created, or rebuilt (or forked) by a process that did not finish.
   * It is written only after the Space holds its checkpoint's state.
   */
  const marker = options.incarnationMarker ?? "/var/tmp/cua-pi-durable/incarnation"
  const markerDir = marker.slice(0, Math.max(1, marker.lastIndexOf("/")))
  /** Which log owns the Space. */
  const ownerMarker = `${markerDir}/owner`
  const staging = `${markerDir}/staging`
  let reportedStale = false
  const reportStale = (error: StaleEpochError) => {
    if (reportedStale) return
    reportedStale = true
    try {
      options.onStale?.(error)
    } catch {
      // The callback must not mask the refusal.
    }
  }
  let reportedHalt = false
  const reportHalt = (error: HaltError) => {
    if (reportedHalt) return
    reportedHalt = true
    try {
      options.onHalt?.(error)
    } catch {
      // The callback must not mask the failure.
    }
  }
  const emit = (event: EventBody, in_: "checkpoint" | "transactional" = "checkpoint") =>
    options.onRecovery?.({ ...event, mode: in_ } as RecoveryEvent)
  const namespace = options.namespace ?? "default"
  const spaceName = (log: string, id: ConversationId) =>
    options.spaceName?.(id) ?? `pi-${hash(JSON.stringify([log, namespace, id]))}`
  const wrapped = new Set(options.tools ?? ["bash", "write", "edit"])
  const rerun = new Set(options.rerun ?? ["write", "edit"])
  // After transactional mode's undo the workspace is exactly as before the call, so
  // any tool may run again by default (effects outside the workspace are not undone).
  const rerunTx = new Set(options.rerun ?? ["write", "edit", "bash", "powershell"])
  const bindings = new Map<number, Promise<Binding>>()
  const names = new Map<number, string>()

  let identity: Promise<string> | undefined
  /** The log's id, generated and committed on first use. */
  const identify = (log: SpaceLog, context: Context): Promise<string> => {
    if (identity === undefined) {
      const reading = (async () => {
        const known = (await log.snapshot(IdentityDoc, context))?.id
        if (known !== undefined) return known
        if (typeof log.commit !== "function") {
          throw new Error("durableSpaces: this log has no Space identity yet and cannot be written here; pass the Harness")
        }
        let id: string = randomUUID()
        await log.commit(async (tx) => {
          const doc = await tx.doc(IdentityDoc)
          if (doc.id === undefined) doc.id = id
          else id = doc.id
        }, context)
        return id
      })()
      identity = reading
      reading.catch(() => {
        if (identity === reading) identity = undefined
      })
    }
    return identity
  }

  const makeEnv = (name: string) => (binding: Binding) =>
    new SpacesExecutionEnv({
      stagingDir: staging,
      ...options.env,
      spacesd: () => options.spaces.spacesd(name),
      id: `cua-space:${name}`,
      cwd: options.cwd,
      epoch: () => binding.epoch,
      onStale: (error) => {
        binding.stale ??= error
        reportStale(error)
      },
    })

  /** The Space of `conversationId`, created or forked on first use. */
  const bind = (
    conversationId: ConversationId,
    state: Readonly<SpaceState> | undefined,
    log: SpaceLog,
    context: Context,
  ): Promise<Binding> => {
    const key = conversationId as number
    let binding = bindings.get(key)
    if (binding === undefined) {
      binding = open(conversationId, state, log, context)
      bindings.set(key, binding)
      binding.catch(() => bindings.delete(key))
    }
    return binding.then((b) => {
      if ((state?.epoch ?? 0) > b.epoch && state?.owner === key) b.epoch = state.epoch ?? 0
      return b
    })
  }

  const epochOf = async (name: string): Promise<number> =>
    (await getExecRecord(await options.spaces.spacesd(name), "epoch-probe")).epoch

  const staleSpace = (epoch: number, current: number): StaleEpochError => {
    const stale = staleFromMessage(epoch, `epoch ${epoch} is older than the Space's current epoch ${current}`)
    reportStale(stale)
    return stale
  }

  /** Stops the driver: `permanent` when a new attempt cannot help. */
  const halting = (text: string, permanent: boolean, cause?: unknown): HaltError => {
    const halt = new HaltError(text, permanent, cause === undefined ? undefined : { cause })
    reportHalt(halt)
    return halt
  }

  const foreign = (name: string, owner: string): HaltError =>
    halting(
      `Space ${name} belongs to another conversation log (${owner}); nothing in it was changed. Give each log its own Space, or, when a coordinator leases one Space to one session at a time, set spaceOwnership: "leased"`,
      true,
    )

  /** Throws when a newer driver owns the log. */
  const verifyLog = async () => {
    try {
      await options.fence?.check()
    } catch (error) {
      const refused = staleEpochOf(error)
      if (refused) reportStale(refused)
      throw error
    }
  }

  /** Throws when this driver may no longer change the Space `name`: it is stale, or the Space is another log's. */
  const verify = async (name: string, epoch: number, log: string) => {
    await verifyLog()
    if (!(await options.spaces.exists(name))) return
    const current = await epochOf(name)
    if (current > epoch) throw staleSpace(epoch, current)
    if (leased) return // The epoch decides who holds a leased Space.
    const [owner] = await readLines(await options.spaces.spacesd(name), [ownerMarker])
    if (owner !== undefined && owner !== log) throw foreign(name, owner)
  }

  const writerFor = (name: string, epoch: number, log: string): SpaceWriter => ({
    epoch,
    verify: () => verify(name, epoch, log),
  })
  const writer = async (binding: Binding): Promise<SpaceWriter> => writerFor(binding.name, binding.epoch, await identity!)

  /**
   * Runs a checkpoint operation, again after a pause when it failed for a reason
   * that may pass (a store that could not be read). A checkpoint that is known not
   * to exist ends the session for good; one that stays unreachable halts this
   * attempt only, and nothing is recorded as the call's result.
   */
  const durably = async <T>(what: string, work: () => Promise<T>, missing: (error: CheckpointNotFoundError) => string): Promise<T> => {
    for (let attempt = 0; ; attempt++) {
      try {
        return await work()
      } catch (error) {
        const refused = staleEpochOf(error)
        if (refused) {
          reportStale(refused)
          throw error
        }
        if (haltOf(error) || error instanceof CheckpointConflictError) throw error
        if (error instanceof CheckpointNotFoundError) {
          if (sessionEpoch === undefined) throw new Error(missing(error), { cause: error })
          throw halting(missing(error), true, error)
        }
        if (attempt >= RETRY_DELAYS_MS.length) {
          const text = `${what} failed: ${message(error)}`
          if (sessionEpoch === undefined) throw new Error(text, { cause: error })
          throw halting(text, false, error)
        }
        await sleep(RETRY_DELAYS_MS[attempt]!)
      }
    }
  }

  /**
   * Claims the Space for this log and, once it holds its state, records which
   * life it is in. The claim is one atomic step (a hard link never replaces an
   * existing marker), so of two logs racing for a Space exactly one gets it.
   */
  const mark = async (name: string, epoch: number, log: string, incarnation: string) => {
    const owner = quote(ownerMarker)
    const life = quote(marker)
    const done = await sh(
      await options.spaces.spacesd(name),
      `set -e
# The working directory exists before anything (the file daemon) starts in it.
mkdir -p ${quote(options.cwd)}
umask 077
mkdir -p ${quote(markerDir)}
if [ "$(cat ${owner} 2>/dev/null || :)" != ${log} ]; then
  printf '%s\\n' ${log} > ${owner}.$$.tmp
  sync
  ${leased ? `mv -f ${owner}.$$.tmp ${owner}` : `ln ${owner}.$$.tmp ${owner} 2>/dev/null || [ -e ${owner} ] || { echo "cannot create the owner marker" >&2; exit 1; }
  rm -f ${owner}.$$.tmp`}
fi
now=$(cat ${owner})
if [ "$now" != ${log} ]; then printf '%s\\n' "$now"; exit 30; fi
if [ "$(cat ${life} 2>/dev/null || :)" != ${quote(incarnation)} ]; then
  printf '%s\\n' ${quote(incarnation)} > ${life}.$$.tmp
  sync
  mv -f ${life}.$$.tmp ${life}
fi
sync`,
      { epoch },
    )
    if (done.code === 30) throw foreign(name, done.stdout.trim())
    if (done.code !== 0) throw new Error(`Space ${name}: recording its owner failed: ${done.stderr || done.error || done.code}`)
  }

  const open = async (
    conversationId: ConversationId,
    state: Readonly<SpaceState> | undefined,
    source: SpaceLog,
    context: Context,
  ): Promise<Binding> => {
    const log = await identify(source, context)
    const own = state?.owner === (conversationId as number) && state.space !== undefined
    const name = own ? state.space! : spaceName(log, conversationId)
    names.set(conversationId as number, name)
    const last = state?.checkpoints?.at(-1)
    // A fork's record is its parent's, as of the fork entry.
    const forked = !own && last !== undefined && state?.space !== undefined && state.space !== name

    // Look first, change nothing: which epoch the Space is at, whose it is, which life it is in.
    const exists = await options.spaces.exists(name)
    const current = exists ? await epochOf(name) : 0
    const recorded = own ? (state?.epoch ?? 0) : 0
    let epoch: number
    if (sessionEpoch === undefined) {
      // Epoch 0 would be unfenced: a conversation's commands carry at least 1, and what the Space is at.
      epoch = Math.max(1, state?.epoch ?? 0, current)
    } else {
      // Never below the session epoch; above it only to stay ahead of a bump an earlier
      // driver of this session made (a restore), so its processes are fenced as well.
      epoch = recorded >= sessionEpoch ? recorded + 1 : sessionEpoch
      // The Space may already stand at exactly this epoch without this log having raised it: an
      // earlier session's driver on a shared durable Space bumped itself past its session epoch (a
      // restore or revert), or an earlier driver of this session died before recording its bump.
      // Running at the same epoch would not fence that driver's processes, and the keys of this
      // log's commands (conversation:call:n@epoch) could meet the other log's, so the Space would
      // replay its results instead of running them.
      if (recorded < sessionEpoch && current === epoch) epoch = current + 1
      if (current > epoch) throw staleSpace(epoch, current)
    }
    let incarnation: string | undefined
    if (exists) {
      const [owner, life] = await readLines(await options.spaces.spacesd(name), [ownerMarker, marker])
      if (owner !== undefined && owner !== log && !leased) throw foreign(name, owner)
      incarnation = life
      await fenceSpace(name, epoch)
    }

    if (incarnation === undefined) {
      const by = () => writerFor(name, epoch, log)
      if (forked) {
        await durably(
          `forking Space ${name} from checkpoint ${last.id}`,
          () => options.snapshots.fork(last.id, state!.space!, name, by()),
          (error) => `Space ${name} cannot be forked from ${state!.space}: checkpoint ${last.id} no longer exists (${error.message})`,
        )
        emit({ kind: "forked", conversationId: conversationId as number, space: name, from: last.id })
      } else if (last) {
        // This conversation's Space is gone (or its rebuild was cut off):
        // build it again from the newest checkpoint, which only a provider
        // that keeps checkpoints outside the Space can do.
        await durably(
          `Space ${name} was lost and restoring checkpoint ${last.id}`,
          () => options.snapshots.fork(last.id, name, name, by()),
          (error) =>
            `its checkpoints were kept only inside Space ${name}, which was lost: use a CheckpointStore or mode "transactional" (checkpoint ${last.id}: ${error.message})`,
        )
        emit({ kind: "rebuilt", conversationId: conversationId as number, space: name, from: last.id })
      } else {
        await options.spaces.ensure(name)
      }
      options.spaces.invalidate?.(name)
      // A machine built from a checkpoint comes with the epoch it was checkpointed at (for a fork, its
      // parent's), and with the processes of that time. Go above it, unless a newer driver put it there.
      const inherited = await epochOf(name)
      if (inherited > epoch || (inherited === epoch && last !== undefined && options.snapshots.wholeMachine === true)) {
        await verifyLog()
        if (inherited > epoch && sessionEpoch !== undefined && !forked && options.fence === undefined) throw staleSpace(epoch, inherited)
        epoch = inherited + 1
      }
      await fenceSpace(name, epoch)
      incarnation = randomUUID()
    }
    await mark(name, epoch, log, incarnation)
    return new Binding(name, epoch, incarnation, makeEnv(name))
  }

  /** Raises the Space's epoch to `epoch`, cutting off older drivers; a Space that is ahead means this driver is stale. */
  const fenceSpace = async (name: string, epoch: number) => {
    try {
      await advanceEpoch(await options.spaces.spacesd(name), epoch)
    } catch (error) {
      if (staleEpochOf(error) || haltOf(error)) throw error
      if (isStaleEpoch(error)) {
        const stale = staleFromMessage(epoch, String((error as Error)?.message ?? error))
        reportStale(stale)
        throw stale
      }
      // Anything else leaves the fence unestablished: halt, never record it as a tool result.
      const text = String((error as Error)?.message ?? error)
      const unsupported = /not a JSON-callable|unknown method|unimplemented|not implemented|not supported|no such method/i.test(text)
      const halt = new HaltError(
        unsupported
          ? `this cua SDK or cua-spacesd does not support ProcessService/AdvanceEpoch (${text}); the epoch fence needs a newer @trycua/cua (the SDK built from the same release as cua-spacesd with the process.exec_ledger capability)`
          : `raising the Space epoch to ${epoch} failed: ${text}`,
        unsupported,
        { cause: error },
      )
      reportHalt(halt)
      throw halt
    }
  }

  /**
   * Whether the Space's epoch is ahead of `binding`'s (a newer driver advanced it), and if the
   * Space cannot be reached at all, why. A failed call is classified here, not by its text.
   */
  const probeSpace = async (name: string, epoch: number): Promise<{ ahead?: StaleEpochError; unreachable?: string }> => {
    if (sessionEpoch === undefined) return {}
    try {
      const current = await epochOf(name)
      if (current > epoch) return { ahead: staleFromMessage(epoch, `epoch ${epoch} is older than the Space's current epoch ${current}`) }
    } catch (error) {
      return { unreachable: message(error) }
    }
    return {}
  }
  /**
   * A call failed and the Space cannot be reached: it is gone or its host is down. That is not
   * a tool result the model should see (it would only see transport errors for every later call
   * and the run would end `done` with the work undone). Halt the driver, transiently, so the
   * re-driver resumes it once the Space is back; an unrecorded call is simply run again.
   */
  const haltIfUnreachable = async (name: string, epoch: number) => {
    const { unreachable } = await probeSpace(name, epoch)
    if (unreachable === undefined) return
    throw halting(`the Space ${name} cannot be reached (${unreachable}); the session is resumed when it is back`, false)
  }

  const env = async (target: EnvTarget, context: Context): Promise<ExecutionEnv> => {
    const state = await target.read.snapshot(SpaceDoc, target.conversationId, context)
    // At run time the reader is the Harness, which can also commit: the log's identity is written on first use.
    const binding = await bind(target.conversationId, state, target.read as SpaceLog, context)
    if (target.cwd !== undefined) binding.env.cwd = target.cwd
    return binding.env
  }

  /** Labels are unique per log, Space, life of the Space and call, so a label is never taken by another state. */
  const labelOf = async (binding: Binding, conversation: number, call: string): Promise<string> =>
    checkpointLabel(binding.name, `${conversation}-${call}-${binding.incarnation}-${await identity!}`)

  /** Notes (in a commit) that the checkpoint `id` of the conversation is about to be taken. */
  const expect = (ledger: CheckpointLedger, held: HeldCheckpoint, conversation: number) => {
    const same = (other: HeldCheckpoint) => other.space === held.space && other.id === held.id
    ledger.garbage = (ledger.garbage ?? []).filter((other) => !same(other))
    ledger.pending = (ledger.pending ?? []).filter((other) => !same(other))
    ledger.pending.push({ ...held, conversation })
  }

  /** Takes checkpoint `label` of the Space as it is now; returns its id. */
  const takeCheckpoint = async (api: ToolExecutionApi, binding: Binding, label: string, context: Context): Promise<string> => {
    const take = async (as: string) =>
      durably(
        `checkpointing Space ${binding.name}`,
        async () => options.snapshots.checkpoint(binding.name, as, await writer(binding)),
        (error) => message(error),
      )
    try {
      return await take(label)
    } catch (error) {
      if (!(error instanceof CheckpointConflictError)) throw error
      // The label holds another state, which is not ours to replace: use a new one.
      const fresh = checkpointLabel(binding.name, randomUUID())
      const conversation = api.conversationId as number
      await api.commit(async (tx) => {
        const ledger = await tx.doc(LedgerDoc)
        ledger.pending = (ledger.pending ?? []).filter((held) => held.id !== label || held.space !== binding.name)
        expect(ledger, { space: binding.name, id: fresh }, conversation)
      }, context)
      return take(fresh)
    }
  }

  /**
   * Deletes checkpoints of this Space that nothing refers to any more. One whose
   * deletion fails stays listed and is tried again after a later call.
   */
  const sweep = async (api: ToolExecutionApi, binding: Binding, context: Context) => {
    const remove = options.snapshots.remove?.bind(options.snapshots)
    if (remove === undefined) return
    const garbage = (await api.snapshot(LedgerDoc, context))?.garbage?.filter((held) => held.space === binding.name) ?? []
    if (garbage.length === 0) return
    const conversations: ConversationId[] = []
    await api.commit(async (tx) => {
      conversations.length = 0
      let cursor: Parameters<typeof tx.scanConversations>[2]
      do {
        const page = await tx.scanConversations({}, 100, cursor)
        conversations.push(...page.items.map((item) => item.id))
        cursor = page.next
      } while (cursor !== undefined)
    }, context)
    const live = new Set((await api.snapshot(LedgerDoc, context))?.pending?.map((held) => held.id))
    for (const id of conversations) {
      const state = await api.snapshot(SpaceDoc, id, context)
      for (const checkpoint of state?.checkpoints ?? []) live.add(checkpoint.id)
      if (state?.restoring) live.add(state.restoring.to)
    }
    const deleted: string[] = []
    const failed: string[] = []
    try {
      const by = await writer(binding)
      for (const held of garbage.filter((g) => !live.has(g.id)).slice(0, SWEEP)) {
        try {
          await remove(binding.name, held.id, by)
          deleted.push(held.id)
        } catch (error) {
          const refused = staleEpochOf(error)
          if (refused) {
            reportStale(refused)
            throw error
          }
          if (haltOf(error)) throw error
          failed.push(held.id)
        }
      }
    } finally {
      if (deleted.length > 0 || failed.length > 0) {
        await api.commit(async (tx) => {
          const ledger = await tx.doc(LedgerDoc)
          const among = (ids: string[]) => (g: HeldCheckpoint) => g.space === binding.name && ids.includes(g.id)
          const left = (ledger.garbage ?? []).filter((g) => !among(deleted)(g)).map((g) => ({ ...g }))
          // Failed ones go last, so that they cannot keep the others from being deleted.
          ledger.garbage = [...left.filter((g) => !among(failed)(g)), ...left.filter(among(failed))]
        }, context)
      }
    }
  }

  /** Records a checkpoint taken after `api`'s call and fills the previous record's result entry. */
  const record = async (api: ToolExecutionApi, binding: Binding, checkpoint: CheckpointRecord, context: Context) => {
    const conversation = api.conversationId as number
    const state = await api.snapshot(SpaceDoc, api.conversationId, context)
    const previous = state?.checkpoints?.at(-1)
    let entryId: number | undefined
    if (previous?.taskId !== undefined && previous.entryId === undefined) {
      const task = await api.getTask(previous.taskId as never, context)
      const outcome = (task?.state as { outcome?: { result?: { entryId?: number } } } | undefined)?.outcome
      entryId = outcome?.result?.entryId
    }
    await api.commit(async (tx) => {
      const doc = await tx.doc(SpaceDoc, api.conversationId)
      doc.owner = conversation
      doc.space = binding.name
      doc.epoch = binding.epoch
      if (doc.checkpoints === undefined) doc.checkpoints = []
      const last = doc.checkpoints.at(-1)
      if (last && entryId !== undefined && last.entryId === undefined) last.entryId = entryId
      if (!doc.checkpoints.some((c) => c.id === checkpoint.id && c.callId === checkpoint.callId)) {
        doc.checkpoints.push(checkpoint)
      }
      const dropped: HeldCheckpoint[] = []
      while (doc.checkpoints.length > (retention ?? MAX_RECORDS)) {
        const { id } = doc.checkpoints.shift()!
        // Without a retention the document's history still leads to it.
        if (retention !== undefined) dropped.push({ space: binding.name, id })
      }
      const ledger = await tx.doc(LedgerDoc)
      const pending = ledger.pending ?? []
      // Calls of a conversation run one at a time, so its other pending checkpoints were
      // taken by calls that were cut off and will never be recorded.
      for (const held of pending) {
        if (held.conversation === conversation && held.id !== checkpoint.id) dropped.push({ space: held.space, id: held.id })
      }
      if (pending.some((held) => held.conversation === conversation)) {
        ledger.pending = pending.filter((held) => held.conversation !== conversation)
      }
      const kept = new Set(doc.checkpoints.map((c) => c.id))
      const garbage = [...(ledger.garbage ?? [])]
      for (const held of dropped) {
        if (!kept.has(held.id) && !garbage.some((g) => g.space === held.space && g.id === held.id)) garbage.push(held)
      }
      if (garbage.length > (ledger.garbage?.length ?? 0)) ledger.garbage = garbage
    }, context)
    await sweep(api, binding, context)
  }

  /** Make the conversation own its Space record, redo a pending restore, and take the base checkpoint. */
  const prepare = async (api: ToolExecutionApi, binding: Binding, context: Context): Promise<SpaceState> => {
    let state = (await api.snapshot(SpaceDoc, api.conversationId, context)) ?? {}
    const conversation = api.conversationId as number
    if (state.owner !== conversation || state.space !== binding.name) {
      // First use, or a fork still carrying its parent's record: keep only the
      // checkpoint this Space was created from (the fork copied it).
      const inherited = state.owner !== undefined && state.owner !== conversation ? state.checkpoints?.at(-1) : undefined
      await api.commit(async (tx) => {
        const doc = await tx.doc(SpaceDoc, api.conversationId)
        doc.owner = conversation
        doc.space = binding.name
        doc.epoch = binding.epoch
        doc.checkpoints = inherited ? [{ id: inherited.id }] : (doc.checkpoints ?? []).slice()
        delete doc.restoring
      }, context)
      state = (await api.snapshot(SpaceDoc, api.conversationId, context)) ?? {}
    }
    if (state.restoring) {
      // Finishing a restore an earlier driver began. The intent's epoch can be below the Space's
      // floor: this driver's own epoch (bind raised the Space past the recorded one) is above it,
      // and fencing the Space at the older epoch again would refuse this driver as stale.
      await restore(api, binding, state.restoring.to, Math.max(state.restoring.epoch, binding.epoch), context)
      state = (await api.snapshot(SpaceDoc, api.conversationId, context)) ?? {}
    }
    if ((state.checkpoints ?? []).length === 0) {
      const label = await labelOf(binding, conversation, "base")
      await api.commit(async (tx) => expect(await tx.doc(LedgerDoc), { space: binding.name, id: label }, conversation), context)
      const id = await takeCheckpoint(api, binding, label, context)
      await record(api, binding, { id }, context)
      state = (await api.snapshot(SpaceDoc, api.conversationId, context)) ?? {}
    }
    return state
  }

  /** Restore `checkpoint` under a new `epoch`: intent first, then fence, restore, fence again, then clear. */
  const restore = async (
    api: ToolExecutionApi,
    binding: Binding,
    checkpoint: string,
    epoch: number,
    context: Context,
    decision?: CallState["restored"],
  ) => {
    // The intent, and the decision of the call that asked for it, in one commit.
    await api.commit(async (tx) => {
      const doc = await tx.doc(SpaceDoc, api.conversationId)
      doc.epoch = epoch
      doc.restoring = { to: checkpoint, epoch }
      if (decision) (await tx.doc(CallDoc, api.taskId)).restored = decision
    }, context)
    binding.epoch = epoch
    // Kill everything fenced with an older epoch (commands, file daemon pipe)
    // before the files change under them. A Space that is already gone has
    // nothing left to fence.
    if (await options.spaces.exists(binding.name)) {
      await fenceSpace(binding.name, epoch)
    }
    await durably(
      `restoring Space ${binding.name} to checkpoint ${checkpoint}`,
      async () => options.snapshots.restore(binding.name, checkpoint, await writer(binding)),
      (error) => `Space ${binding.name} cannot be restored: checkpoint ${checkpoint} no longer exists (${error.message})`,
    )
    // A whole-machine restore is a new machine: new connection, and the
    // checkpoint's own (older) epoch, raised again before anything runs.
    options.spaces.invalidate?.(binding.name)
    await binding.env.reconnect()
    await fenceSpace(binding.name, epoch)
    // It also has the markers of the time it was checkpointed.
    await mark(binding.name, epoch, await identity!, binding.incarnation)
    await api.commit(async (tx) => {
      const doc = await tx.doc(SpaceDoc, api.conversationId)
      delete doc.restoring
    }, context)
  }

  const interrupted = (tool: string, to: CheckpointRecord): ToolExecutionResult => {
    const point = to.entryId !== undefined ? `entry ${to.entryId}` : to.callId ? `call ${to.callId}` : "its base state"
    const text = `Tool ${tool} was interrupted and its outcome is unknown. The sandbox was restored to its state at ${point}, so nothing this call did remains; run it again if it is still needed.`
    return {
      content: [],
      isError: true,
      diagnostics: [{ severity: "error", code: "interrupted", message: text }],
    }
  }

  /**
   * A view of `api` for one tool run: commands carry the call's idempotency keys,
   * the streamed output and last details are captured (to replay an adopted
   * outcome), and both are held back once the fence says a newer driver owns the
   * session.
   */
  const scopedApi = (api: ToolExecutionApi, binding: Binding, prefix: string, keyEpoch?: number) => {
    let output = ""
    // Bytes come in chunks that may end inside a character.
    const decoder = new TextDecoder()
    const dropped: Skip = { bytes: 0, newlines: 0, endsWithNewline: false }
    let details: JsonValue | undefined
    let halted: StaleEpochError | undefined
    let lastCheck = 0
    const scoped: ToolExecutionApi = {
      ...api,
      env: binding.env.withRequestIds(prefix, keyEpoch),
      output(chunk, skipped) {
        halted ??= options.fence?.stale ?? binding.stale
        if (halted === undefined && options.fence !== undefined && Date.now() - lastCheck >= FENCE_INTERVAL_MS) {
          lastCheck = Date.now()
          // Latches `fence.stale` for the next chunk; the commit is the authority.
          void options.fence.check().catch(() => {})
        }
        if (halted !== undefined) return
        if (skipped || typeof chunk === "string") output += decoder.decode()
        const text = typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true })
        if (skipped) {
          dropped.bytes += skipped.bytes + Buffer.byteLength(output)
          dropped.newlines += skipped.newlines + (output.split("\n").length - 1)
          dropped.endsWithNewline = skipped.endsWithNewline
          output = ""
        }
        output += text
        if (output.length > MAX_CAPTURE) {
          const cut = output.slice(0, output.length - MAX_CAPTURE)
          dropped.bytes += Buffer.byteLength(cut)
          dropped.newlines += cut.split("\n").length - 1
          dropped.endsWithNewline = cut.endsWith("\n")
          output = output.slice(-MAX_CAPTURE)
        }
        api.output(chunk, skipped)
      },
      async details(value, detailsContext) {
        await options.fence?.check()
        if (binding.stale) throw binding.stale
        details = value
        return api.details(value, detailsContext)
      },
    }
    return {
      scoped,
      halted: () => halted ?? options.fence?.stale ?? binding.stale,
      /** The outcome as recorded in the log. */
      record(outcome: NonNullable<CallState["outcome"]>): NonNullable<CallState["outcome"]> {
        output += decoder.decode()
        const recorded = {
          ...outcome,
          output,
          incarnation: binding.incarnation,
          ...(dropped.bytes > 0 ? { dropped } : {}),
        }
        if (details !== undefined) recorded.details = details
        return recorded
      },
    }
  }

  /**
   * A refusal by a fence is never a tool result: throw it up through the tool so
   * the driver halts. Also catches a Space that moved ahead without the tool
   * noticing (a file tool whose daemon was killed by the newer driver).
   */
  const haltIfStale = async (
    binding: Binding,
    capturing: { halted(): StaleEpochError | undefined },
    thrown?: unknown,
    result?: ToolExecutionResult,
  ) => {
    const stale = staleEpochOf(thrown) ?? capturing.halted()
    if (stale) {
      reportStale(stale)
      throw stale
    }
    if (thrown !== undefined || result?.isError) {
      const probe = await probeSpace(binding.name, binding.epoch)
      if (probe.ahead) {
        reportStale(probe.ahead)
        throw probe.ahead
      }
      if (probe.unreachable !== undefined) await haltIfUnreachable(binding.name, binding.epoch)
    }
    await verifyLog()
  }

  /**
   * What the exec ledger says about a call's command: it finished cleanly (adopt its outcome),
   * still runs in this epoch (reattach), never started (run it), or its fate is unknown. A
   * record killed by a signal or left from an older epoch is unknown: the epoch advance that
   * cut off the old driver kills what it ran, so its effects are partial.
   */
  const ledgerVerdict = (
    ledger: Awaited<ReturnType<typeof getExecRecord>>["record"],
    epoch: number,
  ): "run" | "reattach" | "adopt" | "unknown" => {
    if (ledger === undefined) return "run"
    if (ledger.state === "running") return ledger.epoch >= epoch ? "reattach" : "unknown"
    if (ledger.state === "exited" && ledger.exitCode !== undefined && ledger.signal === undefined) return "adopt"
    return "unknown"
  }

  /** Records that the conversation uses checkpoint mode from now on. */
  const fallBack = async (
    api: ToolExecutionApi,
    binding: Binding,
    context: Context,
    reason: string,
    from: "checkpoint" | "transactional",
  ) => {
    await api.commit(async (tx) => {
      const doc = await tx.doc(SpaceDoc, api.conversationId)
      doc.mode = "checkpoint"
      doc.modeReason = reason
    }, context)
    emit({ kind: "mode", conversationId: api.conversationId as number, callId: api.callId, to: "checkpoint", reason }, from)
    void binding
  }

  /**
   * The mode of this call. Explicit modes are used as asked. `auto` picks
   * transactional unless the conversation already fell back, already has
   * checkpoints, or its Space is a VM that a whole-machine checkpoint serves
   * (or of unknown kind with only whole-machine checkpoints available). Workspace size,
   * tooling and leftover processes are judged where they are measured, in `transact`.
   */
  const chooseMode = async (
    binding: Binding,
    api: ToolExecutionApi,
    context: Context,
  ): Promise<"transactional" | "checkpoint"> => {
    const state = await api.snapshot(SpaceDoc, api.conversationId, context)
    if (state?.mode === "checkpoint") return "checkpoint"
    if (mode === "transactional") return "transactional"
    const image = await api.snapshot(ImageDoc, api.conversationId, context)
    if ((state?.checkpoints?.length ?? 0) > 0 && image?.files === undefined) return "checkpoint"
    binding.kind ??= options.spaces.kind?.(binding.name) ?? Promise.resolve(undefined)
    const kind = (await binding.kind)?.toLowerCase()
    const whole = options.snapshots.wholeMachine === true
    if (whole && (kind === undefined || kind === "microvm" || kind === "vm" || kind === "macos-vm" || kind === "macos")) {
      await fallBack(api, binding, context, kind === undefined ? "Space kind unknown and checkpoints capture the whole machine" : `a ${kind} Space with whole-machine checkpoints`, "transactional")
      return "checkpoint"
    }
    return "transactional"
  }

  const interruptedTx = (tool: string): ToolExecutionResult => {
    const text = `Tool ${tool} was interrupted and its outcome is unknown. The workspace was restored to its state before the call, so nothing this call did remains; run it again if it is still needed.`
    return {
      content: [],
      isError: true,
      diagnostics: [{ severity: "error", code: "interrupted", message: text }],
    }
  }

  /**
   * Transactional mode: the image of the workspace in the log is the truth. A
   * call commits its start (with any change made to the workspace outside the
   * calls) and then its outcome together with the diff it made; a crash leaves
   * the Space somewhere between the two images, and recovery makes it equal the
   * newest committed one. Returns undefined when the conversation fell back to
   * checkpoint mode before the call started.
   */
  const transact = async (
    tool: ToolRegistration,
    args: unknown,
    api: ToolExecutionApi,
    context: Context,
    binding: Binding,
    call: CallState,
    trace: (point: string) => void,
    label: string,
  ): Promise<ToolExecutionResult | undefined> => {
    const conversation = api.conversationId as number
    const prefix = `${conversation}:${api.callId}`
    const root = options.cwd
    const spacesd = () => options.spaces.spacesd(binding.name)
    const event = (e: EventBody) => emit(e, "transactional")
    const readImage = async (): Promise<ImageState> =>
      ((await api.snapshot(ImageDoc, api.conversationId, context)) ?? {}) as ImageState

    let image = await readImage()
    if (image.stale) {
      throw new Error(
        "transactional mode: the workspace outgrew its limits during an earlier call, so the log no longer holds it; use mode \"checkpoint\" for this conversation",
      )
    }
    const state = await api.snapshot(SpaceDoc, api.conversationId, context)
    if (state?.restoring) {
      throw new Error("transactional mode: this conversation has a checkpoint restore in progress; finish it in checkpoint mode first")
    }
    const lived = call.started?.incarnation ?? call.outcome?.incarnation
    const lost = lived !== undefined && lived !== binding.incarnation
    /** Does the image describe the workspace of this life of this Space? */
    const here = image.owner === conversation && image.space === binding.name && image.incarnation === binding.incarnation

    const replay = async (outcome: NonNullable<CallState["outcome"]>): Promise<ToolExecutionResult> => {
      if (outcome.output) api.output(outcome.output, outcome.dropped)
      if (outcome.details !== undefined) await api.details(outcome.details, context)
      if (outcome.thrown !== undefined) throw new Error(outcome.thrown)
      return outcome.result as unknown as ToolExecutionResult
    }

    /** Makes the Space equal the image. */
    const revert = async (why: "reverted" | "reimaged") => {
      const done = await reconcile(await spacesd(), root, image, limits, { epoch: binding.epoch, staging })
      if (why === "reverted") {
        event({ kind: "reverted", conversationId: conversation, callId: api.callId, files: done.written + done.deleted, epoch: binding.epoch })
      } else {
        event({ kind: "reimaged", conversationId: conversation, callId: api.callId, files: done.written + done.deleted })
      }
    }

    // 1. Outcome already recorded: its diff is in the image. The Space has it unless it was replaced.
    if (call.outcome !== undefined) {
      if (!here && image.files !== undefined) await revert("reimaged")
      emit({ kind: "adopted", conversationId: conversation, callId: api.callId, via: "result" }, "transactional")
      return replay(call.outcome)
    }

    const bash = tool.name === "bash" || tool.name === "powershell"
    const again = rerunTx.has(tool.name) || tool.replay === "safe"
    let undo = call.started?.undo
    let keyEpoch = call.started?.keyEpoch ?? call.started?.epoch ?? binding.epoch
    let started = call.started !== undefined

    // 2. Effects may have started in an earlier attempt.
    if (call.started !== undefined && undo === undefined) {
      // The keys are those of the epoch the call started in, which may be older than this
      // driver's: the daemon replays a key whatever epoch the new request carries.
      let unknown = true
      if (!lost && bash) {
        const { record: ledger } = await getExecRecord(await spacesd(), `${prefix}:0@${keyEpoch}`)
        const verdict = ledgerVerdict(ledger, binding.epoch)
        if (verdict !== "unknown") {
          unknown = false
          if (verdict === "reattach") emit({ kind: "reattached", conversationId: conversation, callId: api.callId }, "transactional")
          if (verdict === "adopt") emit({ kind: "adopted", conversationId: conversation, callId: api.callId, via: "ledger" }, "transactional")
        }
      }
      if (unknown) {
        // The decision and the new epoch are committed before anything is undone.
        const epoch = binding.epoch + 1
        const decided = { rerun: again }
        undo = decided
        await api.commit(async (tx) => {
          const doc = await tx.doc(SpaceDoc, api.conversationId)
          doc.owner = conversation
          doc.space = binding.name
          doc.epoch = epoch
          const record = await tx.doc(CallDoc, api.taskId)
          record.started = { epoch, incarnation: binding.incarnation, undo: decided }
          delete record.outcome
        }, context)
        binding.epoch = epoch
        keyEpoch = epoch
        trace("undo-committed")
      }
    }
    if (undo !== undefined) {
      // Fence everything older (also redone after a crash), then undo.
      await fenceSpace(binding.name, binding.epoch)
      trace("undoing")
      await revert("reverted")
      trace("reverted")
      if (!undo.rerun) {
        const outcome = { result: interruptedTx(tool.name) as unknown as JsonValue, incarnation: binding.incarnation }
        await api.commit(async (tx) => {
          const record = await tx.doc(CallDoc, api.taskId)
          record.started = { epoch: binding.epoch, incarnation: binding.incarnation, ...(keyEpoch !== binding.epoch ? { keyEpoch } : {}) }
          record.outcome = outcome
        }, context)
        trace("outcome")
        return outcome.result as unknown as ToolExecutionResult
      }
      await api.commit(async (tx) => {
        const record = await tx.doc(CallDoc, api.taskId)
        // The re-run's commands carry the keys of `keyEpoch` (decided when the undo was committed);
        // `bind` may since have raised this driver's epoch past it. The next driver looks the call up
        // under the key epoch recorded here, so it must not be lost.
        record.started = { epoch: binding.epoch, incarnation: binding.incarnation, ...(keyEpoch !== binding.epoch ? { keyEpoch } : {}) }
      }, context)
      started = true
    }

    // 3. Mark the start. Whatever changed the workspace since the last call joins the image here,
    // so the image the call's own diff is taken against is the workspace before the call.
    if (!started) {
      const sp = await spacesd()
      let before: Manifest
      try {
        if (!here && image.files !== undefined) {
          // A Space the image does not describe (replaced, rebuilt, forked): the image wins.
          await revert("reimaged")
          before = filesOf(image)
        } else {
          before = await scan(sp, root, limits)
        }
      } catch (error) {
        if (error instanceof TransactionalLimitExceeded || error instanceof TransactionalUnsupported) {
          if (mode === "transactional") throw error
          await fallBack(api, binding, context, error.message, "transactional")
          return undefined
        }
        throw error
      }
      const drift = diff(filesOf(image), before)
      const blobs = await capture(sp, root, before, drift.upsert, new Set(Object.keys(image.blobs ?? {})))
      await api.commit(async (tx) => {
        const space = await tx.doc(SpaceDoc, api.conversationId)
        space.owner = conversation
        space.space = binding.name
        space.epoch = binding.epoch
        const doc = await tx.doc(ImageDoc, api.conversationId)
        doc.owner = conversation
        doc.space = binding.name
        doc.incarnation = binding.incarnation
        applyDiff(doc, before, drift, blobs)
        const record = await tx.doc(CallDoc, api.taskId)
        record.started = { epoch: binding.epoch, incarnation: binding.incarnation }
        delete record.outcome
      }, context)
      image = await readImage()
    }
    trace("started")

    // 4. Run.
    const capturing = scopedApi(api, binding, prefix, keyEpoch !== binding.epoch ? keyEpoch : undefined)
    let result: ToolExecutionResult | undefined
    let thrown: string | undefined
    try {
      result = await tool.execute(args as never, capturing.scoped, context)
    } catch (error) {
      if (context.abortSignal?.aborted) throw error
      await haltIfStale(binding, capturing, error)
      thrown = message(error)
    }
    if (context.abortSignal?.aborted && thrown === undefined) return result
    await haltIfStale(binding, capturing, undefined, result)
    trace("executed")

    // 5. The call's diff and its outcome, in one commit.
    const sp = await spacesd()
    let after: Manifest | undefined
    let leaving: string | undefined
    try {
      after = await scan(sp, root, limits)
    } catch (error) {
      if (!(error instanceof TransactionalLimitExceeded || error instanceof TransactionalUnsupported)) throw error
      leaving = error.message
    }
    if (leaving === undefined && mode === "auto" && bash) {
      const background = await backgroundProcesses(sp, root)
      if (background > 0) leaving = `the call left ${background} process${background === 1 ? "" : "es"} running in the workspace`
    }
    const recorded = capturing.record(thrown !== undefined ? { thrown } : { result: result as unknown as JsonValue })
    if (after !== undefined && leaving === undefined) {
      const changes = diff(filesOf(image), after)
      const blobs = await capture(sp, root, after, changes.upsert, new Set(Object.keys(image.blobs ?? {})))
      trace("diffed")
      await api.commit(async (tx) => {
        const doc = await tx.doc(ImageDoc, api.conversationId)
        doc.incarnation = binding.incarnation
        applyDiff(doc, after, changes, blobs)
        ;(await tx.doc(CallDoc, api.taskId)).outcome = recorded
      }, context)
      trace("outcome")
    } else if (mode === "transactional") {
      // Explicit mode has no fallback: the outcome is kept, the image is marked unusable.
      await api.commit(async (tx) => {
        ;(await tx.doc(ImageDoc, api.conversationId)).stale = true
        ;(await tx.doc(CallDoc, api.taskId)).outcome = recorded
      }, context)
      trace("outcome")
    } else {
      // Auto: the outcome and the switch to checkpoint mode commit together; the checkpoint follows.
      await api.commit(async (tx) => {
        const space = await tx.doc(SpaceDoc, api.conversationId)
        space.mode = "checkpoint"
        space.modeReason = leaving!
        expect(await tx.doc(LedgerDoc), { space: binding.name, id: label }, conversation)
        ;(await tx.doc(CallDoc, api.taskId)).outcome = recorded
      }, context)
      trace("outcome")
      emit({ kind: "mode", conversationId: conversation, callId: api.callId, to: "checkpoint", reason: leaving! }, "transactional")
      const id = await takeCheckpoint(api, binding, label, context)
      trace("checkpointed")
      await record(api, binding, { id, callId: api.callId, taskId: api.taskId as number }, context)
      trace("recorded")
    }
    if (thrown !== undefined) throw new Error(thrown)
    return result
  }

  const execute = async (
    tool: ToolRegistration,
    args: unknown,
    api: ToolExecutionApi,
    context: Context,
  ): Promise<ToolExecutionResult> => {
    const conversation = api.conversationId as number
    // A stale driver must not even open the Space.
    await verifyLog()
    const binding = await bind(api.conversationId, await api.snapshot(SpaceDoc, api.conversationId, context), api, context)
    return binding.serialize(async () => {
      const trace = (point: string) => options.trace?.(point, api.callId)
      trace("call")
      // A newer driver owns the session: stop before touching anything.
      await verifyLog()
      if (binding.stale) throw binding.stale
      const call = (await api.snapshot(CallDoc, api.taskId, context)) ?? {}
      const label = await labelOf(binding, conversation, `${api.callId}-${api.taskId}`)

      if (mode !== "checkpoint") {
        const used = await chooseMode(binding, api, context)
        if (used === "transactional") {
          const done = await transact(tool, args, api, context, binding, call, trace, label)
          if (done !== undefined) return done
          // Fell back to checkpoint mode before the call started: carry on below.
        }
      }

      /** Replays a recorded outcome through `api`, as the tool reported it. */
      const replay = async (outcome: NonNullable<CallState["outcome"]>): Promise<ToolExecutionResult> => {
        if (outcome.output) api.output(outcome.output, outcome.dropped)
        if (outcome.details !== undefined) await api.details(outcome.details, context)
        if (outcome.thrown !== undefined) throw new Error(outcome.thrown)
        return outcome.result as unknown as ToolExecutionResult
      }

      /**
       * Records the outcome, then checkpoints the state after it: a crash in
       * between adopts the outcome and takes the checkpoint then. `at` reuses
       * an existing checkpoint (the state was just restored to it).
       */
      const finish = async (outcome: NonNullable<CallState["outcome"]>, at?: string): Promise<ToolExecutionResult> => {
        await api.commit(async (tx) => {
          const doc = await tx.doc(CallDoc, api.taskId)
          doc.outcome = outcome
          if (at === undefined) expect(await tx.doc(LedgerDoc), { space: binding.name, id: label }, conversation)
        }, context)
        const id = at ?? (await takeCheckpoint(api, binding, label, context))
        await record(api, binding, { id, callId: api.callId, taskId: api.taskId as number }, context)
        return replay(outcome)
      }

      // An outcome recorded in an earlier life of the Space whose checkpoint
      // was never recorded: the Space was rebuilt from an older checkpoint,
      // so the call's effects are gone.
      const recorded = (await api.snapshot(SpaceDoc, api.conversationId, context))?.checkpoints ?? []
      const checkpointed = recorded.some((c) => c.callId === api.callId && c.taskId === (api.taskId as number))
      const lostWithSpace =
        (call.outcome?.incarnation !== undefined || call.started?.incarnation !== undefined) &&
        (call.outcome?.incarnation ?? call.started?.incarnation) !== binding.incarnation &&
        !checkpointed

      // 1. Outcome already recorded: adopt it.
      if (call.outcome !== undefined && !lostWithSpace) {
        emit({ kind: "adopted", conversationId: conversation, callId: api.callId, via: "result" })
        if (!checkpointed) {
          // Checkpoints are idempotent by label: this takes the one the crash
          // may have prevented, or finds it.
          const id = await takeCheckpoint(api, binding, label, context)
          await record(api, binding, { id, callId: api.callId, taskId: api.taskId as number }, context)
        }
        return replay(call.outcome)
      }

      let state = await prepare(api, binding, context)
      const prefix = `${conversation}:${api.callId}`
      let keyEpoch =
        call.restored?.epoch === binding.epoch ? binding.epoch : (call.started?.keyEpoch ?? call.started?.epoch ?? binding.epoch)

      // A restore this call asked for has completed (`prepare` finishes a
      // pending one): carry out the decision made before it.
      if (call.restored !== undefined && call.restored.epoch === binding.epoch && !call.restored.rerun) {
        return finish({ result: interrupted(tool.name, call.restored.to) as unknown as JsonValue }, call.restored.to.id)
      }

      // 2. Effects may have started in an earlier attempt under this epoch
      // (or in a Space that has since been lost).
      // A different epoch with no restore for this call means the session epoch moved on
      // (a new driver took over); a restore this call asked for is already carried out.
      const carriedOut = call.restored !== undefined && call.restored.epoch === binding.epoch
      if ((call.started !== undefined && (call.started.epoch === binding.epoch || !carriedOut)) || lostWithSpace) {
        let unknown = true
        if (!lostWithSpace && (tool.name === "bash" || tool.name === "powershell")) {
          const spacesd = await options.spaces.spacesd(binding.name)
          const { record: ledger } = await getExecRecord(spacesd, `${prefix}:0@${keyEpoch}`)
          const verdict = ledgerVerdict(ledger, binding.epoch)
          if (verdict !== "unknown") {
            unknown = false
            if (verdict === "reattach") emit({ kind: "reattached", conversationId: conversation, callId: api.callId })
            if (verdict === "adopt") emit({ kind: "adopted", conversationId: conversation, callId: api.callId, via: "ledger" })
          }
        }
        if (unknown) {
          const to = { ...state.checkpoints!.at(-1)! }
          const epoch = binding.epoch + 1
          const again = rerun.has(tool.name) || tool.replay === "safe"
          await restore(api, binding, to.id, epoch, context, { to, epoch, rerun: again })
          emit({ kind: "restored", conversationId: conversation, callId: api.callId, checkpoint: to.id, epoch })
          state = (await api.snapshot(SpaceDoc, api.conversationId, context)) ?? state
          keyEpoch = binding.epoch
          if (!again) return finish({ result: interrupted(tool.name, to) as unknown as JsonValue }, to.id)
        }
      }

      // 3. Run (or rerun after a restore), marking that effects may start.
      if (call.started?.epoch !== binding.epoch || call.started.incarnation !== binding.incarnation) {
        await api.commit(async (tx) => {
          const doc = await tx.doc(CallDoc, api.taskId)
          doc.started = {
            epoch: binding.epoch,
            incarnation: binding.incarnation,
            ...(keyEpoch !== binding.epoch ? { keyEpoch } : {}),
          }
          delete doc.outcome
        }, context)
      }
      trace("started")
      const capturing = scopedApi(api, binding, prefix, keyEpoch !== binding.epoch ? keyEpoch : undefined)
      const scoped = capturing.scoped
      // The live output already reached `api`; `finish` must not replay it.
      const settle = async (outcome: NonNullable<CallState["outcome"]>) => {
        const recorded = capturing.record(outcome)
        await api.commit(async (tx) => {
          ;(await tx.doc(CallDoc, api.taskId)).outcome = recorded
          expect(await tx.doc(LedgerDoc), { space: binding.name, id: label }, conversation)
        }, context)
        trace("outcome")
        const id = await takeCheckpoint(api, binding, label, context)
        trace("checkpointed")
        await record(api, binding, { id, callId: api.callId, taskId: api.taskId as number }, context)
        trace("recorded")
        if (outcome.thrown !== undefined) throw new Error(outcome.thrown)
        return outcome.result as unknown as ToolExecutionResult
      }
      let result: ToolExecutionResult
      try {
        result = await tool.execute(args as never, scoped, context)
      } catch (error) {
        if (context.abortSignal?.aborted) throw error
        await haltIfStale(binding, capturing, error)
        return settle({ thrown: message(error) })
      }
      if (context.abortSignal?.aborted) return result
      await haltIfStale(binding, capturing, undefined, result)
      return settle({ result: result as unknown as JsonValue })
    })
  }

  const extension = defineExtension({
    name: "cua-durable-spaces",
    wraps: [...wrapped].map((name) =>
      wrapTool({ name } as ToolRegistration, (tool) => ({
        ...tool,
        // Recovery is decided here (adopt, reattach, restore), so Pi may
        // always hand an interrupted call back to this wrapper.
        replay: "safe" as const,
        executionMode: "sequential" as const,
        execute: async (args: unknown, api: ToolExecutionApi, context: Context) => {
          try {
            return await execute(tool, args, api, context)
          } catch (error) {
            const refused = staleEpochOf(error)
            if (refused) reportStale(refused)
            // A failure before or around the tool (binding, scanning, checkpointing): the Space may be
            // gone, or a newer driver raised its epoch, which kills what this one was running there.
            const name = names.get(api.conversationId as number)
            if (sessionEpoch !== undefined && name !== undefined && !refused && !haltOf(error) && !context.abortSignal?.aborted) {
              const bound = await bindings.get(api.conversationId as number)?.catch(() => undefined)
              const { ahead, unreachable } = await probeSpace(name, bound?.epoch ?? sessionEpoch)
              if (ahead && bound) {
                reportStale(ahead)
                throw ahead
              }
              if (unreachable !== undefined) await haltIfUnreachable(name, sessionEpoch)
            }
            throw error
          }
        },
      })),
    ),
  })

  return {
    env,
    extension,
    async ensureSpace(reader, conversationId, context) {
      const state = await reader.snapshot(SpaceDoc, conversationId, context)
      if (state?.space === undefined) return // never used a Space
      const binding = await bind(conversationId, state, reader, context)
      const image = await reader.snapshot(ImageDoc, conversationId, context)
      if (image?.files !== undefined && state.mode !== "checkpoint" && image.incarnation !== binding.incarnation) {
        await binding.serialize(async () => {
          const done = await reconcile(await options.spaces.spacesd(binding.name), options.cwd, image as ImageState, limits, {
            epoch: binding.epoch,
            staging,
          })
          emit({ kind: "reimaged", conversationId: conversationId as number, callId: "", files: done.written + done.deleted }, "transactional")
        })
      }
    },
    async raiseEpoch(name, log, context) {
      if (sessionEpoch === undefined || !(await options.spaces.exists(name))) return
      if (!leased) {
        const [owner] = await readLines(await options.spaces.spacesd(name), [ownerMarker])
        if (owner !== undefined) {
          const id = log ? await identify(log, context ?? BACKGROUND_CONTEXT) : await identity
          if (id === undefined) return // Whose Space it is shows at first use.
          if (owner !== id) throw foreign(name, owner)
        }
      }
      if ((await epochOf(name)) < sessionEpoch) await fenceSpace(name, sessionEpoch)
    },
    spaceOf(conversationId) {
      return names.get(conversationId as number)
    },
    async close() {
      for (const binding of bindings.values()) {
        try {
          await (await binding).env.close()
        } catch {
          // Never opened.
        }
      }
    },
  }
}
