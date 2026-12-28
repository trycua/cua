// Reads of remote data with a limit on size and on how long the server may stay silent.

/** The response is larger than the caller allows. */
export class ResponseTooLargeError extends Error {
  override name = 'ResponseTooLargeError';

  constructor(maxBytes: number) {
    super(`The response is too large. The limit is ${maxBytes} bytes.`);
  }
}

/** Read a response body, stopping as soon as it passes the limit. */
export async function readBounded(
  response: Response,
  maxBytes: number,
  onProgress?: () => void
): Promise<Blob> {
  const type = response.headers.get('content-type') ?? '';
  if (Number(response.headers.get('content-length')) > maxBytes) {
    void response.body?.cancel().catch(() => {});
    throw new ResponseTooLargeError(maxBytes);
  }
  if (!response.body) return new Blob([], { type });

  // Content-Length can be absent or wrong, so count what actually arrives.
  const reader = response.body.getReader();
  const chunks: Uint8Array<ArrayBuffer>[] = [];
  let received = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return new Blob(chunks, { type });
    onProgress?.();
    received += value.byteLength;
    if (received > maxBytes) {
      void reader.cancel().catch(() => {});
      throw new ResponseTooLargeError(maxBytes);
    }
    chunks.push(value);
  }
}

export interface BoundedFetchOptions extends Omit<RequestInit, 'signal'> {
  maxBytes: number;
  signal?: AbortSignal;
  /** Give up when the server sends nothing for this long. */
  idleTimeoutMs?: number;
}

/** Fetch a URL and read the whole body, whatever the status. */
export async function fetchBounded(
  url: string,
  { maxBytes, signal, idleTimeoutMs = 60_000, ...init }: BoundedFetchOptions
): Promise<{ response: Response; body: Blob }> {
  const controller = new AbortController();
  const onAbort = () => controller.abort(signal?.reason);
  if (signal?.aborted) onAbort();
  signal?.addEventListener('abort', onAbort, { once: true });

  let timer: ReturnType<typeof setTimeout> | undefined;
  const restartTimer = () => {
    clearTimeout(timer);
    timer = setTimeout(
      () => controller.abort(new DOMException('The server stopped responding.', 'TimeoutError')),
      idleTimeoutMs
    );
  };

  try {
    restartTimer();
    const response = await fetch(url, { ...init, signal: controller.signal });
    restartTimer();
    const body = await readBounded(response, maxBytes, restartTimer);
    controller.signal.throwIfAborted();
    return { response, body };
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', onAbort);
  }
}
