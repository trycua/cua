// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Reading a pairing code from what a person typed, pasted or scanned. The
 * same rules as `cua_host::normalize_pairing_code`, so the page accepts
 * what `cua host setup --pair` accepts: 12 Crockford base32 characters in
 * any case, with or without dashes and spaces, `I`/`L` read as `1` and `O`
 * as `0`, or an add-machine link (`https://cua.ai/add/<code>`).
 */

const ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN = 12;

/** The code in canonical form (12 upper-case characters), or null when `input` can't be a code. */
export function normalizePairingCode(input: string): string | null {
  let s = input.trim();
  const at = s.indexOf("/add/");
  if (at >= 0) s = s.slice(at + "/add/".length).split(/[?#/]/)[0] ?? "";
  if (s.startsWith("cpc_")) s = s.slice(4);
  let out = "";
  for (const raw of s) {
    const c = raw.toUpperCase();
    if (c === "-" || c === " ") continue;
    const mapped = c === "I" || c === "L" ? "1" : c === "O" ? "0" : c;
    if (mapped.length !== 1 || !ALPHABET.includes(mapped)) return null;
    out += mapped;
  }
  return out.length === CODE_LEN ? out : null;
}

/** `XXXX-XXXX-XXXX`; input that is not a code comes back as typed. */
export function displayPairingCode(input: string): string {
  const c = normalizePairingCode(input);
  return c ? `${c.slice(0, 4)}-${c.slice(4, 8)}-${c.slice(8)}` : input;
}

/** The relay an add-machine link names (`?relay=<url>`), or null. */
export function pairingLinkRelay(input: string): string | null {
  try {
    const v = new URL(input.trim()).searchParams.get("relay")?.trim();
    return v ? v : null;
  } catch {
    return null;
  }
}

/** The relay a code joins through when nothing names another (`cua_host::DEFAULT_RELAY_URL`). */
export const DEFAULT_RELAY_URL = "https://relay.cua.ai";

/**
 * A relay address in the one form that is both shown and used, or null when
 * it can't be a relay: http(s) only, and no user name or password, which
 * could make another host look like Cua's.
 */
export function relayAddress(relay: string): string | null {
  try {
    const url = new URL(relay.trim());
    if ((url.protocol !== "https:" && url.protocol !== "http:") || url.username || url.password) return null;
    return url.href.replace(/\/+$/, "");
  } catch {
    return null;
  }
}

/** Where a code would take this computer. */
export interface JoinTarget {
  /** The canonical code, or null while the text isn't one. */
  code: string | null;
  /** The relay named with the code, as given; null for the default one. */
  relay: string | null;
  /** The relay's address to show, or null when the named one can't be used. */
  address: string | null;
  /** The code is still the one a link filled in. */
  fromLink: boolean;
}

/**
 * Reads what is in the code field, opened with `link` (its code and relay).
 * A link typed or pasted there names its own relay. The opening link's relay
 * goes only with the opening link's code, never with another code.
 */
export function joinTarget(input: string, link: { code: string; relay: string | null }): JoinTarget {
  const code = normalizePairingCode(input);
  const fromLink = code !== null && code === normalizePairingCode(link.code);
  const relay = pairingLinkRelay(input) ?? (fromLink && !input.includes("/add/") ? (link.relay ?? pairingLinkRelay(link.code)) : null);
  return { code, relay, address: relayAddress(relay ?? DEFAULT_RELAY_URL), fromLink };
}
