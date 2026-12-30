/**
 * `@trycua/cua/spaces/routines`: recurring tasks a Bot runs on a schedule.
 * No native library, no Node imports, so it runs in a browser or a webview too.
 *
 * A routine is a saved prompt plus a clock, owned by one Bot (one long-lived
 * agent thread). When it comes due the store hands it to a
 * {@link RoutineRunner}, which gives that Bot another turn in the shared
 * Space. The store keeps three things apart:
 *
 * - **persistence**: every mutation is written through a {@link RoutineStorage}
 *   (a JSON array, the same shape the Swift and Rust SDKs write);
 * - **the clock**: {@link RoutineStore.tick} takes the instant to evaluate, so
 *   the scheduler is testable without sleeping;
 * - **the firing**: delegated to the runner, so the store never sees a Space.
 *
 * The saved list may hold entries this version cannot read (a newer SDK wrote
 * them). They are not listed and never fire, but every save writes them back
 * unchanged. A list that cannot be read at all is never written over: every
 * change throws a {@link RoutineStoreError} until it is repaired. In Node,
 * `routineFileStorage` (`@trycua/cua/spaces/routines-file`) keeps it in a file.
 *
 * ```ts
 * import { RoutineStore, memoryStorage } from "@trycua/cua/spaces/routines"
 *
 * const routines = new RoutineStore(memoryStorage(), {
 *   fire: async (r) => ({ kind: "started", runId: await startTurn(r.botID, r.prompt) }),
 * })
 * routines.create({ botID: "inbox", title: "Morning sweep", prompt: "Triage the inbox",
 *                   schedule: { kind: "dailyAt", hour: 8, minute: 0 } })
 * routines.startScheduler(15_000)
 * ```
 *
 * A scheduler that was asleep fires a due routine **once** on waking, never
 * once per missed slot, and a refused firing still uses its slot. The slot is
 * saved as used before the runner is called, so a crash part-way never fires
 * the routine twice.
 */

import { timerDelay } from "./timer.js"

/** The three recurrence shapes. `weekday` is 1 = Sunday … 7 = Saturday. */
export type RoutineSchedule =
  | { kind: "everyMinutes"; minutes: number }
  | { kind: "dailyAt"; hour: number; minute: number }
  | { kind: "weeklyOn"; weekday: number; hour: number; minute: number }

/** One routine. Dates are ISO 8601 (UTC, whole seconds). */
export interface Routine {
  id: string
  /** The Bot that runs it. A routine never spans Bots; a group chat does. */
  botID: string
  title: string
  /** The text handed to the Bot when it fires. */
  prompt: string
  schedule: RoutineSchedule
  isEnabled: boolean
  createdAt: string
  /** Seconds the runner gets to start the Bot's turn; unset or 0 is the store's `fireTimeoutSeconds`. */
  timeoutSeconds?: number
  /** When the scheduler last started a firing (persisted, so a restart does not re-fire the past). */
  lastFiredAt?: string
  /**
   * Names the last firing: unique, and saved before the runner is called. A
   * runner can use it to recognise a firing it already has.
   */
  lastClaimID?: string
  /** The agent run the last firing produced. */
  lastRunID?: string
  /** The scheduler's words about the last firing: starting, started, refused, failed. */
  lastOutcome?: string
}

/** What happened when a routine fired. A refusal is not a failure. */
export type RoutineFiring =
  | { kind: "started"; runId: string }
  | { kind: "refused"; reason: string }
  | { kind: "failed"; reason: string }

/** Gives a Bot its routine turn. Never throws: a refusal is a result. */
export interface RoutineRunner {
  /**
   * `signal` aborts when the routine's time limit passes. A runner that
   * ignores it keeps running, and its routine does not fire again until it ends.
   */
  fire(routine: Routine, signal: AbortSignal): Promise<RoutineFiring>
}

/** Why the store could not change the saved list. */
export type RoutineStoreErrorCode =
  /** The saved list exists but cannot be read. It was left as it is. */
  | "unreadable"
  /** The list could not be written. The change was not made. */
  | "save"
  /** The routine's own fields are not valid. */
  | "invalid"

/** A change to the routines that did not happen. */
export class RoutineStoreError extends Error {
  /** @internal */
  constructor(
    readonly code: RoutineStoreErrorCode,
    message: string,
    options?: { cause: unknown },
  ) {
    super(message, options)
    this.name = "RoutineStoreError"
  }
}

/**
 * Where the routine list lives. `load` returns `undefined` only when nothing
 * was saved; anything else that keeps it from the text must throw, or the next
 * save would replace a list nobody read.
 */
export interface RoutineStorage {
  load(): string | undefined
  save(json: string): void
}

/** One line of the scheduler's log, newest first. */
export interface FiringRecord {
  routineID: string
  title: string
  at: string
  firing: RoutineFiring
}

/** Marks a routine-originated turn in a transcript. */
export const ROUTINE_PREFIX = "[routine]"

/** The text a runner hands the Bot: `[routine] <title>: <prompt>`. */
export function routineTurnText(routine: Pick<Routine, "title" | "prompt">): string {
  return `${ROUTINE_PREFIX} ${routine.title}: ${routine.prompt}`
}

/** A {@link RoutineStorage} in memory. */
export function memoryStorage(initial?: string): RoutineStorage & { value: string | undefined } {
  const s = {
    value: initial,
    load: () => s.value,
    save: (json: string) => {
      s.value = json
    },
  }
  return s
}

/** ISO 8601 in UTC with whole seconds, the portable form every SDK reads. */
export function isoSeconds(d: Date): string {
  return new Date(Math.floor(d.getTime() / 1000) * 1000).toISOString().replace(/\.\d{3}Z$/, "Z")
}

function at(d: Date, hour: number, minute: number): Date {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate(), hour, minute, 0, 0)
}

function addDays(d: Date, n: number): Date {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate() + n, d.getHours(), d.getMinutes(), 0, 0)
}

/** The first slot strictly after `reference`, in local time; `undefined` for an invalid schedule. */
export function nextFireDate(schedule: RoutineSchedule, reference: Date): Date | undefined {
  switch (schedule.kind) {
    case "everyMinutes":
      if (!(schedule.minutes > 0)) return undefined
      return new Date(reference.getTime() + schedule.minutes * 60_000)
    case "dailyAt": {
      let c = at(reference, schedule.hour, schedule.minute)
      if (c.getTime() <= reference.getTime()) c = at(addDays(c, 1), schedule.hour, schedule.minute)
      return c
    }
    case "weeklyOn": {
      const want = (((schedule.weekday - 1) % 7) + 7) % 7
      const ahead = (want - reference.getDay() + 7) % 7
      let c = at(addDays(reference, ahead), schedule.hour, schedule.minute)
      if (c.getTime() <= reference.getTime()) c = at(addDays(c, 7), schedule.hour, schedule.minute)
      return c
    }
  }
}

/** When `routine` next fires after `reference`, or `undefined` when disabled. */
export function routineNextFire(routine: Routine, reference: Date): Date | undefined {
  if (!routine.isEnabled) return undefined
  const last = routine.lastFiredAt ? new Date(routine.lastFiredAt) : undefined
  const from = last && last.getTime() > reference.getTime() ? last : reference
  return nextFireDate(routine.schedule, from)
}

/**
 * Whether the scheduler should fire `routine` at `now`. Measured from the
 * last firing, not the tick, so a sleeping scheduler fires once on waking.
 */
export function isDue(routine: Routine, now: Date): boolean {
  if (!routine.isEnabled) return false
  const from = new Date(routine.lastFiredAt ?? routine.createdAt)
  const next = nextFireDate(routine.schedule, from)
  return next !== undefined && next.getTime() <= now.getTime()
}

const WEEKDAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"]

/** `8:05 AM`. */
export function clockLabel(hour: number, minute: number): string {
  const h = hour % 12 === 0 ? 12 : hour % 12
  return `${h}:${String(minute).padStart(2, "0")} ${hour < 12 ? "AM" : "PM"}`
}

/** The one-line description of a schedule: `Every day at 8:00 AM`. */
export function scheduleLabel(schedule: RoutineSchedule): string {
  switch (schedule.kind) {
    case "everyMinutes": {
      const m = schedule.minutes
      if (m === 1) return "Every minute"
      if (m % 60 === 0) return m === 60 ? "Every hour" : `Every ${m / 60} hours`
      return `Every ${m} minutes`
    }
    case "dailyAt":
      return `Every day at ${clockLabel(schedule.hour, schedule.minute)}`
    case "weeklyOn":
      return `Every ${WEEKDAYS[(((schedule.weekday - 1) % 7) + 7) % 7]} at ${clockLabel(schedule.hour, schedule.minute)}`
  }
}

/** `started run <id>`, `refused: <why>`, `failed: <why>`. */
export function firingSummary(f: RoutineFiring): string {
  return f.kind === "started" ? `started run ${f.runId}` : `${f.kind}: ${f.reason}`
}

function count(v: unknown): boolean {
  return Number.isSafeInteger(v) && (v as number) >= 0
}

function validSchedule(s: unknown): s is RoutineSchedule {
  if (!s || typeof s !== "object") return false
  const o = s as Record<string, unknown>
  switch (o.kind) {
    case "everyMinutes":
      return Number.isSafeInteger(o.minutes)
    case "dailyAt":
      return count(o.hour) && count(o.minute)
    case "weeklyOn":
      return count(o.weekday) && count(o.hour) && count(o.minute)
    default:
      return false
  }
}

function validDate(v: unknown): v is string {
  return typeof v === "string" && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)$/.test(v) && !Number.isNaN(Date.parse(v))
}

/** Every key of a saved routine this version reads and writes. */
const KNOWN_KEYS = [
  "id",
  "botID",
  "title",
  "prompt",
  "schedule",
  "isEnabled",
  "createdAt",
  "timeoutSeconds",
  "lastFiredAt",
  "lastClaimID",
  "lastRunID",
  "lastOutcome",
] as const satisfies readonly (keyof Routine)[]

/** One saved entry as a routine, or `undefined` when this version cannot read it. */
function readEntry(v: unknown): Routine | undefined {
  if (!v || typeof v !== "object" || Array.isArray(v)) return undefined
  const o = v as Record<string, unknown>
  const optional = (k: keyof Routine, ok: (v: unknown) => boolean) => o[k] === undefined || o[k] === null || ok(o[k])
  const isString = (v: unknown) => typeof v === "string"
  if (![o.id, o.botID, o.title, o.prompt].every(isString)) return undefined
  if (!validSchedule(o.schedule) || !validDate(o.createdAt)) return undefined
  if (o.isEnabled !== undefined && typeof o.isEnabled !== "boolean") return undefined
  if (!optional("timeoutSeconds", count) || !optional("lastFiredAt", validDate)) return undefined
  if (!optional("lastClaimID", isString) || !optional("lastRunID", isString) || !optional("lastOutcome", isString)) return undefined
  const out: Record<string, unknown> = { isEnabled: true }
  for (const k of KNOWN_KEYS) if (o[k] !== undefined && o[k] !== null) out[k] = o[k]
  return out as unknown as Routine
}

/**
 * The source text of each item of a JSON array, or each `"key": value` of an
 * object. `json` must already have parsed. Working on the text keeps what a
 * parsed value would lose, such as integers over 2^53.
 */
function pieces(json: string): string[] {
  const out: string[] = []
  let depth = 0
  let start = 0
  let inString = false
  for (let i = 0; i < json.length; i++) {
    const c = json[i]
    if (inString) {
      if (c === "\\") i++
      else if (c === '"') inString = false
    } else if (c === '"') inString = true
    else if (c === "[" || c === "{") {
      if (++depth === 1) start = i + 1
    } else if (c === "]" || c === "}") {
      if (--depth === 0) out.push(json.slice(start, i))
    } else if (c === "," && depth === 1) {
      out.push(json.slice(start, i))
      start = i + 1
    }
  }
  return out.map((p) => p.trim()).filter((p) => p !== "")
}

/** An object's members: key to the source text of its value. */
function members(json: string): Map<string, string> {
  return new Map(
    pieces(json).map((p) => {
      const key = /^"(?:[^"\\]|\\.)*"/.exec(p)![0]
      return [JSON.parse(key) as string, p.slice(key.length).replace(/^\s*:\s*/, "")]
    }),
  )
}

/** `routine` as saved, over the entry it was read from, whose other fields stay. */
function renderEntry(routine: Routine, raw: string | undefined): string {
  const fields = raw === undefined ? new Map<string, string>() : members(raw)
  const oldSchedule = fields.get("schedule")
  for (const k of KNOWN_KEYS) {
    if (routine[k] === undefined) fields.delete(k)
    else fields.set(k, JSON.stringify(routine[k]))
  }
  if (oldSchedule !== undefined) {
    const old = members(oldSchedule)
    if (old.get("kind") === JSON.stringify(routine.schedule.kind)) {
      for (const [k, v] of members(fields.get("schedule")!)) old.set(k, v)
      fields.set("schedule", `{${[...old].map(([k, v]) => `${JSON.stringify(k)}:${v}`).join(",")}}`)
    }
  }
  return `{\n    ${[...fields].map(([k, v]) => `${JSON.stringify(k)}: ${v}`).join(",\n    ")}\n  }`
}

/** A saved entry: its text, and the id of the routine read from it (none when it was not read). */
interface SavedEntry {
  id: string | undefined
  raw: string
}

/** Reads a saved list entry by entry. Throws when it is not a JSON array. */
function readList(json: string): { routines: Routine[]; saved: SavedEntry[] } {
  if (json.trim() === "") return { routines: [], saved: [] }
  if (!Array.isArray(JSON.parse(json))) throw new Error("expected a JSON array")
  const routines: Routine[] = []
  const ids = new Set<string>()
  const saved = pieces(json).map((raw): SavedEntry => {
    const r = readEntry(JSON.parse(raw))
    // A second entry with the same id cannot be addressed, so it is only kept.
    if (!r || ids.has(r.id)) return { id: undefined, raw }
    ids.add(r.id)
    routines.push(r)
    return { id: r.id, raw }
  })
  return { routines, saved }
}

/**
 * Parses a saved routine list. Entries this version cannot read are left out;
 * text that is not a JSON array throws.
 */
export function parseRoutines(json: string): Routine[] {
  return readList(json).routines
}

function messageOf(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}

function firedAt(r: Routine): number {
  return r.lastFiredAt === undefined ? -Infinity : Date.parse(r.lastFiredAt)
}

function history(r: Routine): Partial<Routine> {
  const { lastFiredAt, lastClaimID, lastRunID, lastOutcome } = r
  return JSON.parse(JSON.stringify({ lastFiredAt, lastClaimID, lastRunID, lastOutcome })) as Partial<Routine>
}

function newId(): string {
  return globalThis.crypto.randomUUID().toUpperCase()
}

/** Routines: storage, editing, and the clock that fires them. */
export class RoutineStore {
  /** The saved routines this version can read. Change them through the methods, which save. */
  routines: Routine[] = []
  /** What the scheduler did, newest first (at most 50). */
  log: FiringRecord[] = []
  /** Seconds a runner gets to start a Bot's turn, for routines without their own `timeoutSeconds`. */
  fireTimeoutSeconds = 120
  private timer: ReturnType<typeof setTimeout> | undefined
  /** Bumped by every start and stop: a loop from an earlier start sees it and ends. */
  private generation = 0
  private ticking = false
  /** Routines whose runner has not returned yet, timed out or not. */
  private readonly inFlight = new Set<string>()
  private readonly listeners = new Set<() => void>()
  /** The list as this store last read or wrote it. */
  private saved: SavedEntry[] = []
  private savedText: string | undefined

  constructor(
    readonly storage: RoutineStorage,
    private runner?: RoutineRunner,
  ) {
    this.load()
  }

  attach(runner: RoutineRunner): void {
    this.runner = runner
  }

  /** Called after every change. Returns an unsubscribe. */
  subscribe(fn: () => void): () => void {
    this.listeners.add(fn)
    return () => this.listeners.delete(fn)
  }

  /** The change is made and saved: a subscriber that throws must not look like it failed. */
  private changed(): void {
    for (const l of this.listeners) {
      try {
        l()
      } catch (e) {
        this.note(`a subscriber failed: ${messageOf(e)}`)
      }
    }
  }

  /**
   * Reads the list back. When it cannot be read, `routines` stays as it was,
   * the log says why, and every change throws until it can be.
   */
  load(): void {
    try {
      const text = this.read()
      if (text === undefined) {
        this.routines = []
        this.saved = []
        this.savedText = undefined
      } else this.adopt(text)
    } catch (e) {
      this.note(messageOf(e))
    }
  }

  private read(): string | undefined {
    try {
      return this.storage.load()
    } catch (e) {
      throw this.unreadable(e)
    }
  }

  private unreadable(cause: unknown): RoutineStoreError {
    return new RoutineStoreError("unreadable", `the saved routines could not be read and were left as they are (${messageOf(cause)})`, { cause })
  }

  private adopt(text: string): void {
    let list: ReturnType<typeof readList>
    try {
      list = readList(text)
    } catch (e) {
      throw this.unreadable(e)
    }
    this.routines = list.routines
    this.saved = list.saved
    this.savedText = text
    const kept = list.saved.filter((s) => s.id === undefined).length
    if (kept > 0) this.note(`${kept} saved ${kept === 1 ? "entry" : "entries"} this version cannot read will not run (kept in the file)`)
  }

  /**
   * Applies `change` to the list as it is saved now, then writes it. Another
   * process's changes are read first. `change` returns `undefined` for "nothing
   * to do"; on a throw nothing changed, here or in storage.
   */
  private commit(change: (routines: Routine[]) => Routine[] | undefined): boolean {
    const text = this.read()
    // A list that has gone missing is written again from memory.
    if (text !== undefined && text !== this.savedText) this.adopt(text)
    const next = change(this.routines)
    if (!next) return false
    const left = new Map(next.map((r) => [r.id, r]))
    const saved: SavedEntry[] = []
    for (const s of this.saved) {
      if (s.id === undefined) saved.push(s)
      else {
        const r = left.get(s.id)
        if (r) saved.push({ id: s.id, raw: renderEntry(r, s.raw) })
        left.delete(s.id)
      }
    }
    for (const r of left.values()) saved.push({ id: r.id, raw: renderEntry(r, undefined) })
    const out = saved.length === 0 ? "[]" : `[\n  ${saved.map((s) => s.raw).join(",\n  ")}\n]`
    try {
      this.storage.save(out)
    } catch (e) {
      throw new RoutineStoreError("save", `could not save the routines (${messageOf(e)})`, { cause: e })
    }
    this.routines = next
    this.saved = saved
    this.savedText = out
    return true
  }

  /** Writes the list. Every method that changes it already does. Throws a {@link RoutineStoreError}. */
  save(): void {
    this.commit((all) => all)
  }

  routinesFor(botID: string): Routine[] {
    return this.routines.filter((r) => r.botID === botID).sort((a, b) => a.createdAt.localeCompare(b.createdAt))
  }

  routine(id: string): Routine | undefined {
    return this.routines.find((r) => r.id === id)
  }

  /** Adds a routine. Throws a {@link RoutineStoreError}, with nothing added, when it could not be saved. */
  create(input: {
    botID: string
    title: string
    prompt: string
    schedule: RoutineSchedule
    enabled?: boolean
    timeoutSeconds?: number
    now?: Date
  }): Routine {
    const r: Routine = {
      id: newId(),
      botID: input.botID,
      title: input.title,
      prompt: input.prompt,
      schedule: input.schedule,
      isEnabled: input.enabled ?? true,
      createdAt: isoSeconds(input.now ?? new Date()),
    }
    if (input.timeoutSeconds !== undefined) r.timeoutSeconds = input.timeoutSeconds
    this.check(r)
    this.commit((all) => [...all, r])
    this.changed()
    return r
  }

  /**
   * Replaces the routine with the same id. Its firing history only moves
   * forward, so saving a copy taken before a firing does not fire it again.
   * Throws a {@link RoutineStoreError} when it could not be saved.
   */
  update(routine: Routine): void {
    this.check(routine)
    this.edit(routine.id, (saved) => (firedAt(routine) > firedAt(saved) ? routine : { ...routine, ...history(saved) }))
  }

  /** Removes a routine. Throws a {@link RoutineStoreError} when that could not be saved. */
  delete(id: string): void {
    if (this.commit((all) => (all.some((r) => r.id === id) ? all.filter((r) => r.id !== id) : undefined))) this.changed()
  }

  /**
   * Enable or disable without deleting; the firing history is kept. Throws a
   * {@link RoutineStoreError} when it could not be saved.
   */
  setEnabled(id: string, enabled: boolean): void {
    this.edit(id, (r) => ({ ...r, isEnabled: enabled }))
  }

  private edit(id: string, change: (r: Routine) => Routine): void {
    if (this.commit((all) => (all.some((r) => r.id === id) ? all.map((r) => (r.id === id ? change(r) : r)) : undefined))) this.changed()
  }

  /** Never save an entry that would not read back. */
  private check(routine: Routine): void {
    if (!readEntry(JSON.parse(JSON.stringify(routine)))) throw new RoutineStoreError("invalid", "the routine has a missing or invalid field")
  }

  due(now: Date): Routine[] {
    return this.routines.filter((r) => isDue(r, now))
  }

  /**
   * Evaluates the clock once and fires whatever is due; returns what it fired.
   * Bots are served side by side, and one Bot's routines in turn.
   */
  async tick(now: Date = new Date()): Promise<FiringRecord[]> {
    return this.fireDue(now, () => true)
  }

  private async fireDue(now: Date, wanted: () => boolean): Promise<FiringRecord[]> {
    const byBot = new Map<string, Routine[]>()
    for (const r of this.due(now)) byBot.set(r.botID, [...(byBot.get(r.botID) ?? []), r])
    const fired: FiringRecord[] = []
    await Promise.all(
      [...byBot.values()].map(async (routines) => {
        for (const r of routines) {
          if (!wanted()) return
          // As it is saved now: it may have been edited, deleted or fired while it waited.
          const record = await this.run(r, now, (saved) => (isDue(saved, now) ? saved : undefined))
          if (record) fired.push(record)
        }
      }),
    )
    return fired
  }

  /** Fires one routine now, whatever the clock says ("Run now"). */
  async fire(routine: Routine, now: Date = new Date()): Promise<FiringRecord> {
    const record = await this.run(routine, now, () => routine)
    return record ?? this.record(routine, now, { kind: "failed", reason: "there is no such routine" })
  }

  /**
   * One firing: saves the claim, then calls the runner, then saves the outcome.
   * `pick` gives the routine to fire from its saved form, or `undefined` for none.
   */
  private async run({ id, title }: Routine, now: Date, pick: (saved: Routine) => Routine | undefined): Promise<FiringRecord | undefined> {
    const busy = this.inFlight.has(id)
    const refusal: RoutineFiring = { kind: "refused", reason: "its previous firing has not finished starting" }
    let claimed: Routine | undefined
    try {
      this.commit((all) => {
        const saved = all.find((r) => r.id === id)
        const picked = saved && pick(saved)
        if (!picked) return undefined
        // The slot is used even on a refusal; otherwise a busy Bot is hammered every tick.
        const claim = busy ? { lastOutcome: firingSummary(refusal) } : { lastClaimID: newId(), lastOutcome: "starting" }
        claimed = { ...picked, lastFiredAt: isoSeconds(now), ...claim }
        return all.map((r) => (r.id === id ? { ...r, lastFiredAt: isoSeconds(now), ...claim } : r))
      })
    } catch (e) {
      return this.record({ id, title }, now, { kind: "failed", reason: `not started: ${messageOf(e)}` })
    }
    if (!claimed) return undefined
    return this.record(claimed, now, busy ? refusal : await this.start(claimed, now))
  }

  /** Calls the runner and saves what came of it, waiting no longer than the routine's time limit. */
  private async start(claimed: Routine, now: Date): Promise<RoutineFiring> {
    const runner = this.runner
    const seconds = claimed.timeoutSeconds || this.fireTimeoutSeconds
    const abort = new AbortController()
    let timer: ReturnType<typeof setTimeout> | undefined
    let timedOut = false
    this.inFlight.add(claimed.id)
    const run = (async (): Promise<RoutineFiring> => {
      try {
        if (!runner) return { kind: "failed", reason: "no runner attached: not connected to a Space" }
        return await runner.fire({ ...claimed }, abort.signal)
      } catch (e) {
        return { kind: "failed", reason: messageOf(e) }
      }
    })()
    void run.then((firing) => {
      this.inFlight.delete(claimed.id)
      // Too late for the caller, but the Bot did get its turn.
      if (timedOut && firing.kind === "started") {
        this.settle(claimed, firing)
        this.record(claimed, now, firing)
      }
    })
    const limit = new Promise<RoutineFiring>((resolve) => {
      timer = setTimeout(
        () => {
          timedOut = true
          resolve({ kind: "failed", reason: `timed out after ${seconds} s` })
        },
        timerDelay(seconds * 1000),
      )
    })
    const firing = await Promise.race([run, limit])
    clearTimeout(timer)
    this.settle(claimed, firing)
    if (timedOut) abort.abort()
    return firing
  }

  /** Saves the outcome of the firing `claimed` names, unless a newer one has replaced it. */
  private settle(claimed: Routine, firing: RoutineFiring): void {
    const outcome = { lastOutcome: firingSummary(firing), ...(firing.kind === "started" ? { lastRunID: firing.runId } : {}) }
    try {
      this.commit((all) => {
        if (!all.some((r) => r.id === claimed.id && r.lastClaimID === claimed.lastClaimID)) return undefined
        return all.map((r) => (r.id === claimed.id ? { ...r, ...outcome } : r))
      })
    } catch (e) {
      this.note(`the outcome of "${claimed.title}" was not saved: ${messageOf(e)}`)
    }
  }

  private record(routine: Pick<Routine, "id" | "title">, now: Date, firing: RoutineFiring): FiringRecord {
    const record: FiringRecord = { routineID: routine.id, title: routine.title, at: isoSeconds(now), firing }
    this.push(record)
    this.changed()
    return record
  }

  /**
   * One loop for every routine. Ticks never overlap, and starting again ends
   * the loop that was running.
   */
  startScheduler(intervalMs = 15_000, clock: () => Date = () => new Date()): void {
    this.stopScheduler()
    const mine = this.generation
    const current = () => mine === this.generation
    const loop = async () => {
      if (!this.ticking) {
        this.ticking = true
        try {
          await this.fireDue(clock(), current)
        } catch (e) {
          this.note(`the scheduler's tick failed: ${messageOf(e)}`)
        } finally {
          this.ticking = false
        }
      }
      if (current()) this.timer = setTimeout(loop, timerDelay(intervalMs))
    }
    this.timer = setTimeout(loop, 0)
  }

  /** Stops the loop. A firing already under way finishes; no other starts. */
  stopScheduler(): void {
    this.generation++
    if (this.timer !== undefined) clearTimeout(this.timer)
    this.timer = undefined
  }

  get isSchedulerRunning(): boolean {
    return this.timer !== undefined
  }

  private push(record: FiringRecord): void {
    this.log.unshift(record)
    if (this.log.length > 50) this.log.length = 50
  }

  private note(text: string): void {
    this.push({ routineID: "", title: "Routines", at: isoSeconds(new Date()), firing: { kind: "failed", reason: text } })
  }
}
