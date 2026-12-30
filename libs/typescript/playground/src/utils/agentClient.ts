// Client for an agent endpoint: a server exposing `POST /responses`.
// TODO(cua-sdk): run the agent loop through @trycua/cua (spacesd) instead.

import type { AgentMessage, UserMessage } from '../types';
import { readBounded } from './boundedFetch';
import { requireSecureAgentUrl } from './endpointUrl';

const CUA_VERSION_HEADERS: Record<string, string> = {
  'X-Cua-Client-Version': `playground:${__CUA_VERSION__}`,
};

const MAX_RETRIES = 3;
const RETRY_BASE_DELAY_MS = 1000;
// Waiting longer would use up the time of the step, and end it as if its outcome were unknown
const MAX_RETRY_DELAY_MS = 30_000;
// A step returns a few messages and at most a few screenshots
const MAX_REPLY_BYTES = 100 * 1024 * 1024;

export interface AgentRequestParams {
  model: string;
  input: (UserMessage | AgentMessage)[];
  agent_kwargs?: Record<string, unknown>;
  env?: Record<string, string>;
}

export interface AgentRequestOptions {
  /** Identifies one agent step. Reuse it when repeating a step whose outcome is unknown. */
  idempotencyKey: string;
  signal: AbortSignal;
  apiKey?: string;
  onRetry?: (attempt: number, maxRetries: number) => void;
}

export interface AgentResponse {
  status?: string;
  error?: string;
  output?: AgentMessage[];
}

/** The server refused the request, so the agent did not act on it. */
export class AgentRequestRejectedError extends Error {}

/** Check the parts of a reply that the agent loop depends on. */
function parseReply(text: string): AgentResponse {
  const reply: unknown = JSON.parse(text);
  const isObject = (value: unknown) => typeof value === 'object' && value !== null;
  if (!isObject(reply)) throw new Error('The agent sent an invalid reply.');

  const { error, output } = reply as { error?: unknown; output?: unknown };
  if (output !== undefined && output !== null) {
    if (!Array.isArray(output) || !output.every(isObject)) {
      throw new Error('The agent sent an invalid reply.');
    }
  }
  return {
    ...(reply as AgentResponse),
    ...(isObject(error) && { error: JSON.stringify(error) }),
  };
}

/** How long the server asks to wait: `Retry-After` is a number of seconds or a date. */
function getRetryAfterMs(response: Response): number {
  const value = response.headers.get('retry-after')?.trim() ?? '';
  if (/^\d+$/.test(value)) return Number(value) * 1000;
  const date = Date.parse(value);
  return Number.isNaN(date) ? 0 : date - Date.now();
}

function delay(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(signal.reason);
      return;
    }
    const onAbort = () => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal.addEventListener('abort', onAbort, { once: true });
  });
}

/**
 * Run one agent step.
 *
 * A step can click, type or send, so it is repeated automatically only after 429 or 503, where the
 * server declined to handle it. A lost connection, a timeout, 408, 409, 502, 504 or an unreadable
 * reply can all follow a step that already ran, so those are thrown for the user to decide on.
 */
export async function createAgentResponse(
  agentUrl: string,
  params: AgentRequestParams,
  { idempotencyKey, signal, apiKey, onRetry }: AgentRequestOptions
): Promise<AgentResponse> {
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    'Idempotency-Key': idempotencyKey,
    ...CUA_VERSION_HEADERS,
  };
  if (apiKey) {
    headers['X-API-Key'] = apiKey;
  }
  const url = `${requireSecureAgentUrl(agentUrl)}/responses`;
  const body = JSON.stringify(params);

  for (let attempt = 0; ; attempt++) {
    const response = await fetch(url, {
      method: 'POST',
      headers,
      body,
      signal,
      // Following a redirect could resend the keys to another host or over plain HTTP.
      redirect: 'error',
    });
    if (response.ok) {
      return parseReply(await (await readBounded(response, MAX_REPLY_BYTES)).text());
    }
    void response.body?.cancel().catch(() => {});

    const message = `Request failed: ${response.status}`;
    const declined = response.status === 429 || response.status === 503;
    const retryDelay = Math.max(RETRY_BASE_DELAY_MS * 2 ** attempt, getRetryAfterMs(response));
    if (declined && attempt < MAX_RETRIES && retryDelay <= MAX_RETRY_DELAY_MS) {
      onRetry?.(attempt + 1, MAX_RETRIES);
      await delay(retryDelay, signal);
      continue;
    }
    // 409 is the usual answer while the same idempotency key is still being handled, and a proxy can
    // send 408 for a step it already passed on.
    const outcomeUnknown = response.status === 408 || response.status === 409;
    if (declined || (response.status < 500 && !outcomeUnknown)) {
      throw new AgentRequestRejectedError(message);
    }
    throw new Error(message);
  }
}
