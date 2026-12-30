/**
 * `@trycua/cua/spaces/routines-file`: a routine list in a file, for Node. Kept
 * out of `@trycua/cua/spaces/routines`, which also runs in a browser.
 *
 * ```ts
 * import { RoutineStore } from "@trycua/cua/spaces/routines"
 * import { routineFileStorage } from "@trycua/cua/spaces/routines-file"
 *
 * const routines = new RoutineStore(routineFileStorage("/path/to/routines.json"))
 * ```
 */
import { randomUUID } from "node:crypto"
import { closeSync, constants, fsyncSync, mkdirSync, openSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { basename, dirname, join } from "node:path"
import type { RoutineStorage } from "./routines.js"

function syncDirectory(dir: string): void {
  try {
    const fd = openSync(dir, "r")
    try {
      fsyncSync(fd)
    } finally {
      closeSync(fd)
    }
  } catch {
    // Windows and some file systems cannot sync a directory; the rename is done.
  }
}

/**
 * A {@link RoutineStorage} in the file at `path`. A save writes a temporary
 * file beside it, syncs it, and renames it over `path`, so a crash leaves the
 * old list or the new one. The file is readable by its owner only (0600), as
 * is a directory made for it (0700); an existing directory keeps its mode.
 */
export function routineFileStorage(path: string): RoutineStorage {
  return {
    load() {
      let bytes: Buffer
      try {
        bytes = readFileSync(path)
      } catch (e) {
        if ((e as NodeJS.ErrnoException).code === "ENOENT") return undefined
        throw e
      }
      // Fatal: a replacement character would be saved over the original bytes.
      return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes)
    },
    save(json) {
      const dir = dirname(path)
      mkdirSync(dir, { recursive: true, mode: 0o700 })
      const tmp = join(dir, `.${basename(path)}.${randomUUID()}.tmp`)
      // O_NOFOLLOW is absent on Windows.
      const fd = openSync(tmp, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | (constants.O_NOFOLLOW ?? 0), 0o600)
      try {
        try {
          writeFileSync(fd, json)
          fsyncSync(fd)
        } finally {
          closeSync(fd)
        }
        renameSync(tmp, path)
      } catch (e) {
        rmSync(tmp, { force: true })
        throw e
      }
      syncDirectory(dir)
    },
  }
}
