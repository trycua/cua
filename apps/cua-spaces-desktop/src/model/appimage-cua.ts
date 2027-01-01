// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The daemon of an AppImage build. An AppImage runs from a FUSE mount that
// stays as long as any process started from it does, and the daemon outlives
// the app (it keeps the Spaces running), as it does with the SwiftUI app. Run
// from the mount, it would keep the AppImage mounted after the app quit. So
// the app starts it from a copy of the bundled `cua` in the user's data
// folder, one per AppImage build, as the CLI is copied onto PATH. A copy of
// another build is removed; a daemon still running from it keeps its file
// until it exits, and this app replaces that daemon as one of another build.
import { createHash, randomBytes } from "node:crypto";
import { chmodSync, closeSync, constants, copyFileSync, lstatSync, mkdirSync, openSync, readdirSync, readSync, renameSync, rmSync, statSync } from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

/** Streaming SHA-256 hex digest of `file` (keeps memory bounded for large binaries). */
function sha256File(file: string): string {
  const hash = createHash("sha256");
  const buf = Buffer.allocUnsafe(64 * 1024);
  const fd = openSync(file, "r");
  try {
    for (;;) {
      const n = readSync(fd, buf, 0, buf.length, null);
      if (n === 0) break;
      hash.update(buf.subarray(0, n));
    }
  } finally {
    closeSync(fd);
  }
  return hash.digest("hex");
}

/** `$XDG_DATA_HOME/cua-spaces/daemon` (`~/.local/share/...` by default). */
export function appImageDaemonRoot(env: NodeJS.ProcessEnv = process.env): string {
  const data = env.XDG_DATA_HOME || path.join(os.homedir(), ".local", "share");
  return path.join(data, "cua-spaces", "daemon");
}

/**
 * The `cua` to start the daemon with: `bundled` copied under `root`, in a
 * folder named after this build (`version`, and the file's size and time,
 * which tell two builds of a version apart). An existing copy is reused only
 * when it is a regular (non-symlink) file with the exact same size and SHA-256
 * digest as `bundled`; otherwise it is replaced atomically. Falls back to
 * `bundled` when the copy cannot be made.
 */
export function appImageCua(bundled: string, root: string, version: string): string {
  try {
    const st = statSync(bundled);
    if (!st.isFile()) return bundled;
    const build = `${version}-${st.size}-${Math.trunc(st.mtimeMs)}`.replace(/[^\w.-]/g, "_");
    mkdirSync(root, { recursive: true, mode: 0o700 });
    const rootSt = lstatSync(root);
    if (rootSt.isSymbolicLink() || !rootSt.isDirectory()) {
      throw new Error(`${root} is not a real directory`);
    }
    chmodSync(root, 0o700);
    const dir = path.join(root, build);
    try {
      const dirSt = lstatSync(dir);
      if (dirSt.isSymbolicLink() || !dirSt.isDirectory()) {
        rmSync(dir, { recursive: true, force: true });
      }
    } catch {
      // Does not exist yet.
    }
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    chmodSync(dir, 0o700);
    const copy = path.join(dir, path.basename(bundled));
    let current = false;
    try {
      const copySt = lstatSync(copy);
      if (copySt.isFile() && !copySt.isSymbolicLink() && copySt.size === st.size && sha256File(copy) === sha256File(bundled)) {
        if ((copySt.mode & 0o777) !== 0o755) {
          chmodSync(copy, 0o755);
          const recheck = lstatSync(copy);
          current = recheck.isFile() && !recheck.isSymbolicLink() && (recheck.mode & 0o777) === 0o755;
        } else {
          current = true;
        }
      }
    } catch {
      current = false;
    }
    if (!current) {
      // Written aside with an exclusive random suffix and renamed in, so a
      // daemon never starts a half-written file and any symlink or tampered
      // file at `copy` (or a pre-planted partial path) is never followed.
      const partial = `${copy}.${process.pid}.${randomBytes(8).toString("hex")}.partial`;
      copyFileSync(bundled, partial, constants.COPYFILE_EXCL);
      try {
        chmodSync(partial, 0o755);
        renameSync(partial, copy);
      } catch (err) {
        rmSync(partial, { force: true });
        throw err;
      }
    }
    for (const other of readdirSync(root)) {
      if (other !== build) rmSync(path.join(root, other), { recursive: true, force: true });
    }
    return copy;
  } catch (error) {
    console.warn(`[cua-spaces] could not copy cua out of the AppImage, the daemon runs from it: ${error instanceof Error ? error.message : String(error)}`);
    return bundled;
  }
}
