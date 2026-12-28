// Client for an agent endpoint: a server exposing `POST /responses`.
// TODO(cua-sdk): run the agent loop through @trycua/cua (spacesd) instead.

import type { AgentMessage, UserMessage } from '../types';
import { requireSecureAgentUrl } from './endpointUrl';

const CUA_VERSION_HEADERS: Record<string, string> = {
  'X-Cua-Client-Version': `playground:${__CUA_VERSION__}`,
};

const MAX_RETRIES = 3;
const RETRY_BASE_DELAY_MS = 1000;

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
 * server declined to handle it. A lost connection, a timeout, 502, 504 or an unreadable reply can
 * all follow a step that already ran, so those are thrown for the user to decide on.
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
      return await response.json();
    }

    const message = `Request failed: ${response.status}`;
    const declined = response.status === 429 || response.status === 503;
    if (declined && attempt < MAX_RETRIES) {
      onRetry?.(attempt + 1, MAX_RETRIES);
      await delay(RETRY_BASE_DELAY_MS * 2 ** attempt, signal);
      continue;
    }
    if (declined || response.status < 500) {
      throw new AgentRequestRejectedError(message);
    }
    throw new Error(message);
  }
}
