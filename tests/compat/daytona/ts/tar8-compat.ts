// node-tar 8 is the patched release (the 7.x line carries the extraction
// CVEs, so the harness cannot stay on it). Its create() without `file`
// returns a web ReadableStream, while the pinned, unmodified @daytonaio/sdk
// (ObjectStorage.uploadAsTar) still calls `.pipe()` on it as a Node stream.
//
// The SDK stays untouched: the CommonJS tar module it loads gets create()/c()
// that hand back a Node Readable over the same web stream. Options (cwd,
// portable, gzip, filter, mtime) pass through unchanged, and a `file:` create
// (a promise) is left alone. Drop this once the pinned SDK supports tar 8.
import { createRequire } from 'node:module'
import { Readable } from 'node:stream'
import type { ReadableStream as WebReadableStream } from 'node:stream/web'

const tar = createRequire(import.meta.url)('tar') as Record<string, (...a: unknown[]) => unknown>

const isWebStream = (v: unknown): v is WebReadableStream =>
  !!v && typeof (v as { getReader?: unknown }).getReader === 'function'

for (const name of ['create', 'c'] as const) {
  const upstream = tar[name]
  if ((upstream as { __nodeStream?: boolean }).__nodeStream) continue
  const wrapped = function (this: unknown, ...args: unknown[]) {
    const out = upstream.apply(this, args)
    return isWebStream(out) ? Readable.fromWeb(out) : out
  }
  ;(wrapped as { __nodeStream?: boolean }).__nodeStream = true
  tar[name] = wrapped
}
