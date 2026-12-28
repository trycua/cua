// Validation for the user-provided URLs the playground sends keys to or embeds.

import type { SandboxPreset } from '../constants/sandboxPresets';

const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);

function isLoopbackHost(host: string): boolean {
  return LOOPBACK_HOSTS.has(host.trim().toLowerCase());
}

/** Parse an absolute http(s) URL. Returns null for anything else, e.g. `javascript:` or `data:`. */
export function parseHttpUrl(value: string): URL | null {
  try {
    const url = new URL(value);
    return url.protocol === 'http:' || url.protocol === 'https:' ? url : null;
  } catch {
    return null;
  }
}

/**
 * Validate an agent URL and return it without a trailing slash.
 *
 * Agent requests carry provider API keys, so plain HTTP is accepted only for loopback hosts.
 *
 * @throws if the URL is not http(s), is plain HTTP to a non-loopback host, or includes
 *   credentials, a query string, or a fragment
 */
export function requireSecureAgentUrl(value: string): string {
  const url = parseHttpUrl(value);
  if (!url) {
    throw new Error('Invalid agent URL. Enter a full https:// URL.');
  }
  if (url.protocol === 'http:' && !isLoopbackHost(url.hostname)) {
    throw new Error(
      `Agent URL for ${url.host} must use https://. Plain http:// would expose your API keys and is allowed only for localhost, 127.0.0.1 and [::1].`
    );
  }
  if (url.username || url.password) {
    throw new Error('Invalid agent URL. Remove the username and password from the URL.');
  }
  if (url.search || url.hash || url.href.includes('?') || url.href.includes('#')) {
    throw new Error('Invalid agent URL. Remove the query string and fragment from the URL.');
  }
  return url.href.replace(/\/+$/, '');
}

/** Agent URL for a preset: HTTP on loopback, HTTPS everywhere else. */
export function buildAgentUrl(preset: SandboxPreset, host: string): string {
  const scheme = isLoopbackHost(host) ? 'http' : 'https';
  return `${scheme}://${host.trim()}:${preset.apiPort}`;
}

/** Screen URL for a preset. The container serves it over HTTP and it never receives API keys. */
export function buildVncUrl(preset: SandboxPreset, host: string): string {
  return `http://${host.trim()}:${preset.vncPort}${preset.vncPath}`;
}
