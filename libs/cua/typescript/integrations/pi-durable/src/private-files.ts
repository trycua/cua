// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Files that hold conversations, tool output and workspace copies are private
 * to the user running the driver: directories 0700, files 0600. Opening also
 * tightens what an earlier version created with the default umask.
 */

import { chmodSync, closeSync, mkdirSync, openSync } from "node:fs"

export const PRIVATE_DIR = 0o700
export const PRIVATE_FILE = 0o600

function codeOf(error: unknown): string | undefined {
  return (error as NodeJS.ErrnoException | undefined)?.code
}

/** Whether `error` says the path does not exist (as opposed to: could not be read). */
export function isMissing(error: unknown): boolean {
  return codeOf(error) === "ENOENT"
}

/** Mounts without Unix permissions (and paths mounted from another owner) refuse chmod; access is theirs to control. */
function tighten(path: string, mode: number): void {
  try {
    chmodSync(path, mode)
  } catch (error) {
    if (!["EPERM", "ENOTSUP", "EOPNOTSUPP", "ENOSYS", "EROFS"].includes(codeOf(error) ?? "")) throw error
  }
}

/** Creates `path` (and its parents) when needed and makes it private. */
export function privateDir(path: string): void {
  mkdirSync(path, { recursive: true, mode: PRIVATE_DIR })
  tighten(path, PRIVATE_DIR)
}

/** Makes an existing file private; a missing one is left missing. */
export function privateFileIfPresent(path: string): void {
  try {
    tighten(path, PRIVATE_FILE)
  } catch (error) {
    if (!isMissing(error)) throw error
  }
}

/** Creates `path` empty and private when missing (it is never readable by others, not even briefly), or tightens it. */
export function privateFile(path: string): void {
  closeSync(openSync(path, "a", PRIVATE_FILE))
  tighten(path, PRIVATE_FILE)
}
