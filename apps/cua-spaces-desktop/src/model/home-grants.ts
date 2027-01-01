// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What the person approved for an agent home while it runs (CUA-2630): see
// every Space, use a machine. It is written to `<cua home>/agent-home/grants.json`,
// which this machine's cua daemon reads each time the home asks
// (`children/home.rs`), so an approval takes effect at once with no restart.
// The file is outside the home Space: the agent in it can never write it.
//
// Several apps can share one cua home (this one, the SwiftUI app, a second
// channel), so every writer follows the same steps. `HomeGrants.swift` is the
// other writer: change both together.
//  1. `agent-home/` is a real directory, 0700.
//  2. Take the exclusive OS lock on `grants.json.lock` (`flock` on macOS and
//     Linux, no sharing on Windows). The kernel drops it when its holder dies.
//     The lock file stays: deleting it would let two writers hold "the" lock.
//  3. Read `grants.json`, write `grants.json.tmp` (0600), fsync, rename.
// A Space's id comes from its name, and a name is free again once its Space is
// deleted: a new home starts with no entry (`forgetHomeGrants`), whatever an
// earlier home of that name was allowed.
// A symlink at any of these paths is refused. The daemon reads without the
// lock: a rename shows it the old file or the new one, never a part.
import { spawn } from "node:child_process";
import { constants } from "node:fs";
import { lstat, mkdir, open, rename, rm, type FileHandle } from "node:fs/promises";
import * as path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

export interface HomeGrantsArg {
  listAll?: boolean;
  machines?: string[];
  /** Spaces and machines @mentioned in a later request (ids and names): an @mention counts as the grant. */
  mentions?: string[];
}

/** The grants in a `spaces.setAccess` request's `home`; the wrong types are ignored. */
export function homeGrantsOf(v: unknown): HomeGrantsArg | null {
  if (!v || typeof v !== "object" || Array.isArray(v)) return null;
  const o = v as Record<string, unknown>;
  const out: HomeGrantsArg = {};
  if (typeof o.listAll === "boolean") out.listAll = o.listAll;
  if (Array.isArray(o.machines)) out.machines = [...new Set(o.machines.filter((m): m is string => typeof m === "string" && m !== ""))].sort();
  if (Array.isArray(o.mentions)) out.mentions = [...new Set(o.mentions.filter((m): m is string => typeof m === "string" && m !== ""))].sort();
  return Object.keys(out).length ? out : null;
}

type GrantsFile = Record<string, { list_all?: boolean; machines?: string[]; mentions?: string[] }>;

const LOCK_WAIT_MS = 5_000;
const LOCK_POLL_MS = 20;

// `open` flags. Windows has neither of the first two; `refuseLink` covers it there.
const NO_FOLLOW = constants.O_NOFOLLOW ?? 0;
const NO_BLOCK = constants.O_NONBLOCK ?? 0;
// libuv's UV_FS_O_EXLOCK, which Node does not export: `open` also takes the
// lock (O_EXLOCK, a `flock`) on macOS and opens with no sharing on Windows.
const OPEN_LOCKED: Partial<Record<NodeJS.Platform, number>> = { darwin: 0x20, win32: 0x1000_0000 };

const codeOf = (e: unknown) => (e as NodeJS.ErrnoException | null)?.code;

/** Throws unless `file` is a regular file or absent. */
async function refuseLink(file: string): Promise<void> {
  const st = await lstat(file).catch((e: unknown) => {
    if (codeOf(e) === "ENOENT") return null;
    throw e;
  });
  if (st && !st.isFile()) throw new Error(`${file} is not a regular file`);
}

/** Opens a regular file, never through a symlink. */
async function openRegular(file: string, flags: number): Promise<FileHandle> {
  await refuseLink(file);
  const h = await open(file, flags | NO_FOLLOW | NO_BLOCK, 0o600);
  try {
    if (!(await h.stat()).isFile()) throw new Error(`${file} is not a regular file`);
    return h;
  } catch (e) {
    await h.close();
    throw e;
  }
}

/** Linux: `flock(1)` locks the open file it inherits, so the lock stays ours after it exits. False when another writer has it. */
function flockInherited(fd: number): Promise<boolean> {
  return new Promise((resolve, reject) => {
    const child = spawn("flock", ["-x", "-n", "3"], { stdio: ["ignore", "ignore", "ignore", fd] });
    child.once("error", reject);
    child.once("exit", (code, signal) => {
      if (code === 0 || code === 1) resolve(code === 0);
      else reject(new Error(`flock failed (${signal ?? code})`));
    });
  });
}

/** One try for the lock; null when another writer has it. */
async function tryLock(file: string): Promise<FileHandle | null> {
  const openLocked = OPEN_LOCKED[process.platform];
  let h: FileHandle;
  try {
    h = await openRegular(file, constants.O_RDWR | constants.O_CREAT | (openLocked ?? 0));
  } catch (e) {
    if (openLocked !== undefined && ["EAGAIN", "EBUSY"].includes(codeOf(e) ?? "")) return null;
    throw e;
  }
  try {
    if (openLocked !== undefined || (await flockInherited(h.fd))) {
      await h.chmod(0o600);
      return h;
    }
  } catch (e) {
    await h.close();
    throw e;
  }
  await h.close();
  return null;
}

/** Waits for the lock. Closing the handle releases it. */
async function lock(file: string): Promise<FileHandle> {
  const deadline = performance.now() + LOCK_WAIT_MS;
  for (;;) {
    const h = await tryLock(file);
    if (h) return h;
    if (performance.now() >= deadline) throw new Error(`${file} is locked by another app`);
    await sleep(LOCK_POLL_MS);
  }
}

/** Makes `dir` a private directory. Its handle, to sync renames in it (null on Windows, which has no such call). */
async function openPrivateDir(dir: string): Promise<FileHandle | null> {
  await mkdir(dir, { recursive: true, mode: 0o700 });
  if (!(await lstat(dir)).isDirectory()) throw new Error(`${dir} is not a directory`);
  if (process.platform === "win32") return null;
  const h = await open(dir, constants.O_RDONLY | constants.O_DIRECTORY | NO_FOLLOW);
  try {
    await h.chmod(0o700);
    return h;
  } catch (e) {
    await h.close();
    throw e;
  }
}

/** What the file holds: nothing when it is absent. A file that cannot be read or is not a JSON object throws, so it is not overwritten. */
async function readAll(file: string): Promise<GrantsFile> {
  let text: string;
  try {
    const h = await openRegular(file, constants.O_RDONLY);
    try {
      text = await h.readFile("utf8");
    } finally {
      await h.close();
    }
  } catch (e) {
    if (codeOf(e) === "ENOENT") return {};
    throw e;
  }
  const parsed = JSON.parse(text) as unknown;
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new SyntaxError(`${file} is not a JSON object`);
  return parsed as GrantsFile;
}

/** Replaces `file` in one step. Only the lock's holder calls it, so the one temporary name is free: what is there is from a crash. */
async function replace(file: string, text: string, dir: FileHandle | null): Promise<void> {
  const tmp = `${file}.tmp`;
  await rm(tmp, { force: true });
  try {
    const h = await open(tmp, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | NO_FOLLOW, 0o600);
    try {
      await h.writeFile(text);
      await h.sync();
    } finally {
      await h.close();
    }
    await rename(tmp, file);
  } catch (e) {
    await rm(tmp, { force: true }).catch(() => {});
    throw e;
  }
  // The new file is already in place; some filesystems cannot sync a directory.
  await dir?.sync().catch(() => {});
}

const grantsFile = (cuaHome: string) => path.join(cuaHome, "agent-home", "grants.json");

/** Changes the file's entries while holding the lock. */
async function update(cuaHome: string, edit: (all: GrantsFile) => void): Promise<void> {
  const file = grantsFile(cuaHome);
  const dir = path.dirname(file);
  const dirHandle = await openPrivateDir(dir);
  try {
    const held = await lock(`${file}.lock`);
    try {
      const all = await readAll(file);
      edit(all);
      await replace(file, JSON.stringify(all), dirHandle);
    } finally {
      await held.close();
    }
  } finally {
    await dirHandle?.close();
  }
}

let last: Promise<void> = Promise.resolve();

/** This app's changes apply in the order they were made. */
function inOrder(change: () => Promise<void>): Promise<void> {
  const done = last.then(change);
  last = done.catch(() => {});
  return done;
}

/** Sets `space`'s grants in the file, keeping the other homes'. */
export function writeHomeGrants(cuaHome: string, space: string, g: HomeGrantsArg): Promise<void> {
  return inOrder(() =>
    update(cuaHome, (all) => {
      const prev = all[space] ?? {};
      // Mentions only accumulate: a later request never forgets what an earlier one named.
      const mentions = [...new Set([...(prev.mentions ?? []), ...(g.mentions ?? [])])].sort();
      all[space] = { list_all: g.listAll ?? prev.list_all ?? false, machines: g.machines ?? prev.machines ?? [], ...(mentions.length ? { mentions } : {}) };
    }),
  );
}

/** Drops `space`'s grants, keeping the other homes'. Nothing is written when it has none. */
export function forgetHomeGrants(cuaHome: string, space: string): Promise<void> {
  return inOrder(async () => {
    let all: GrantsFile;
    try {
      all = await readAll(grantsFile(cuaHome));
    } catch (e) {
      // The daemon reads a damaged file as no grants for anyone: there is nothing to drop.
      if (e instanceof SyntaxError) return;
      throw e;
    }
    if (!Object.hasOwn(all, space)) return;
    await update(cuaHome, (now) => {
      delete now[space];
    });
  });
}
