// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What the app holds for an account when the account changes (signed out, or
// another one signed in) while the relay is still answering for the last one,
// and the list poll and reconnect outliving a failure. No native layer here.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AppModel } from "../src/model/app-model";
import { DevicesModel } from "../src/model/devices";
import { HostModel } from "../src/model/host";
import { SignInRuns } from "../src/model/sign-in";
import { FixtureHost } from "./host-fixtures";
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
    signIns: new SignInRuns(() => null, {} as never),
    signIn: { tag: "Idle" },
    listeners: new Set(),
    observeChecklist: () => {},
    registrySpaces: [],
    rowsReads: 0,
    refresh: async () => {},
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

describe("the Spaces of an account that is no longer signed in", () => {
  const list = (...ids: string[]) => ({
    rows: ids.map((id) => ({ id, provider: id.split(":")[0] })),
    incomplete: false,
    reaching: 0,
    stale: false,
    notice: "",
  });

  it("go at the sign-out, and a read from before it does not bring them back", async () => {
    const { model } = sharingApp();
    const reads: ReturnType<typeof deferred<ReturnType<typeof list>>>[] = [];
    Object.assign(model, {
      native: Object.assign(Object.create(core as object), { appRowsToSpaces: (rows: unknown) => rows, appCreatesSettle: (c: unknown) => c }),
      backend: {
        loggedIn: async () => false,
        listRead: () => {
          const d = deferred<ReturnType<typeof list>>();
          reads.push(d);
          return d.promise;
        },
      },
      selectedSpaceId: "local:dev",
      checklistReadAgents: true,
      hosts: [{ id: "studio" }],
    });
    model.thumbnails.warm = async () => {};
    model.thumbnails.retain = () => {};
    Object.defineProperty(model, "streamableSpaceIds", { value: [] });
    Object.defineProperty(model, "spaces", { value: [] });
    const ids = () => model.registrySpaces.map((s) => s.id);

    const first = model.refresh();
    reads[0]!.resolve(list("local:dev", "relay:studio"));
    await first;
    expect(ids()).toEqual(["local:dev", "relay:studio"]);
    const poll = model.refresh();
    await model.signOut();
    // Before any read answers; what runs here stays.
    expect(ids()).toEqual(["local:dev"]);
    expect(model.hosts).toEqual([]);
    // Read again for nobody signed in, not joined to the poll's read.
    expect(reads).toHaveLength(3);
    reads[1]!.resolve(list("local:dev", "relay:studio"));
    await poll;
    expect(ids()).toEqual(["local:dev"]);
    reads[2]!.resolve(list("local:dev"));
    await flush();
    expect(ids()).toEqual(["local:dev"]);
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

const phase = (tag: string) =>
  class {
    tag = tag;
  };

/** The app core's answers the account needs; every other call answers nothing. */
const core = new Proxy(
  {
    ...native,
    AppSignInPhase: { Idle: phase("Idle"), Starting: phase("Starting"), Waiting: phase("Waiting") },
    AppHostAccountStep: { None: 0, Pause: 1, Resume: 2 },
    AppHostActionId: { ResumeSharing: 0 },
    appSettingsLoad: () => ({ dismissedAccess: [], experiments: [] }),
    appThumbnailPolicy: () => ({ openIntervalMs: 1n, backgroundIntervalMs: 1n, maxDimension: 1 }),
    appHostState: (status: object) => ({ ...status }),
    appHostAccountKey: (who: { display?: string }) => who.display ?? "",
    appHostAccountStep: (state: { mode?: string; pausedSignedOut?: boolean }, who?: object) =>
      state.mode !== "relay" ? 0 : who ? (state.pausedSignedOut ? 2 : 0) : state.pausedSignedOut ? 0 : 1,
  } as Record<string, unknown>,
  {
    get: (known, key: string) => (key in known ? known[key] : Object.assign(function () {}, { Category: class {}, All: 0, Macos: 0 })),
  },
) as unknown as Native;

/** The app signed in as Ada, sharing this machine over the relay. Each browser sign-in ends when the test says. */
function sharingApp() {
  const browser: ReturnType<typeof deferred<string>>[] = [];
  const account = {
    stored: "ada" as string | null,
    identity: () => account.stored,
    profile: () => null,
    beginSignIn: async () => {
      const done = deferred<string>();
      browser.push(done);
      // The SDK stores the session before the wait returns.
      return { userCode: null, url: "http://127.0.0.1:5000", wait: async () => (account.stored = await done.promise) };
    },
    signOut: async () => void (account.stored = null),
    accessToken: async () => account.stored,
  };
  const machine = new FixtureHost();
  machine.owner = "ada";
  Object.assign(machine.current, { configured: true, mode: "relay", sharing: true });
  const host = new HostModel(core, machine.like);
  host.accountToken = async () => account.stored;
  const devices = new DevicesModel(core, () => null);
  const model = new AppModel({
    native: core,
    account,
    host,
    devices,
    backend: { loggedIn: async () => false, listRead: () => new Promise(() => {}) },
    startup: {},
    cloud: {},
    telemetry: null,
    settingsPath: "",
    servicesIn: () => true,
    cpus: 4,
  } as unknown as ConstructorParameters<typeof AppModel>[0]);
  model.observeChecklist = () => {};
  model.recompose = () => {};
  return { model, account, machine, host, browser };
}

describe("signing out while something else is on its way", () => {
  it("stays signed out when a sign-in left open in the browser finishes afterwards", async () => {
    const { model, account, machine, browser } = sharingApp();
    // Another account's sign-in is open in the browser.
    const late = model.beginSignIn();
    await flush();
    await model.signOut();
    expect(model.signInPhase()).toBe("Idle");
    browser[0]!.resolve("bob");
    await late;
    await flush();
    expect(model.identity).toBeNull();
    // Not in the credential store either: the next launch would sign in with it.
    expect(account.stored).toBeNull();
    expect(machine.current.sharing).toBe(false);
  });

  it("signs in again with a sign-in started after it", async () => {
    const { model, account, browser } = sharingApp();
    await model.signOut();
    const again = model.beginSignIn();
    await flush();
    browser[0]!.resolve("ada");
    await again;
    expect([model.identity, account.stored]).toEqual(["ada", "ada"]);
  });

  it("stops sharing over the relay when a check of the account was already running", async () => {
    const { model, account, machine, host } = sharingApp();
    // The app's regular check read the token of the account still signed in, and waits for the network.
    const reading = deferred<void>();
    let reads = 0;
    host.accountToken = async () => {
      const token = account.stored;
      if (++reads === 1) await reading.promise;
      return token;
    };
    const check = host.reconcileAccount(120_000);
    await flush();
    const out = model.signOut();
    await flush();
    reading.resolve();
    await Promise.all([check, out]);
    expect(machine.calls).toContain("pause");
    expect(machine.current.sharing).toBe(false);
  });
});

describe("a session that changed outside the app", () => {
  /** The sign-in every process on this machine shares changes under the app; its regular check of the account follows. */
  const regularCheck = async (host: HostModel) => {
    await host.reconcileAccount(120_000);
    await flush();
  };

  it("signs the app out when the session expired or `cua auth logout` ended it", async () => {
    const { model, account, machine, host } = sharingApp();
    const changes: string[] = [];
    model.subscribe((change) => changes.push(change));
    model.registrySpaces = [
      { id: "local:dev", provider: "local" },
      { id: "relay:studio", provider: "relay" },
    ] as never;
    account.stored = null;
    await regularCheck(host);
    expect([model.identity, host.identity, model.devices.signedIn]).toEqual([null, null, false]);
    expect(model.registrySpaces.map((s) => s.id)).toEqual(["local:dev"]);
    // The page offers Sign in.
    expect(changes).toContain("session");
    expect(machine.calls).toContain("pause");
  });

  it("shows the account `cua auth login` signed in, with nothing of the last one's", async () => {
    const { model, account, host } = sharingApp();
    model.registrySpaces = [{ id: "relay:studio", provider: "relay" }] as never;
    model.hosts = [{ id: "studio" }] as never;
    account.stored = "bob";
    await regularCheck(host);
    expect([model.identity, host.identity]).toEqual(["bob", "bob"]);
    expect(model.registrySpaces).toEqual([]);
    expect(model.hosts).toEqual([]);
  });

  it("signs the app in when it was signed out", async () => {
    const { model, account, host } = sharingApp();
    await model.signOut();
    account.stored = "ada";
    await host.reconcileAccount();
    expect([model.identity, model.devices.signedIn]).toEqual(["ada", true]);
  });

  it("keeps the account while it can't tell: offline, or a credential store that can't be read", async () => {
    const { model, account, host } = sharingApp();
    host.accountToken = async () => {
      throw new Error("offline");
    };
    account.stored = null;
    await regularCheck(host);
    expect(model.identity).toBe("ada");
    // The token is there, the stored identity is not readable now.
    host.accountToken = async () => "token";
    await regularCheck(host);
    expect(model.identity).toBe("ada");
  });

  it("leaves a sign-in in progress to finish on its own", async () => {
    const { model, account, host, browser } = sharingApp();
    const signingIn = model.beginSignIn();
    await flush();
    account.stored = null;
    await regularCheck(host);
    expect([model.signInPhase(), model.identity]).toEqual(["Waiting", "ada"]);
    browser[0]!.resolve("bob");
    await signingIn;
    expect([model.signInPhase(), model.identity]).toEqual(["Idle", "bob"]);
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
