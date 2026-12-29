// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import type { EnrollState } from "../data/live/enroll";
import { readPatiently, type SealedStore } from "../store/sealed";

const SIGNED_OUT: EnrollState = { state: "refused", message: "Signed out." };

/** The slot that says whose saved data this is: the account that was last enrolled on this phone. */
const OWNER = "owner";

export interface AccountDeps {
  /** The signed-in account's id, or null when its token does not say. */
  subject: string | null;
  device: { check(): Promise<EnrollState>; enroll(): Promise<EnrollState> };
  store: SealedStore;
  /** The push registration this phone remembers is not this account's (or not this enrollment's) any more. */
  forgetRegistration(): void;
}

/**
 * What happens between signing in and seeing anything: the saved data on this phone is this account's or it is wiped,
 * and the phone is enrolled. Without a connection, an account that was enrolled here before opens on what was saved;
 * its calls fail as offline ones and the relay still decides once it is reached.
 *
 * The account can leave during any of these steps. From then on the saved data, the push registration and the token are
 * the next account's, so nothing is wiped, forgotten or registered any more.
 */
export async function settleAccount(d: AccountDeps): Promise<EnrollState> {
  let owner: string | null;
  try {
    owner = await readPatiently(d.store, OWNER);
  } catch {
    // Whose data it is cannot be told yet, so it is neither shown nor thrown away.
    return { state: "refused", message: "What is saved on this phone cannot be read yet. Unlock the phone and check again." };
  }
  // A closed store reads as empty, which would pass for nobody's data and wipe the next account's.
  if (d.store.closed) return SIGNED_OUT;
  const known = d.subject !== null && owner === d.subject;
  // Another account's unsent messages and threads (or nobody's we can name) are never this account's to send or see.
  if (!known) {
    await d.store.clear();
    d.forgetRegistration();
  }
  if (d.store.closed) return SIGNED_OUT;
  let s = await d.device.check();
  if (d.store.closed) return SIGNED_OUT;
  if (s.state === "refused" && s.offline) return known ? { state: "enrolled" } : s;
  if (s.state !== "enrolled") {
    s = await d.device.enroll();
    if (d.store.closed) return SIGNED_OUT;
    // A phone that had to be added again has no registration on the relay, whatever it remembers.
    d.forgetRegistration();
  }
  if (s.state === "enrolled" && d.subject !== null) await d.store.set(OWNER, d.subject);
  return s;
}
