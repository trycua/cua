// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The workspace image behind transactional mode.
 *
 * The log holds a content-addressed image of the Space's workspace (a path
 * table plus the bytes of each distinct file) and every wrapped call commits
 * the diff it made to that image in the same transaction as its outcome. The
 * image is therefore always the workspace as of the last committed call, and
 * whatever state a crash leaves the Space in, `reconcile` makes the Space
 * equal to the log again: write what is missing or different, delete the
 * tracked files the log does not have (never one that `exclude` leaves out of
 * the image: the log could not bring it back). No per-call checkpoint of the Space is needed.
 *
 * The workspace is scanned with a few POSIX tools through cua-spacesd
 * (`find`, `stat`, `sha256sum`, `xargs`; GNU or BSD flavors) and files are
 * read and written with its file transfer. What it tracks: regular files
 * (content and mode) and symbolic links (target). What it does not: empty
 * directories, ownership, timestamps, extended attributes, special files,
 * and file names containing a backslash or a newline or that are not UTF-8 (nor
 * such link targets). A workspace with such a name, or with a file or directory
 * that cannot be read, is refused: leaving the file out of the image would make
 * the next `reconcile` delete it.
 */

import { createHash } from "node:crypto"
import { moveInto, type SpacesdLike, probe, quote, sh, StagedUploads } from "./spacesd.js"

/** What transactional mode may hold. */
export interface TransactionalLimits {
  /** Most tracked files (regular files and links). Default 1000. */
  maxFiles: number
  /** Most total bytes of regular files. Default 16 MiB. */
  maxBytes: number
  /** Workspace-relative paths (files or directories; `*` and `?` match as in `find -path`) left out of the image and never touched. Default none. */
  exclude: readonly string[]
}

export const DEFAULT_TRANSACTIONAL_LIMITS: TransactionalLimits = {
  maxFiles: 1000,
  maxBytes: 16 * 1024 * 1024,
  exclude: [],
}

/** One tracked path: kind (`f` file, `l` link), mode, size, SHA-256 of the content (or of the link target) and the link target. */
export type ImageFile = { k: "f" | "l"; m: number; s: number; h: string; t?: string }

/** Path (relative to the workspace) to entry. A `Map`, since a file may be named like a property every object has. */
export type Manifest = Map<string, ImageFile>

/** The `cua.space.image` document. */
export type ImageState = {
  /** The conversation and Space this image describes. */
  owner?: number
  space?: string
  /** The life of the Space the workspace was last known to equal the image in. */
  incarnation?: string
  /** Set when the workspace outgrew the limits under explicit transactional mode: the image no longer describes it. */
  stale?: boolean
  /** By `imageKey` of the path. */
  files?: Record<string, ImageFile>
  /** Content of regular files by SHA-256, base64. */
  blobs?: Record<string, string>
}

/** The Space cannot do transactional mode (missing tools, or a file the scan cannot represent or read). */
export class TransactionalUnsupported extends Error {
  override readonly name = "TransactionalUnsupported"
}

/** The workspace is larger than the limits. */
export class TransactionalLimitExceeded extends Error {
  override readonly name = "TransactionalLimitExceeded"
  readonly reason: "files" | "bytes"
  constructor(reason: "files" | "bytes", message: string) {
    super(message)
    this.reason = reason
  }
}

function sha256(data: string | Uint8Array): string {
  return createHash("sha256").update(data).digest("hex")
}

/** Names the document format does not allow as keys. A scanned path never starts with `./`, so the prefix is unambiguous. */
const RESERVED = new Set(["__proto__", "constructor", "prototype"])

/** The key of `path` in `ImageState.files`. */
export function imageKey(path: string): string {
  return RESERVED.has(path) ? `./${path}` : path
}

/** The files of an image by path. */
export function filesOf(image: Pick<Readonly<ImageState>, "files"> | undefined): Manifest {
  return new Map(Object.entries(image?.files ?? {}).map(([key, entry]) => [normalize(key), entry]))
}

function cleanExcludes(exclude: readonly string[]): string[] {
  return exclude.map((path) => path.replace(/^(\.?\/+)+/, "").replace(/\/+$/, "")).filter((path) => path !== "")
}

function pruneExpression(exclude: readonly string[]): string {
  const paths = cleanExcludes(exclude)
  if (paths.length === 0) return ""
  const parts = paths.map((path) => `-path ${quote(`./${path}`)} -o -path ${quote(`./${path}/*`)}`)
  return `\\( ${parts.join(" -o ")} \\) -prune -o `
}

/** Whether `find -path` prunes `path`: an exclusion may use shell wildcards, which there also match `/`. */
function isExcluded(path: string, exclude: readonly string[]): boolean {
  return cleanExcludes(exclude).some((pattern) => {
    const source = pattern.replace(/\\(.)|\[(!?)([^\]]+)\]|[*?]|[.+^${}()|[\]\\]/gs, (token, escaped, not, set) => {
      if (escaped !== undefined) return escaped.replace(/[^\w]/g, "\\$&")
      if (set !== undefined) return `[${not ? "^" : ""}${set.replace(/\\/g, "\\\\")}]`
      return token === "*" ? ".*" : token === "?" ? "." : `\\${token}`
    })
    return new RegExp(`^(?:${source})(?:/.*)?$`, "s").test(path)
  })
}

/** `find` over files and links of the workspace, as shell text, with excluded paths pruned. */
function finder(exclude: readonly string[], types: "fl" | "f" | "l"): string {
  const test = types === "fl" ? "\\( -type f -o -type l \\)" : types === "f" ? "-type f" : "-type l"
  return `find . ${pruneExpression(exclude)}${test} -print`
}

function normalize(path: string): string {
  return path.replace(/^\.\//, "")
}

/** Shell text: enters `root`, checks the tools and picks the flavor of `stat`. */
function enter(root: string): string[] {
  return [
    `cd ${quote(root)} || exit 3`,
    "command -v sha256sum >/dev/null 2>&1 || exit 12",
    "command -v xargs >/dev/null 2>&1 || exit 12",
    "if stat -c %a . >/dev/null 2>&1; then STAT='stat -c %F|%a|%s|%n'; elif stat -f %Lp . >/dev/null 2>&1; then STAT='stat -f %HT|%Lp|%z|%N'; else exit 12; fi",
  ]
}

/** Entries (without hashes) from `stat` lines. */
function parseStat(stdout: string): Manifest {
  const entries: Manifest = new Map()
  for (const line of stdout.split("\n")) {
    if (line === "") continue
    const first = line.indexOf("|")
    const second = line.indexOf("|", first + 1)
    const third = line.indexOf("|", second + 1)
    if (first < 0 || second < 0 || third < 0) throw new Error(`workspace scan: unexpected line ${JSON.stringify(line)}`)
    const kind = line[0]!.toLowerCase() === "r" ? "f" : line[0]!.toLowerCase() === "s" ? "l" : undefined
    if (kind === undefined) continue
    const path = normalize(line.slice(third + 1))
    const size = Number(line.slice(second + 1, third))
    entries.set(path, { k: kind, m: kind === "f" ? Number.parseInt(line.slice(first + 1, second), 8) : 0, s: size, h: "" })
  }
  return entries
}

/** Most scans of a workspace whose files are being replaced while it is scanned. */
const MAX_SCANS = 3

/**
 * The manifest of `root`. A file that cannot be read is a
 * `TransactionalUnsupported`, never a missing entry.
 */
export async function scan(spacesd: SpacesdLike, root: string, limits: TransactionalLimits): Promise<Manifest> {
  for (let i = 0; i < MAX_SCANS; i++) {
    const { entries, unhashed } = await scanOnce(spacesd, root, limits)
    if (!(await replaced(spacesd, root, unhashed))) return entries
  }
  throw new Error("the workspace kept changing while it was being scanned")
}

/**
 * Whether any of `paths`, which the hashing pass did not read, is there after
 * all (it was replaced during the scan). One that is there and cannot be read
 * throws; one that vanished between the passes is simply not there.
 */
async function replaced(spacesd: SpacesdLike, root: string, paths: readonly string[]): Promise<boolean> {
  let found = false
  const lines = paths.map((path, i) => {
    const at = quote(`./${path}`)
    return `if [ -L ${at} ]; then echo here; elif [ -e ${at} ]; then if sha256sum -- ${at} >/dev/null 2>&1; then echo here; else echo ${i}; fi; fi`
  })
  for (const batch of batches(lines)) {
    const check = await probe(spacesd, [`cd ${quote(root)} || exit 3`, ...batch, "exit 0"].join("\n"))
    failFor(check.code, root, check.stderr || check.error)
    for (const line of check.stdout.split("\n")) {
      if (line === "") continue
      if (line !== "here") {
        throw new TransactionalUnsupported(`${paths[Number(line)]} cannot be read in the Space (exclude it, or make it readable)`)
      }
      found = true
    }
  }
  return found
}

/** `probe` for output that names files: decoding a name that is not UTF-8 would make it another name. */
async function probeNames(spacesd: SpacesdLike, script: string): ReturnType<typeof probe> {
  const out: Buffer[] = []
  const done = await probe(spacesd, script, { onStdout: (data) => void out.push(data) })
  const raw = Buffer.concat(out)
  const stdout = raw.toString("utf8")
  if (done.code === 0 && !Buffer.from(stdout).equals(raw)) {
    throw new TransactionalUnsupported("the workspace has a file name or link target that is not UTF-8")
  }
  return { ...done, stdout }
}

/**
 * A bounded stat pass first (so a huge tree is refused before anything is
 * hashed), then one hashing pass. `unhashed` are the paths the second pass did
 * not find or could not read; they are not in `entries`.
 */
async function scanOnce(
  spacesd: SpacesdLike,
  root: string,
  limits: TransactionalLimits,
): Promise<{ entries: Manifest; unhashed: string[] }> {
  const { maxFiles, maxBytes } = limits
  const list = finder(limits.exclude, "fl")
  const header = [
    ...enter(root),
    // Names the line-based scan cannot represent.
    "bs=$(printf '\\134')",
    "nl=$(printf '\\nx'); nl=${nl%x}",
    `bad=$(${list} | head -n ${maxFiles + 1} | grep -F -e "$bs" | head -n 1)`,
    `[ -z "$bad" ] || exit 11`,
    // This walks the whole tree, so what `find` cannot list shows here too, as a message instead of a path.
    `bad=$(LC_ALL=C find . ${pruneExpression(limits.exclude)}\\( -type f -o -type l \\) -path "*$nl*" -print 2>&1 | ` +
      "LC_ALL=C sed -e '/No such file or directory$/d' -e '/^find: warning:/d' | head -n 1)",
    `case "$bad" in "") ;; ./*) exit 11 ;; *) printf '%s\\n' "$bad" >&2; exit 13 ;; esac`,
  ]
  const stat = await probeNames(
    spacesd,
    [...header, `${list} | head -n ${maxFiles + 1} | tr '\\n' '\\0' | xargs -0 -r $STAT`].join("\n"),
  )
  failFor(stat.code, root, stat.stderr || stat.error)
  const entries = parseStat(stat.stdout)
  let bytes = 0
  for (const entry of entries.values()) if (entry.k === "f") bytes += entry.s
  if (entries.size > maxFiles) {
    throw new TransactionalLimitExceeded("files", `workspace has more than ${maxFiles} files`)
  }
  if (bytes > maxBytes) {
    throw new TransactionalLimitExceeded("bytes", `workspace holds ${bytes} bytes, over the limit of ${maxBytes}`)
  }
  if (entries.size === 0) return { entries, unhashed: [] }
  const hashing = await probeNames(
    spacesd,
    [
      `cd ${quote(root)} || exit 3`,
      `${finder(limits.exclude, "f")} | tr '\\n' '\\0' | xargs -0 -r sha256sum`,
      `${finder(limits.exclude, "l")} | while IFS= read -r l; do printf 'L|%s|%s\\n' "$l" "$(readlink "$l")"; done`,
    ].join("\n"),
  )
  failFor(hashing.code, root, hashing.stderr || hashing.error)
  for (const line of hashing.stdout.split("\n")) {
    if (line === "") continue
    if (line.startsWith("L|")) {
      // The path may contain the separator: it ends where a link of the first pass does.
      for (let cut = line.indexOf("|", 2); cut >= 0; cut = line.indexOf("|", cut + 1)) {
        const entry = entries.get(normalize(line.slice(2, cut)))
        if (entry?.k !== "l") continue
        entry.t = line.slice(cut + 1)
        entry.h = sha256(entry.t)
        break
      }
      continue
    }
    const { path, hash } = parseHash(line)
    const entry = entries.get(path)
    if (entry) entry.h = hash
  }
  const unhashed = [...entries].filter(([, entry]) => entry.h === "").map(([path]) => path)
  for (const path of unhashed) entries.delete(path)
  return { entries, unhashed }
}

function parseHash(line: string): { path: string; hash: string } {
  const match = /^\\?([0-9a-f]{64}) [ *](.*)$/.exec(line)
  if (!match) throw new Error(`workspace scan: unexpected hash line ${JSON.stringify(line)}`)
  return { path: normalize(match[2]!), hash: match[1]! }
}

function failFor(code: number | undefined, root: string, detail: string | undefined): void {
  if (code === 0) return
  if (code === 11) throw new TransactionalUnsupported("the workspace has a file name containing a backslash or a newline")
  if (code === 12) throw new TransactionalUnsupported("the Space lacks find, stat, xargs or sha256sum")
  if (code === 13) throw new TransactionalUnsupported(`the workspace cannot be listed (${(detail ?? "").trim()})`)
  if (code === 3) throw new Error(`workspace ${root} does not exist in the Space`)
  throw new Error(`workspace scan failed (${code ?? "no exit status"}): ${detail ?? ""}`)
}

/** Whether two entries are the same content, mode and kind. */
export function same(a: ImageFile | undefined, b: ImageFile | undefined): boolean {
  return a !== undefined && b !== undefined && a.k === b.k && a.h === b.h && (a.k === "l" || a.m === b.m)
}

/** What changes `from` into `to`. */
export function diff(from: Manifest, to: Manifest): { upsert: string[]; remove: string[] } {
  const upsert: string[] = []
  const remove: string[] = []
  for (const [path, entry] of to) if (!same(from.get(path), entry)) upsert.push(path)
  for (const path of from.keys()) if (!to.has(path)) remove.push(path)
  upsert.sort()
  remove.sort()
  return { upsert, remove }
}

/** Reads the content of `paths` (regular files) from the Space, verified against `manifest`. Base64 by SHA-256. */
export async function capture(
  spacesd: SpacesdLike,
  root: string,
  manifest: Manifest,
  paths: readonly string[],
  have: ReadonlySet<string>,
): Promise<Map<string, string>> {
  const blobs = new Map<string, string>()
  for (const path of paths) {
    const entry = manifest.get(path)
    if (!entry || entry.k !== "f" || have.has(entry.h) || blobs.has(entry.h)) continue
    const bytes = Buffer.from(await spacesd.download(`${root}/${path}`))
    if (sha256(bytes) !== entry.h) {
      throw new Error(`${path} changed while the workspace was being captured`)
    }
    blobs.set(entry.h, bytes.toString("base64"))
  }
  return blobs
}

/** Applies a diff to the image document (a draft inside a commit). */
export function applyDiff(
  image: ImageState,
  manifest: Manifest,
  changes: { upsert: readonly string[]; remove: readonly string[] },
  blobs: ReadonlyMap<string, string>,
): void {
  if (image.files === undefined) image.files = {}
  if (image.blobs === undefined) image.blobs = {}
  for (const path of changes.remove) delete image.files[imageKey(path)]
  for (const path of changes.upsert) image.files[imageKey(path)] = { ...manifest.get(path)! }
  for (const [hash, data] of blobs) image.blobs[hash] = data
  const live = new Set<string>()
  for (const entry of Object.values(image.files)) if (entry.k === "f") live.add(entry.h)
  for (const hash of Object.keys(image.blobs)) if (!live.has(hash)) delete image.blobs[hash]
}

/** Largest script passed to the guest's shell (one argument may hold 128 KiB on Linux). */
const MAX_SCRIPT = 60_000

/** `lines` in groups that each fit one script. */
function* batches(lines: Iterable<string>): Generator<string[]> {
  let batch: string[] = []
  let size = 0
  for (const line of lines) {
    const length = Buffer.byteLength(line) + 1
    if (batch.length > 0 && size + length > MAX_SCRIPT) {
      yield batch
      batch = []
      size = 0
    }
    batch.push(line)
    size += length
  }
  if (batch.length > 0) yield batch
}

/** Runs `lines` in `root` under the epoch; the first one that fails stops everything with an error. */
async function runBatches(
  spacesd: SpacesdLike,
  root: string,
  lines: Iterable<string>,
  epoch: number,
  what: string,
): Promise<void> {
  for (const batch of batches(lines)) {
    const result = await sh(spacesd, [`cd ${quote(root)} || exit 3`, "set -e", ...batch].join("\n"), { epoch })
    if (result.code !== 0) throw new Error(`${what} failed in the Space: ${result.stderr || result.error || result.code}`)
  }
}

/** Most paths held at once while looking for files to delete; the rest is found by the next round. */
const MAX_EXTRAS = 50_000

/**
 * Up to `MAX_EXTRAS` tracked-kind, non-excluded files the image does not have.
 * The list is read as it is produced, so the workspace may be of any size.
 */
async function findExtras(
  spacesd: SpacesdLike,
  root: string,
  wanted: Manifest,
  exclude: readonly string[],
): Promise<string[]> {
  const extras: string[] = []
  let undecodable: string | undefined
  let rest = Buffer.alloc(0)
  const listing = await probe(
    spacesd,
    `cd ${quote(root)} || exit 3\nfind . ${pruneExpression(exclude)}\\( -type f -o -type l \\) -print0`,
    {
      onStdout: (data) => {
        let start = 0
        const buffer = rest.length > 0 ? Buffer.concat([rest, data]) : data
        for (let end = buffer.indexOf(0, start); end >= 0; end = buffer.indexOf(0, start)) {
          const raw = buffer.subarray(start, end)
          start = end + 1
          if (extras.length >= MAX_EXTRAS) continue
          const path = normalize(raw.toString("utf8"))
          if (wanted.has(path)) continue
          if (!Buffer.from(raw.toString("utf8")).equals(raw)) undecodable ??= path
          else extras.push(path)
        }
        rest = Buffer.from(buffer.subarray(start))
      },
    },
  )
  if (listing.code === 3) throw new Error(`workspace ${root} does not exist in the Space`)
  if (listing.code !== 0) {
    throw new Error(`listing the workspace failed (${listing.code ?? "no exit status"}): ${listing.stderr || listing.error}`)
  }
  if (undecodable !== undefined) {
    throw new TransactionalUnsupported(`the workspace has a file name that is not UTF-8: ${JSON.stringify(undecodable)}`)
  }
  return extras
}

/** Deletes every tracked-kind, non-excluded file the image does not have; returns how many. */
async function deleteExtras(
  spacesd: SpacesdLike,
  root: string,
  wanted: Manifest,
  exclude: readonly string[],
  epoch: number,
): Promise<number> {
  let deleted = 0
  let previous = new Set<string>()
  for (;;) {
    const extras = await findExtras(spacesd, root, wanted, exclude)
    if (extras.length === 0) return deleted
    const stuck = extras.find((path) => previous.has(path))
    if (stuck !== undefined) throw new Error(`deleting files failed in the Space: ${stuck} is still there`)
    await runBatches(spacesd, root, extras.map((path) => `rm -f -- ${quote(`./${path}`)}`), epoch, "deleting files")
    deleted += extras.length
    previous = new Set(extras)
  }
}

/** The paths of `wanted` the workspace does not hold as they should be, and those that only differ in mode. */
async function compare(
  spacesd: SpacesdLike,
  root: string,
  wanted: Manifest,
  exclude: readonly string[],
): Promise<{ missing: string[]; modes: string[] }> {
  // Everything else has been deleted, so this lists at most the image's files.
  const stat = await probe(
    spacesd,
    [...enter(root), `find . ${pruneExpression(exclude)}\\( -type f -o -type l \\) -print0 | xargs -0 -r $STAT`].join("\n"),
  )
  failFor(stat.code, root, stat.stderr || stat.error)
  const actual = parseStat(stat.stdout)
  // Only a file of the right size can have the right content; others are not read.
  const files: string[] = []
  const links: string[] = []
  for (const [path, entry] of actual) {
    const want = wanted.get(path)
    if (want?.k !== entry.k) continue
    if (entry.k === "l") links.push(path)
    else if (want.s === entry.s) files.push(path)
  }
  const lines = [
    ...files.map((path) => `sha256sum -- ${quote(`./${path}`)}`),
    ...links.map((path, i) => `printf 'L|${i}|%s\\n' "$(readlink ${quote(`./${path}`)})"`),
  ]
  for (const batch of batches(lines)) {
    // A file that cannot be read has no hash and is written again.
    const hashing = await probe(spacesd, [`cd ${quote(root)} || exit 3`, ...batch, "exit 0"].join("\n"))
    failFor(hashing.code, root, hashing.stderr || hashing.error)
    for (const line of hashing.stdout.split("\n")) {
      if (line === "") continue
      const link = /^L\|(\d+)\|(.*)$/.exec(line)
      const { path, hash } = link ? { path: links[Number(link[1])]!, hash: sha256(link[2]!) } : parseHash(line)
      const entry = actual.get(path)
      if (entry) entry.h = hash
    }
  }
  const missing: string[] = []
  const modes: string[] = []
  for (const [path, want] of wanted) {
    const entry = actual.get(path)
    if (same(entry, want)) continue
    if (entry !== undefined && entry.k === want.k && entry.h === want.h) modes.push(path)
    else missing.push(path)
  }
  return { missing, modes }
}

/**
 * Shell text that clears a directory standing where `path` (a file or link)
 * goes. Its tracked files are gone already; what is left without data
 * (sockets, pipes, empty directories) goes too. `rmdir` refuses a directory
 * that still holds something, that is an excluded file, and the script stops.
 */
function clearDirectory(path: string, exclude: readonly string[]): string {
  const at = quote(`./${path}`)
  return `if [ -d ${at} ] && [ ! -L ${at} ]; then
find ${at} ${pruneExpression(exclude)}! -type d ! -type f ! -type l -exec rm -f -- {} +
find ${at} -depth -type d -exec rmdir -- {} \\; 2>/dev/null || :
if [ -d ${at} ]; then echo ${quote(`${path} is a directory that holds files excluded from the image`)} >&2; exit 1; fi
fi`
}

/** What `reconcile` changed. */
export interface Reconciled {
  written: number
  deleted: number
}

/**
 * Makes the workspace in the Space equal the image: files and links that are
 * missing or differ are written, anything tracked-kind that the image does not
 * have is deleted, whatever the size of the workspace. Excluded paths are
 * never touched. A deletion or write that fails throws, since the workspace
 * would silently differ from the log. Idempotent, so a crash halfway is
 * repaired by running it again. Needs every blob of the image (they are all in
 * the log). Every change carries `epoch`; `staging` is where uploads wait.
 */
export async function reconcile(
  spacesd: SpacesdLike,
  root: string,
  image: Readonly<ImageState>,
  limits: TransactionalLimits,
  { epoch, staging }: { epoch: number; staging?: string },
): Promise<Reconciled> {
  const wanted: Manifest = new Map([...filesOf(image)].filter(([path]) => !isExcluded(path, limits.exclude)))
  const deleted = await deleteExtras(spacesd, root, wanted, limits.exclude, epoch)
  const { missing, modes } = await compare(spacesd, root, wanted, limits.exclude)
  await runBatches(spacesd, root, missing.map((path) => clearDirectory(path, limits.exclude)), epoch, "clearing paths")
  const uploads = new StagedUploads(spacesd, epoch, staging)
  const place: string[] = []
  for (const path of missing) {
    const entry = wanted.get(path)!
    const at = `./${path}`
    if (entry.k === "l") {
      place.push(`mkdir -p -- ${quote(dirOf(at))}\nln -sfn -- ${quote(entry.t ?? "")} ${quote(at)}`)
      continue
    }
    const data = image.blobs?.[entry.h]
    if (data === undefined) throw new Error(`the log has no content for ${path}`)
    place.push(moveInto(await uploads.stage(Buffer.from(data, "base64")), at, entry.m))
  }
  await runBatches(spacesd, root, place, epoch, "writing files")
  await runBatches(
    spacesd,
    root,
    modes.map((path) => `chmod ${wanted.get(path)!.m.toString(8).padStart(3, "0")} ${quote(`./${path}`)}`),
    epoch,
    "setting modes",
  )
  return { written: missing.length + modes.length, deleted }
}

function dirOf(path: string): string {
  return path.slice(0, path.lastIndexOf("/"))
}

/**
 * How many processes other than Cua's own are running with a working
 * directory inside `root`: a server or watcher a bash call left behind.
 * Transactional mode cannot undo process state, so such a Space is better
 * served by checkpoints. Linux only (reads `/proc`); elsewhere 0.
 */
export async function backgroundProcesses(spacesd: SpacesdLike, root: string): Promise<number> {
  const result = await probe(
    spacesd,
    [
      "cd / || exit 0",
      "[ -d /proc/self ] || { echo 0; exit 0; }",
      "n=0",
      "for p in /proc/[0-9]*; do",
      '  pid=${p#/proc/}',
      '  [ "$pid" = "$$" ] && continue',
      '  [ "$pid" = "$PPID" ] && continue',
      '  c=$(readlink "$p/cwd" 2>/dev/null) || continue',
      `  case "$c" in ${quote(root)}|${quote(root)}/*) ;; *) continue ;; esac`,
      '  if tr "\\0" " " < "$p/cmdline" 2>/dev/null | grep -q "cua-pi-env"; then continue; fi',
      "  n=$((n+1))",
      "done",
      "echo $n",
    ].join("\n"),
  )
  return result.code === 0 ? Number(result.stdout.trim()) || 0 : 0
}
