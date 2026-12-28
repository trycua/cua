// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What the app holds for an account when the account changes (signed out, or
// another one signed in) while the relay is still answering for the last one,
// and the list poll and reconnect outliving a failure. No native layer here.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AppModel } from "../src/model/app-model";
import { DevicesModel } from "../src/model/devices";
import type { Native } from "../src/native/load";
import type { DevicesLike, DevicesSnapshot } from "../src/native/generated/index";

const native = {
  appDevicesInput: (snapshot: DevicesSnapshot, pendingCode?: string) => ({ ...snapshot, pendingCode }),
  appDevicesView: () => ({ enrolled: false, approvals: [], thisDevice: { kind: 0 } }),
  appDevicesCleanName: (name: string) => name.trim(),
  AppSignInPhase: {
    Idle: class {
      tag = "Idle";
    },
  },
} as unknown as Native;

const snapshot = (owner: string) =>
  ({ devices: [], audit: [], machineNames: new Map(), machines: [{ id: `${owner}-mac`, online: true }] }) as unknown as DevicesSnapshot;

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: Error) => void;
  const promise = new Promise<T>((a, b) => ((resolve = a), (reject = b)));
  return { promise, resolve, reject };
}

/** A relay whose `snapshot` answers when the test says. */
function relay() {
  const reads: ReturnType<typeof deferred<DevicesSnapshot>>[] = [];
  const enrolls: ReturnType<typeof deferred<{ enrolled: boolean; code?: string }>>[] = [];
  const like = {
    snapshot: () => {
      const d = deferred<DevicesSnapshot>();
      reads.push(d);
      return d.promise;
    },
    enroll: () => {
      const d = deferred<{ enrolled: boolean; code?: string }>();
      enrolls.push(d);
      return d.promise;
    },
    rename: async () => {},
  } as unknown as DevicesLike;
  return { like, reads, enrolls };
}

const flush = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

/** An AppModel with only the account's parts, signed in as Ada. */
function appModel(devices: DevicesModel, signOut: () => Promise<void> = async () => {}) {
  const model = Object.create(AppModel.prototype) as AppModel;
  const host = { identity: "ada" as string | null, reconcileAccount: async () => {} };
  Object.assign(model, {
    native,
    devices,
    host,
    teams: { reset: vi.fn() },
    identity: "ada",
    account: { signOut, identity: () => "ada" },
    listeners: new Set(),
    observeChecklist: () => {},
  });
  devices.signedIn = true;
  return { model, host };
}

describe("the devices of an account that is no longer signed in", () => {
  it("drops an answer for the last account, and reads the new one's", async () => {
    const r = relay();
    const devices = new DevicesModel(native, () => r.like);
    const { model } = appModel(devices);
    const first = devices.refresh();
    // Ada's read is on its way; Bob signs in.
    const signedIn = (model as unknown as { signedIn(who: string): Promise<void> }).signedIn("bob");
    await flush();
    r.reads[0]!.resolve(snapshot("ada"));
    await first;
    expect(devices.relayOnline).toEqual({});
    expect(r.reads).toHaveLength(2);
    r.reads[1]!.resolve(snapshot("bob"));
    await signedIn;
    expect(devices.relayOnline).toEqual({ "bob-mac": true });
  });

  it("shows nothing of the account after a sign-out, even when its read answers later", async () => {
    const r = relay();
    const devices = new DevicesModel(native, () => r.like);
    const { model } = appModel(devices);
    devices.pendingCode = "K7QX-M2RP";
    const reading = devices.refresh();
    const enrolling = devices.enroll();
    const out = model.signOut();
    await flush();
    r.reads[0]!.resolve(snapshot("ada"));
    r.enrolls[0]!.resolve({ enrolled: false, code: "AAAA-BBBB" });
    await Promise.all([reading, enrolling, out]);
    expect(devices.snapshot).toBeNull();
    expect(devices.pendingCode).toBeNull();
  });

  it("reads again after a rename when a read from before it is on its way", async () => {
    const r = relay();
    const devices = new DevicesModel(native, () => r.like);
    devices.signedIn = true;
    void devices.refresh();
    const renamed = devices.rename("dev_1", "Studio");
    await flush();
    r.reads[0]!.resolve(snapshot("before"));
    await flush();
    expect(r.reads).toHaveLength(2);
    r.reads[1]!.resolve(snapshot("after"));
    await renamed;
    expect(devices.relayOnline).toEqual({ "after-mac": true });
  });
});

describe("a sign-out that fails", () => {
  it("says so and stays signed in: the session is still stored", async () => {
    const devices = new DevicesModel(native, () => null);
    const { model, host } = appModel(devices, async () => {
      throw new Error("the keychain is locked");
    });
    await expect(model.signOut()).rejects.toThrow("the keychain is locked");
    expect(model.identity).toBe("ada");
    expect(host.identity).toBe("ada");
    expect(devices.signedIn).toBe(true);
  });
});

describe("the list poll and the reconnect", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, "log").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("can reconnect again after a reconnect that threw", async () => {
    const model = Object.create(AppModel.prototype) as AppModel;
    let tries = 0;
    Object.assign(model, {
      reconnects: 0,
      reconnecting: false,
      refresh: async () => {},
      reconnect: async () => {
        if (++tries === 1) throw new Error("spawn EPERM");
        return true;
      },
    });
    await model.reconnectNow("test").catch(() => {});
    await model.reconnectNow("test");
    expect(tries).toBe(2);
  });

  it("keeps polling after a round that threw", async () => {
    const model = Object.create(AppModel.prototype) as AppModel;
    let rounds = 0;
    Object.assign(model, {
      refresh: async () => {
        rounds += 1;
      },
      checkListHealth: async () => {
        if (rounds === 1) throw new Error("spawn EPERM");
      },
    });
    // On the unfixed code the round's rejection has no handler: kept from failing the run, the count says it.
    const unhandled = () => {};
    process.on("unhandledRejection", unhandled);
    const stop = model.startListPoll(1_000);
    await vi.advanceTimersByTimeAsync(3_500);
    stop();
    await vi.advanceTimersByTimeAsync(1_000);
    process.off("unhandledRejection", unhandled);
    expect(rounds).toBe(4);
  });
});
