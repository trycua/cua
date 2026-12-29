// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * What the phone keeps on disk between launches: the outbox, cached threads and the last Spaces list.
 *
 * Every value is sealed (AES-256-GCM, `core/src/store.rs`) with a key that lives in the Keychain on this phone only,
 * bound to its slot name, so a message never sits on disk as plain text and a value copied to another slot does not
 * open. JavaScript holds only the sealed text. Where there is no native sealer (Android until the core is built there,
 * and Jest unless a test installs one) the store is `available: false`: reads find nothing, writes are dropped, and the
 * app says nothing is kept rather than keeping it in the clear.
 */

import AsyncStorage from "@react-native-async-storage/async-storage";

import { native } from "../../modules/cua-core/src";

const PREFIX = "cua.sealed.v1:";

export interface Sealer {
  seal(plaintext: string, aad: string): string;
  open(sealed: string, aad: string): string;
  reset?(): void;
}

export interface KeyValue {
  getItem(key: string): Promise<string | null>;
  setItem(key: string, value: string): Promise<void>;
  removeItem(key: string): Promise<void>;
  getAllKeys(): Promise<readonly string[]>;
}

export interface SealedStore {
  /** Values are really kept (a sealer is linked). */
  readonly available: boolean;
  /** `close` was called: the account this store was for has left. */
  readonly closed: boolean;
  /** The value, or null when there is none (or it can never be opened again). Rejects when it cannot be read right now. */
  get(slot: string): Promise<string | null>;
  set(slot: string, value: string): Promise<void>;
  remove(slot: string): Promise<void>;
  /** Everything this store wrote, and the key: sign-out. */
  clear(): Promise<void>;
  /**
   * The account this store was for is leaving: from here on nothing is read or written through it, whatever is still in
   * flight. `clear` still works. The next account gets a store of its own.
   */
  close(): void;
}

/** The waits between tries at a value that cannot be read right now: the first, and the longest. */
const READ_AGAIN_MS = 250;
const READ_AGAIN_MAX_MS = 4_000;

/** `get`, asked a few times while the Keychain does not give the key. Rejects when it still does not. */
export async function readPatiently(store: SealedStore, slot: string): Promise<string | null> {
  for (let wait = READ_AGAIN_MS; ; wait *= 2) {
    try {
      return await store.get(slot);
    } catch (e) {
      if (wait > READ_AGAIN_MAX_MS) throw e;
      await new Promise<void>((r) => setTimeout(r, wait));
    }
  }
}

/** Whether the store key works now. When it does and a value still does not open, that value is lost for good. */
function keyWorks(sealer: Sealer): boolean {
  try {
    return sealer.open(sealer.seal("ok", "probe"), "probe") === "ok";
  } catch {
    return false;
  }
}

/** The native sealer, or null where it is not linked. */
export function nativeSealer(): Sealer | null {
  if (!native?.available || typeof native.storeSeal !== "function" || typeof native.storeOpen !== "function") return null;
  return { seal: (p, a) => native!.storeSeal!(p, a), open: (s, a) => native!.storeOpen!(s, a), reset: () => native!.storeReset?.() };
}

export function createSealedStore(opts: { sealer?: Sealer | null; storage?: KeyValue; namespace?: string } = {}): SealedStore {
  const sealer = opts.sealer === undefined ? nativeSealer() : opts.sealer;
  const kv: KeyValue = opts.storage ?? (AsyncStorage as unknown as KeyValue);
  const ns = `${PREFIX}${opts.namespace ?? "live"}:`;
  let closed = false;
  const writing = new Set<Promise<void>>();
  return {
    available: sealer !== null,
    get closed() {
      return closed;
    },
    async get(slot) {
      if (!sealer || closed) return null;
      const sealed = await kv.getItem(ns + slot);
      if (!sealed || closed) return null;
      try {
        return sealer.open(sealed, slot);
      } catch (e) {
        // The Keychain does not give the key right now: the value is kept and the reader hears about it.
        if (!keyWorks(sealer)) throw e;
        // A value that does not open (another key, a changed file) is gone, not an error for the person.
        await kv.removeItem(ns + slot).catch(() => {});
        return null;
      }
    },
    async set(slot, value) {
      if (!sealer || closed) return;
      const write = (async () => {
        try {
          await kv.setItem(ns + slot, sealer.seal(value, slot));
        } catch {
          /* a full disk or a locked keychain: the app carries on without a saved copy */
        }
      })();
      writing.add(write);
      await write;
      writing.delete(write);
    },
    async remove(slot) {
      if (closed) return;
      await kv.removeItem(ns + slot).catch(() => {});
    },
    close() {
      closed = true;
    },
    async clear() {
      // A write that began before is finished first, so it cannot land after the wipe.
      await Promise.all(writing);
      try {
        const keys = (await kv.getAllKeys()).filter((k) => k.startsWith(PREFIX));
        await Promise.all(keys.map((k) => kv.removeItem(k)));
      } catch {
        /* nothing to clear */
      }
      try {
        sealer?.reset?.();
      } catch {
        /* the key is already gone */
      }
    },
  };
}
