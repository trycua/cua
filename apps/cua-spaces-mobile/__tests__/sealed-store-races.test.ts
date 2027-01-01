// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import type { Backend } from "../src/data/types";
import { OutboxDriver } from "../src/store/outbox";
import { isNetworkError } from "../src/store/network";
import { createSealedStore, type SealedStore } from "../src/store/sealed";
import { installFixtureCore, uninstallCore } from "./helpers/core";
import { fakeSealer, memoryKv, testStore } from "./helpers/store";

beforeAll(installFixtureCore);
afterAll(uninstallCore);
afterEach(() => jest.useRealTimers());

const settle = async () => {
  for (let i = 0; i < 80; i++) await Promise.resolve();
};
/** The real sealer behind a Keychain that can be locked. */
function lockable() {
  const s = { locked: false };
  const check = () => {
    if (s.locked) throw new Error("undefined reason");
  };
  return {
    state: s,
    sealer: {
      seal: (p: string, a: string) => (check(), fakeSealer.seal(p, a)),
      open: (v: string, a: string) => (check(), fakeSealer.open(v, a)),
      reset: () => {},
    },
  };
}

describe("the sealed store", () => {
  it("keeps what it cannot open while the Keychain is locked, and reads it once it is not", async () => {
    const kv = memoryKv();
    const { state, sealer } = lockable();
    const store = createSealedStore({ sealer, storage: kv, namespace: "test" });
    await store.set("outbox", "unsent");
    state.locked = true;
    await store.get("outbox").catch(() => {});
    expect(kv.data.size).toBe(1);
    state.locked = false;
    expect(await store.get("outbox")).toBe("unsent");
  });

  it("still drops a value that will never open", async () => {
    const kv = memoryKv();
    const store = testStore(kv);
    kv.data.set("cua.sealed.v1:test:outbox", "v1.broken");
    expect(await store.get("outbox")).toBeNull();
    expect(kv.data.size).toBe(0);
  });

  it("a write that began before signing out does not land after the wipe", async () => {
    const kv = memoryKv();
    let land!: () => void;
    const slow = {
      ...kv,
      setItem: (k: string, v: string) => new Promise<void>((r) => (land = () => void kv.setItem(k, v).then(r))),
    };
    const store = testStore(slow);
    const writing = store.set("thread", "private words");
    await settle();
    const clearing = store.clear();
    await settle();
    land();
    await Promise.all([writing, clearing]);
    expect([...kv.data.keys()]).toEqual([]);
  });

  it("keeps nothing that is written after it closed", async () => {
    const kv = memoryKv();
    const store = testStore(kv);
    store.close();
    await store.set("thread", "private words");
    expect(kv.data.size).toBe(0);
  });
});

const backendWith = (post: jest.Mock) => ({ kind: "demo", capabilities: { sample: true, why: {} }, post }) as unknown as Backend;
const driver = (store: SealedStore, post: jest.Mock) =>
  new OutboxDriver({ store, backend: () => backendWith(post), me: () => "acct:you", now: () => 1_000_000, newId: () => "m1" });

describe("the outbox and what is on disk", () => {
  it("posts only after the claim is saved, so a quit in between is looked up and never sent twice", async () => {
    const kv = memoryKv();
    const landing: (() => void)[] = [];
    const slow = { ...kv, setItem: (k: string, v: string) => new Promise<void>((r) => landing.push(() => void kv.setItem(k, v).then(r))) };
    const post = jest.fn(async () => null);
    const d = driver(testStore(slow), post);
    await d.ready;
    const { done } = await d.send({ space: "relay:a", text: "hello" });
    await settle();
    expect(post).not.toHaveBeenCalled();
    for (let i = 0; i < 6; i++) {
      landing.shift()?.();
      await settle();
    }
    await done;
    expect(post).toHaveBeenCalledTimes(1);
  });

  it("sends nothing more once its account signed out", async () => {
    const kv = memoryKv();
    const landing: (() => void)[] = [];
    const slow = { ...kv, setItem: (k: string, v: string) => new Promise<void>((r) => landing.push(() => void kv.setItem(k, v).then(r))) };
    const post = jest.fn(async () => null);
    const d = driver(testStore(slow), post);
    await d.ready;
    const { done } = await d.send({ space: "relay:a", text: "hello" });
    d.close();
    for (let i = 0; i < 6; i++) {
      landing.shift()?.();
      await settle();
    }
    await expect(done).rejects.toThrow("Signed out.");
    await expect((await d.send({ space: "relay:a", text: "later" })).done).rejects.toThrow("Signed out.");
    expect(post).not.toHaveBeenCalled();
  });

  it("does not write over a saved outbox it could not read", async () => {
    jest.useFakeTimers();
    const kv = memoryKv();
    const { state, sealer } = lockable();
    const store = createSealedStore({ sealer, storage: kv, namespace: "test" });
    await store.set("outbox", JSON.stringify({ unsent: "work" }));
    const before = [...kv.data.values()];
    state.locked = true;
    const d = driver(store, jest.fn());
    await jest.advanceTimersByTimeAsync(20_000);
    await d.ready;
    state.locked = false;
    await d.send({ space: "relay:a", text: "hello" });
    await jest.advanceTimersByTimeAsync(10);
    expect([...kv.data.values()]).toEqual(before);
  });
});

it("knows the phone's own words for no connection", () => {
  for (const m of ["Could not connect to the server.", "A server with the specified hostname could not be found."])
    expect(isNetworkError(new Error(m))).toBe(true);
});
