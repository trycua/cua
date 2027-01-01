/**
 * `McpHttpTransport`: the Spaces MCP server over streamable HTTP, as served
 * by `cua daemon` at `<loopback>/mcp`.
 *
 * This is what a webview or browser uses when it can reach the daemon's
 * loopback listener: `POST /mcp` with one JSON-RPC message, answered with
 * `application/json`. The daemon mints an `Mcp-Session-Id` on `initialize`;
 * every later request carries it, and a 404 means the session is gone (the
 * daemon restarted), which this transport reports as a `TransportError` with
 * code 404 so `McpSession` re-initializes on the next call.
 *
 * The bearer is the daemon's loopback token (`GetInfo.loopback_token`, or the
 * `token` in `~/.cua/daemon.json`). Nothing here imports Node builtins.
 */

import {
  type Json,
  type RpcOutgoing,
  type RpcResponse,
  type SendOptions,
  type Transport,
  TransportError,
} from "./types.js"
import { timerDelay } from "../timer.js"

/** The `fetch` shape this needs (the global one, or an injected fake). */
export type FetchFn = (
  input: string,
  init: { method: string; headers: Record<string, string>; body?: string; signal?: AbortSignal },
) => Promise<{
  status: number
  ok: boolean
  headers: { get(name: string): string | null }
  text(): Promise<string>
}>

export interface McpHttpOptions {
  /** Daemon loopback base URL (`http://127.0.0.1:<port>`) or the full `/mcp` URL. */
  url: string
  /** The daemon's loopback bearer token. */
  token?: string
  /** Inject a fetch (tests, a Tauri HTTP plugin). Defaults to `globalThis.fetch`. */
  fetch?: FetchFn
}

export const SESSION_HEADER = "mcp-session-id"

/** How long `close()` waits for the daemon to end the session. */
const CLOSE_TIMEOUT_MS = 5_000

const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "[::1]"])

// The absolute URL a bearer may be sent to: https anywhere, plain http only on
// this machine. The caller fetches the returned URL, so what was checked is
// what is used. A webview may pass a path, resolved against its own page.
function bearerEndpoint(endpoint: string): string {
  let url: URL
  try {
    url = new URL(endpoint, globalThis.location?.href)
  } catch {
    throw new TransportError("a bearer token needs an absolute https: or loopback http: URL")
  }
  if (url.protocol === "https:" || (url.protocol === "http:" && LOOPBACK_HOSTS.has(url.hostname))) return url.href
  throw new TransportError(`refusing to send a bearer token to ${url.origin}: use https: or a loopback host`)
}

// Whether a reply is a redirect, or came from following one (an injected
// fetch may ignore `redirect`). Browsers report an unfollowed redirect as an
// opaque reply with status 0, Node as the 3xx itself.
function isRedirect(response: { status: number; type?: string; redirected?: boolean }): boolean {
  return (
    response.type === "opaqueredirect" ||
    response.redirected === true ||
    (response.status >= 300 && response.status < 400)
  )
}

export class McpHttpTransport implements Transport {
  readonly kind = "http"
  // Really private: a logged or serialized client must not show the bearer or
  // the session id.
  readonly #endpoint: string
  readonly #token: string | undefined
  readonly #doFetch: FetchFn
  #session: string | undefined

  constructor(options: McpHttpOptions) {
    const base = options.url.replace(/\/+$/, "")
    const endpoint = base.endsWith("/mcp") ? base : `${base}/mcp`
    this.#endpoint = options.token ? bearerEndpoint(endpoint) : endpoint
    this.#token = options.token
    const f = options.fetch ?? (globalThis.fetch as unknown as FetchFn | undefined)
    if (!f) throw new TransportError("no fetch available; pass options.fetch")
    // Every request: a followed redirect would repeat the session id and the
    // request body wherever it leads.
    this.#doFetch = (input, init) => {
      const direct = { ...init, redirect: "manual" as const }
      return f(input, direct)
    }
  }

  /** `text` without the bearer or a URL's password: `fetch` quotes what it refuses. */
  #redact(text: string): string {
    const token = this.#token?.trim()
    return (token ? text.replaceAll(token, "***") : text).replace(/\/\/[^/\s]*@/g, "//***@")
  }

  /** The session id the daemon minted, once initialized. */
  get sessionId(): string | undefined {
    return this.#session
  }

  async send(message: RpcOutgoing, options: SendOptions = {}): Promise<RpcResponse | null> {
    const headers: Record<string, string> = {
      "content-type": "application/json",
      accept: "application/json, text/event-stream",
    }
    if (this.#token) headers.authorization = `Bearer ${this.#token}`
    const session = message.method === "initialize" ? undefined : this.#session
    if (session) headers[SESSION_HEADER] = session
    const controller = new AbortController()
    const timer =
      options.timeoutSeconds === undefined
        ? undefined
        : setTimeout(() => controller.abort(), timerDelay(options.timeoutSeconds * 1000))
    const onAbort = () => controller.abort()
    if (options.signal?.aborted) onAbort()
    else options.signal?.addEventListener("abort", onAbort, { once: true })
    let response
    let text
    try {
      try {
        response = await this.#doFetch(this.#endpoint, {
          method: "POST",
          headers,
          body: JSON.stringify(message),
          signal: controller.signal,
        })
      } catch (cause) {
        throw new TransportError(
          this.#redact(`${message.method}: the daemon at ${this.#endpoint} did not answer (${String(cause)})`),
        )
      }
      // Receiving headers does not complete the reply: keep cancellation live
      // until the body is consumed, and retain the body reader's error semantics.
      text = await response.text()
    } finally {
      if (timer) clearTimeout(timer)
      options.signal?.removeEventListener("abort", onAbort)
    }
    if (isRedirect(response)) {
      throw new TransportError(
        this.#redact(`${message.method}: the daemon at ${this.#endpoint} answered with a redirect, which is not followed`),
        response.status || undefined,
      )
    }
    if (response.status === 404 && session) {
      // The daemon forgot the session (it restarted): make the next call
      // initialize again, unless another call already has.
      if (this.#session === session) this.#session = undefined
      throw new TransportError(`${message.method}: MCP session expired`, 404)
    }
    if (response.status === 401) {
      throw new TransportError(`${message.method}: the daemon refused the bearer token`, 401)
    }
    if (!response.ok && response.status !== 202) {
      throw new TransportError(`${message.method}: HTTP ${response.status} ${text.slice(0, 200)}`, response.status)
    }
    const minted = response.headers.get(SESSION_HEADER)
    // A late reply on an old session must not replace the current one.
    if (minted && (message.method === "initialize" || this.#session === session)) this.#session = minted
    if (!("id" in message) || text.trim() === "") return null
    let parsed: Json
    try {
      parsed = JSON.parse(text) as Json
    } catch {
      throw new TransportError(`${message.method}: the daemon returned non-JSON: ${text.slice(0, 200)}`)
    }
    if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new TransportError(`${message.method}: the daemon returned a non-object reply`)
    }
    return parsed as unknown as RpcResponse
  }

  /** Ends the MCP session (`DELETE /mcp`). Never throws, and gives up on a
   * daemon that does not answer. */
  async close(): Promise<void> {
    if (!this.#session) return
    const headers: Record<string, string> = { [SESSION_HEADER]: this.#session }
    if (this.#token) headers.authorization = `Bearer ${this.#token}`
    this.#session = undefined
    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), CLOSE_TIMEOUT_MS)
    try {
      const response = await this.#doFetch(this.#endpoint, { method: "DELETE", headers, signal: controller.signal })
      await response.text()
    } catch {
      /* the daemon is gone, which is the state we wanted */
    } finally {
      clearTimeout(timer)
    }
  }
}
