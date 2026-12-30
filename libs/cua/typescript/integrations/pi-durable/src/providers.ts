// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Where Spaces come from and how their state is captured.
 *
 * `SpaceProvider` names Spaces and connects to them; `SnapshotProvider`
 * checkpoints, restores and forks them. Both are small so a host can back them
 * with any runtime: `CuaSandboxSpaces` uses the cua SDK's sandboxes, and
 * `WorkspaceSnapshots` captures one directory tree of the Space through
 * cua-spacesd itself, which works on every Space kind. A whole-machine
 * provider (disk, and with microVMs memory) plugs in through the same
 * interface.
 */

import { createHash, randomBytes } from "node:crypto"
import { link, open, readdir, readFile, rename, rm, stat } from "node:fs/promises"
import { dirname, join, posix, resolve } from "node:path"
import { isMissing, PRIVATE_FILE, privateDir, privateFileIfPresent, syncDirectory } from "./private-files.js"
import { fileState, fencingEpoch, type SpacesdLike, probe, quote, sh, StagedUploads } from "./spacesd.js"

export interface SpaceProvider {
  /** Whether the Space `name` exists. Throws when that cannot be told: only `false` lets a Space be built again. */
  exists(name: string): Promise<boolean>
  /** Create `name` from the provider's base image when it does not exist. Idempotent. */
  ensure(name: string): Promise<void>
  /** cua-spacesd of `name`. */
  spacesd(name: string): Promise<SpacesdLike>
  /** Delete `name`. */
  remove?(name: string): Promise<void>
  /** Forget cached connections to `name`: it was replaced (restored or rebuilt). */
  invalidate?(name: string): void
  /**
   * The runtime kind of `name` (`container`, `gvisor`, `microvm`, `vm`, ...),
   * when the provider knows it. `durableSpaces({ mode: "auto" })` uses it to
   * decide between transactional and checkpoint mode.
   */
  kind?(name: string): Promise<string | undefined>
}

/**
 * The driver on whose behalf a provider changes a Space. Every change carries
 * `epoch`, so the Space refuses it once a newer driver raised its epoch.
 */
export interface SpaceWriter {
  /** The driver's fencing epoch (positive). */
  readonly epoch: number
  /**
   * Throws when this driver no longer owns the session or the Space belongs to
   * another log. A provider calls it right before an operation its runtime
   * cannot fence with the epoch, such as deleting and recreating the machine.
   */
  verify?(): Promise<void>
}

/**
 * The checkpoint does not exist anywhere the provider keeps checkpoints, so
 * trying again cannot help. A provider throws this only when it knows; a
 * checkpoint that could not be read is any other error, and is retried.
 */
export class CheckpointNotFoundError extends Error {
  override readonly name = "CheckpointNotFoundError"
  readonly id: string
  constructor(id: string, message: string, options?: { cause?: unknown }) {
    super(message, options)
    this.id = id
  }
}

/** The checkpoint label is taken by different content; the existing checkpoint is left alone. */
export class CheckpointConflictError extends Error {
  override readonly name = "CheckpointConflictError"
  readonly id: string
  constructor(id: string, message: string) {
    super(message)
    this.id = id
  }
}

export interface SnapshotProvider {
  /**
   * Capture the current state of `space` as checkpoint `label` and return its
   * id. Idempotent by label: this Space's existing checkpoint is kept and
   * returned; a label taken by other content is a `CheckpointConflictError`.
   * The caller guarantees nothing mutates the Space meanwhile.
   */
  checkpoint(space: string, label: string, writer: SpaceWriter): Promise<string>
  /** Replace the state of `space` with checkpoint `id` (`CheckpointNotFoundError` when there is none). Idempotent. */
  restore(space: string, id: string, writer: SpaceWriter): Promise<void>
  /**
   * Create Space `target` from checkpoint `id` taken of `source`. Afterwards
   * `restore(target, id)` must work too. Idempotent: calling it again
   * (for example after a crash halfway) leaves `target` in that state.
   */
  fork(id: string, source: string, target: string, writer: SpaceWriter): Promise<void>
  /** Delete the checkpoint of `space` with this id (or label). One that does not exist is not an error. */
  remove?(space: string, id: string, writer: SpaceWriter): Promise<void>
  /**
   * True when a checkpoint captures the whole machine (disk and, on a microVM,
   * memory and processes), as `SandboxSnapshots` does. `mode: "auto"` keeps
   * checkpointing such Spaces when they are VMs.
   */
  readonly wholeMachine?: boolean
}

/** Longest checkpoint name a cua daemon accepts. */
const MAX_LABEL = 63
const LABEL = /^[a-z0-9][a-z0-9-]{0,62}$/

/**
 * The checkpoint label of `call` in `space`: a fixed-length hash of both, then
 * a readable part that is cut to fit. The hash comes first, so names of any
 * length that differ only near the end still get different labels.
 */
export function checkpointLabel(space: string, call: string): string {
  const digest = createHash("sha256").update(JSON.stringify([space, call])).digest("hex").slice(0, 32)
  const readable = `${space}-${call}`.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-/, "")
  return `${digest}-${readable}`.slice(0, MAX_LABEL).replace(/-+$/, "")
}

/** `label` as a checkpoint id: itself when it is one, otherwise hashed into one. */
function idOf(space: string, label: string): string {
  return LABEL.test(label) ? label : checkpointLabel(space, label)
}

function archiveName(id: string): string {
  if (!/^[a-z0-9][a-z0-9-]*$/.test(id)) throw new Error(`invalid checkpoint id ${JSON.stringify(id)}`)
  return `${id}.tar`
}

function sha256(bytes: Uint8Array | ArrayBuffer): string {
  return createHash("sha256").update(bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : bytes).digest("hex")
}

/**
 * Where checkpoint archives are kept outside the Space, so a conversation can
 * resume on another Space (another machine) after its own is lost.
 */
export interface CheckpointStore {
  /** Whether `id` is stored. Throws when that cannot be told. */
  has(id: string): Promise<boolean>
  /** Store `bytes` as `id`, durably, before resolving. Idempotent; other bytes under a stored `id` are a `CheckpointConflictError`. */
  put(id: string, bytes: Uint8Array): Promise<void>
  /** The archive `id`, or undefined when it is not stored. Throws when it cannot be read. */
  get(id: string): Promise<Uint8Array | undefined>
  remove?(id: string): Promise<void>
}

/**
 * A `CheckpointStore` in a local directory (a mounted volume or synced folder
 * makes it shared). The directory and the archives are private to this user.
 */
export class DirectoryCheckpointStore implements CheckpointStore {
  readonly #dir: string
  #opened: Promise<void> | undefined

  constructor(dir: string) {
    this.#dir = dir
  }

  #path(id: string): string {
    return join(this.#dir, archiveName(id))
  }

  /** Creates the directory, or tightens what an earlier version left readable by others. */
  #open(): Promise<void> {
    if (this.#opened === undefined) {
      const opening = (async () => {
        const made = privateDir(this.#dir)
        // A new directory is itself a name in its parent, up to the first one that was there.
        if (made !== undefined) {
          const top = dirname(resolve(made))
          for (let dir = resolve(this.#dir); dir !== top && dir !== dirname(dir); ) await syncDirectory((dir = dirname(dir)))
        }
        for (const name of await readdir(this.#dir)) if (/\.(tar|tmp)$/.test(name)) privateFileIfPresent(join(this.#dir, name))
      })()
      this.#opened = opening
      opening.catch(() => {
        if (this.#opened === opening) this.#opened = undefined
      })
    }
    return this.#opened
  }

  async has(id: string): Promise<boolean> {
    const path = this.#path(id)
    await this.#open()
    try {
      await stat(path)
      return true
    } catch (error) {
      if (isMissing(error)) return false
      throw error
    }
  }

  async put(id: string, bytes: Uint8Array): Promise<void> {
    const path = this.#path(id)
    await this.#open()
    const staging = `${path}.${process.pid}.${randomBytes(6).toString("hex")}.tmp`
    try {
      const file = await open(staging, "wx", PRIVATE_FILE)
      try {
        await file.writeFile(bytes)
        await file.sync()
      } finally {
        await file.close()
      }
      try {
        // Unlike a rename, a link never replaces an archive that is already there.
        await link(staging, path)
      } catch (error) {
        const code = (error as NodeJS.ErrnoException).code ?? ""
        const linkless = ["EPERM", "ENOTSUP", "EOPNOTSUPP", "ENOSYS"].includes(code)
        if (code !== "EEXIST" && !linkless) throw error
        const existing = await this.get(id)
        if (existing === undefined) {
          await rename(staging, path)
        } else if (!Buffer.from(existing).equals(bytes)) {
          throw new CheckpointConflictError(id, `checkpoint ${id} is already stored with different content`)
        }
      }
      // The archive's name too, also when an earlier put wrote it and died before this.
      await syncDirectory(this.#dir)
    } finally {
      await rm(staging, { force: true })
    }
  }

  async get(id: string): Promise<Uint8Array | undefined> {
    const path = this.#path(id)
    await this.#open()
    try {
      return new Uint8Array(await readFile(path))
    } catch (error) {
      if (isMissing(error)) return undefined
      throw error
    }
  }

  async remove(id: string): Promise<void> {
    await rm(this.#path(id), { force: true })
  }
}

export interface WorkspaceSnapshotsOptions {
  spaces: SpaceProvider
  /** The directory tree that is the Space's state, e.g. the agent's working directory. */
  root: string
  /** Where checkpoints are kept in the Space, outside `root`. Default `/var/tmp/cua-checkpoints`. */
  guestDir?: string
  /**
   * A copy of every checkpoint outside the Space. With it, a lost Space can be
   * rebuilt from its newest checkpoint on any machine, and forks do not read
   * from the parent's Space.
   */
  store?: CheckpointStore
}

/**
 * Checkpoints of one directory tree (`root`), stored as tar archives inside
 * the Space (and optionally copied to a `CheckpointStore`), taken through
 * cua-spacesd. Restoring replaces the tree's contents in place (the directory
 * itself keeps its identity). State outside `root` (installed packages, other
 * directories, running processes) is not captured; use a whole-machine
 * provider for that.
 */
export class WorkspaceSnapshots implements SnapshotProvider {
  readonly #spaces: SpaceProvider
  readonly #root: string
  readonly #guestDir: string
  readonly #store: CheckpointStore | undefined
  /** Clients whose checkpoint directory this process has already made private. */
  readonly #secured = new WeakSet<SpacesdLike>()

  constructor(options: WorkspaceSnapshotsOptions) {
    this.#spaces = options.spaces
    this.#root = options.root.replace(/\/+$/, "") || "/"
    this.#guestDir = options.guestDir ?? "/var/tmp/cua-checkpoints"
    // A restore empties `root` and then unpacks the archive: one kept in there would be gone.
    if (!/^\.\.(\/|$)/.test(posix.relative(this.#root, this.#guestDir))) {
      throw new TypeError(`checkpoints cannot be kept in ${this.#guestDir}, inside the workspace ${this.#root}: a restore would delete them`)
    }
    this.#store = options.store
  }

  #archive(id: string): string {
    return `${this.#guestDir}/${archiveName(id)}`
  }

  async #run(spacesd: SpacesdLike, script: string, writer: SpaceWriter, what: string): Promise<void> {
    const result = await sh(spacesd, `set -e\n${script}`, { epoch: writer.epoch })
    if (result.code !== 0) {
      throw new Error(`${what} failed (${result.code ?? result.error}): ${result.stderr.trim().slice(-500)}`)
    }
  }

  /** Makes the checkpoint directory private: it holds copies of the workspace. */
  async #secure(spacesd: SpacesdLike, writer: SpaceWriter, space: string): Promise<void> {
    if (this.#secured.has(spacesd)) return
    const dir = quote(this.#guestDir)
    await this.#run(
      spacesd,
      `umask 077
mkdir -p ${dir}
chmod 700 ${dir}
find ${dir}/. -maxdepth 1 -type f -name '*.tar*' ! -perm 600 -exec chmod 600 {} +`,
      writer,
      `prepare ${space}`,
    )
    this.#secured.add(spacesd)
  }

  /** Puts the archive `id` into the Space from `bytes`. */
  async #place(spacesd: SpacesdLike, id: string, bytes: ArrayBuffer | Uint8Array, space: string, writer: SpaceWriter): Promise<void> {
    await this.#secure(spacesd, writer, space)
    await new StagedUploads(spacesd, writer.epoch, `${this.#guestDir}/staging`).write(this.#archive(id), bytes, 0o600)
  }

  async checkpoint(space: string, label: string, writer: SpaceWriter): Promise<string> {
    const id = idOf(space, label)
    const path = this.#archive(id)
    const spacesd = await this.#spaces.spacesd(space)
    await this.#secure(spacesd, writer, space)
    await this.#run(
      spacesd,
      `mkdir -p ${quote(this.#root)}
if [ -f ${quote(path)} ]; then exit 0; fi
umask 077
# Staged under a name of its own ($$): a stale driver and its successor can checkpoint at once.
tmp=${quote(path)}.$$.tmp
# A failed attempt is retried under another name, so it must not leave a partial archive.
trap 'rm -f -- "$tmp"' EXIT
tar -C ${quote(this.#root)} -cf "$tmp" .
sync "$tmp" 2>/dev/null || sync
mv -f "$tmp" ${quote(path)}`,
      writer,
      `checkpoint ${id} of ${space}`,
    )
    // The store refuses `id` when it already holds other content.
    if (this.#store) await this.#copyOut(spacesd, id, this.#store)
    return id
  }

  async #copyOut(spacesd: SpacesdLike, id: string, store: CheckpointStore): Promise<void> {
    if (await store.has(id)) {
      const stored = await store.get(id)
      const here = await probe(spacesd, `sha256sum ${quote(this.#archive(id))}`)
      if (stored !== undefined && here.code === 0) {
        if (here.stdout.slice(0, 64) === sha256(stored)) return
        throw new CheckpointConflictError(id, `checkpoint ${id} is already stored with different content`)
      }
    }
    await store.put(id, new Uint8Array(await spacesd.download(this.#archive(id))))
  }

  async #present(spacesd: SpacesdLike, id: string): Promise<boolean> {
    return (await fileState(spacesd, this.#archive(id))) === "present"
  }

  async restore(space: string, id: string, writer: SpaceWriter): Promise<void> {
    const archive = quote(this.#archive(id))
    const root = quote(this.#root)
    const spacesd = await this.#spaces.spacesd(space)
    if (!(await this.#present(spacesd, id))) {
      const bytes = await this.#store?.get(id)
      if (bytes === undefined) {
        throw new CheckpointNotFoundError(id, `checkpoint ${id} is not in ${space}${this.#store ? " or in the store" : ""}`)
      }
      await this.#place(spacesd, id, bytes, space, writer)
    }
    await this.#run(
      spacesd,
      // The archive is read through before anything is deleted: a damaged one leaves the tree as it is.
      `tar -tf ${archive} >/dev/null
mkdir -p ${root}
find ${root}/. -mindepth 1 -maxdepth 1 -exec rm -rf {} +
tar -C ${root} -xpf ${archive}
sync`,
      writer,
      `restore ${id} into ${space}`,
    )
  }

  async fork(id: string, source: string, target: string, writer: SpaceWriter): Promise<void> {
    // Idempotent: a fork cut off halfway is completed, not skipped.
    await this.#spaces.ensure(target)
    const to = await this.#spaces.spacesd(target)
    if (!(await this.#present(to, id))) {
      const bytes = (await this.#store?.get(id)) ?? (source === target ? undefined : await this.#read(source, id))
      if (bytes === undefined) {
        throw new CheckpointNotFoundError(id, `checkpoint ${id} is not in ${source}${this.#store ? " or in the store" : ""}`)
      }
      await this.#place(to, id, bytes, target, writer)
    }
    await this.restore(target, id, writer)
  }

  /** The archive `id` from another Space, or undefined when that Space or the archive does not exist. */
  async #read(space: string, id: string): Promise<ArrayBuffer | undefined> {
    if (!(await this.#spaces.exists(space))) return undefined
    const spacesd = await this.#spaces.spacesd(space)
    return (await this.#present(spacesd, id)) ? spacesd.download(this.#archive(id)) : undefined
  }

  async remove(space: string, id: string, writer: SpaceWriter): Promise<void> {
    const spacesd = await this.#spaces.spacesd(space)
    await this.#run(spacesd, `rm -f -- ${quote(this.#archive(id))}`, writer, `remove ${id}`)
    await this.#store?.remove?.(id)
  }
}

/** Whether `error` is the cua SDK's typed "there is none"; anything else says nothing about existence. */
function isNotFound(error: unknown): boolean {
  const tag = (error as { tag?: unknown } | undefined)?.tag
  return tag === "NotFound" || tag === "SandboxNotFound"
}

async function sandboxExists(sandboxes: { get(name: string): Promise<unknown> }, name: string): Promise<boolean> {
  try {
    await sandboxes.get(name)
    return true
  } catch (error) {
    if (isNotFound(error)) return false
    throw error
  }
}

/** The parts of the cua SDK (`@trycua/cua`) `CuaSandboxSpaces` uses. */
export interface CuaSandboxesLike {
  get(name: string): Promise<unknown>
  create(options: unknown): Promise<unknown>
  connect(name: string): Promise<{ spacesd(probeTimeoutMs: number | undefined): Promise<SpacesdLike> }>
  delete_(name: string): Promise<void>
}

export interface CuaSandboxSpacesOptions {
  /** `embedded().sandboxes()` or `connect().sandboxes()` from `@trycua/cua`. */
  sandboxes: CuaSandboxesLike
  /** Builds the create options of a new Space (`SandboxCreateOptions.create({...})`). */
  createOptions: (name: string) => unknown
}

/** Spaces as cua sandboxes: one sandbox per name, created on demand. */
export class CuaSandboxSpaces implements SpaceProvider {
  readonly #options: CuaSandboxSpacesOptions
  readonly #clients = new Map<string, Promise<SpacesdLike>>()

  constructor(options: CuaSandboxSpacesOptions) {
    this.#options = options
  }

  exists(name: string): Promise<boolean> {
    return sandboxExists(this.#options.sandboxes, name)
  }

  async ensure(name: string): Promise<void> {
    if (await this.exists(name)) return
    try {
      await this.#options.sandboxes.create(this.#options.createOptions(name))
    } catch (error) {
      // A concurrent create of the same name won the race.
      if (!(await this.exists(name))) throw error
    }
  }

  spacesd(name: string): Promise<SpacesdLike> {
    let client = this.#clients.get(name)
    if (client === undefined) {
      client = this.#connect(name)
      this.#clients.set(name, client)
      client.catch(() => this.#clients.delete(name))
    }
    return client
  }

  /**
   * cua-spacesd of `name`, waiting (up to a minute) while it starts: a Space
   * that was just restarted, created or restored may not answer yet.
   */
  async #connect(name: string): Promise<SpacesdLike> {
    const deadline = Date.now() + 60_000
    for (let delay = 250; ; delay = Math.min(delay * 2, 2_000)) {
      try {
        const sandbox = await this.#options.sandboxes.connect(name)
        return await sandbox.spacesd(60_000)
      } catch (error) {
        const tag = (error as { tag?: string })?.tag
        if (tag !== "SpacesdNotAvailable" || Date.now() + delay > deadline) throw error
        await new Promise((resolve) => setTimeout(resolve, delay))
      }
    }
  }

  async remove(name: string): Promise<void> {
    this.#clients.delete(name)
    await this.#options.sandboxes.delete_(name)
  }

  invalidate(name: string): void {
    this.#clients.delete(name)
  }

  async kind(name: string): Promise<string | undefined> {
    try {
      const sandbox = (await this.#options.sandboxes.get(name)) as { kind?: unknown } | undefined
      const kind = typeof sandbox?.kind === "function" ? await (sandbox.kind as () => unknown).call(sandbox) : sandbox?.kind
      return typeof kind === "string" ? kind : undefined
    } catch {
      return undefined
    }
  }
}

/** The checkpoint calls of the cua SDK's `Sandboxes` (`@trycua/cua`). */
export interface CuaCheckpointsLike {
  checkpoint(name: string, checkpoint: string): Promise<unknown>
  fork(source: string, name: string): Promise<unknown>
  checkpoints(): Promise<Array<{ name: string; source?: string }>>
  deleteCheckpoint(name: string): Promise<void>
  get(name: string): Promise<unknown>
  delete_(name: string): Promise<void>
}

/**
 * Whole-machine checkpoints of cua sandboxes (`cua sb checkpoint` / `fork`):
 * memory and disk on a microVM, the filesystem of a container. A restore
 * replaces the Space with a fork of the checkpoint under the same name, so
 * running processes come back as they were. Checkpoints live with the cua
 * daemon, outside the Space, so a lost Space is rebuilt from them.
 */
export class SandboxSnapshots implements SnapshotProvider {
  readonly wholeMachine = true
  readonly #sandboxes: CuaCheckpointsLike

  constructor(options: { sandboxes: CuaCheckpointsLike }) {
    this.#sandboxes = options.sandboxes
  }

  async #find(id: string): Promise<{ name: string; source?: string } | undefined> {
    return (await this.#sandboxes.checkpoints()).find((c) => c.name === id)
  }

  /** Whether checkpoint `id` of `space` exists; one taken of another sandbox is a conflict. */
  async #taken(id: string, space: string): Promise<boolean> {
    const found = await this.#find(id)
    if (found?.source !== undefined && found.source !== space) {
      throw new CheckpointConflictError(id, `checkpoint ${id} was taken of ${found.source}, not of ${space}`)
    }
    return found !== undefined
  }

  /** The cua daemon does not check an epoch on machine operations, so the driver is checked right before each. */
  async #verify(writer: SpaceWriter): Promise<void> {
    fencingEpoch(writer.epoch)
    await writer.verify?.()
  }

  async checkpoint(space: string, label: string, writer: SpaceWriter): Promise<string> {
    const id = idOf(space, label)
    if (await this.#taken(id, space)) return id
    await this.#verify(writer)
    try {
      await this.#sandboxes.checkpoint(space, id)
    } catch (error) {
      // A concurrent or interrupted attempt that finished.
      if (!(await this.#taken(id, space))) throw error
    }
    return id
  }

  async restore(space: string, id: string, writer: SpaceWriter): Promise<void> {
    if ((await this.#find(id)) === undefined) throw new CheckpointNotFoundError(id, `no checkpoint ${id}`)
    if (await sandboxExists(this.#sandboxes, space)) {
      await this.#verify(writer)
      await this.#sandboxes.delete_(space)
    }
    await this.#verify(writer)
    await this.#sandboxes.fork(id, space)
  }

  async fork(id: string, source: string, target: string, writer: SpaceWriter): Promise<void> {
    if (source === target) {
      // Rebuilding a lost Space: whatever is left under the name is replaced.
      await this.restore(target, id, writer)
      return
    }
    if (await sandboxExists(this.#sandboxes, target)) return
    if ((await this.#find(id)) === undefined) throw new CheckpointNotFoundError(id, `no checkpoint ${id}`)
    await this.#verify(writer)
    await this.#sandboxes.fork(id, target)
  }

  async remove(_space: string, id: string, writer: SpaceWriter): Promise<void> {
    await this.#verify(writer)
    try {
      await this.#sandboxes.deleteCheckpoint(id)
    } catch (error) {
      if (!isNotFound(error)) throw error
    }
  }
}
