// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Answers overtaken by what the person did next: a read asked for before a
// change, a sheet closed and opened for something else, another team, another
// account. None of them may undo, close or fill in what is there now.

import { act, cleanup, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { resetConnectState, useConnectors } from "../../hooks/use-connectors";
import { resetAccountStorage, setStorageAccount } from "../../lib/account-storage";
import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import { createChildrenStore } from "../children";
import type { PairingCode } from "../contracts/devices";
import type { SpaceNetwork } from "../contracts/network";
import { unavailableCore, type CoreClient } from "../core";
import { useDriver } from "../driver";
import { BridgeProvider, useConnectCloud, useNewSpaceWizard, useSpacesDefault } from "../index";
import { createNetworkStore } from "../network";
import { resetNewSpaceSession } from "../new-space";
import { usePairingCode } from "../pairing";
import { createSettingsFeature, type AboutData, type DevicesData, type ExperimentsData } from "../settings-feature";
import { TeleportStore } from "../teleport";
import { testCore, until, wasmBuilt } from "./testCore";

function deferred<T = unknown>() {
  let resolve!: (v: T) => void;
  let reject!: (e: Error) => void;
  const promise = new Promise<T>((a, b) => ((resolve = a), (reject = b)));
  return { promise, resolve, reject };
}
type Asked = ReturnType<typeof deferred>[];
/** An operation the test answers, call by call. */
const asks = (list: Asked) => () => {
  const d = deferred();
  list.push(d);
  return d.promise;
};

type Override = Record<string, (args: never) => unknown>;

/** The demo host with some operations answered by the test, and no events of its own. */
function host(override: Override): DataAdapter {
  const demo = createDemoAdapter({ latencyMs: 0, stepMs: 2, signedIn: true, onboarded: true });
  return Object.assign(Object.create(demo) as DataAdapter, {
    subscribe: () => () => {},
    call: (async (op: string, args: never) => (override[op] ? override[op](args) : demo.call(op as never, args))) as DataAdapter["call"],
  });
}

const noCore = () => unavailableCore("test: no core");
const flush = async () => {
  for (let i = 0; i < 60; i++) await Promise.resolve();
};
const wrap =
  (adapter: DataAdapter, c: CoreClient = noCore()) =>
  ({ children }: { children?: ReactNode }) => (
    <BridgeProvider adapter={adapter} core={c} storeOptions={{ tickMs: 60_000 }}>
      {children}
    </BridgeProvider>
  );

beforeEach(() => {
  localStorage.clear();
  resetAccountStorage();
  resetNewSpaceSession();
  resetConnectState();
});
afterEach(() => {
  cleanup();
  resetAccountStorage();
  vi.useRealTimers();
});

describe("a Space's settings changed while a read of them is on its way", () => {
  const wire = (preset: string, more: object = {}) => ({ preset, enforcement: "enforced", clipboard: "viewing", volume: "own", noticePending: false, ...more });

  it("shows the network that was saved, not the one from before", async () => {
    const reads: Asked = [];
    const store = createNetworkStore(host({ "network.get": asks(reads), "network.log": () => [], "network.set": () => null }), () => 100_000);
    store.get("s");
    store.set("s", { preset: "none", allow: [], deny: [] } as unknown as SpaceNetwork);
    await flush();
    reads[0]!.resolve(wire("internet"));
    await flush();
    expect(reads).toHaveLength(2);
    expect(store.get("s")?.network.preset).not.toBe("internet");
    reads[1]!.resolve(wire("none"));
    await flush();
    expect(store.get("s")?.network.preset).toBe("none");
  });

  it("does not bring back a network notice that was acknowledged", async () => {
    const reads: Asked = [];
    let now = 100_000;
    const store = createNetworkStore(host({ "network.get": asks(reads), "network.log": () => [], "network.ackNotice": () => null }), () => now);
    store.get("s");
    await flush();
    reads[0]!.resolve(wire("internet", { noticePending: true }));
    await flush();
    now += 60_000;
    store.get("s");
    await flush();
    store.ackNotice!("s");
    await flush();
    reads[1]!.resolve(wire("internet", { noticePending: true }));
    await flush();
    expect(store.get("s")?.noticePending).toBe(false);
  });

  it("shows Child Spaces as they were switched", async () => {
    const reads: Asked = [];
    const store = createChildrenStore(host({ "spaces.tree": asks(reads), "children.set": () => null }), () => 100_000);
    const node = (children: boolean) => [{ id: "s", parent: null, depth: 0, children }];
    store.node("s");
    store.setChildrenOn("s", true);
    await flush();
    reads[0]!.resolve(node(false));
    await flush();
    expect(reads).toHaveLength(2);
    reads[1]!.resolve(node(true));
    await flush();
    expect(store.node("s")?.childrenOn).toBe(true);
  });

  it("shows a kept service as it was left", async () => {
    const reads: Asked = [];
    const store = createChildrenStore(host({ "services.list": asks(reads), "services.control": () => null }), () => 100_000);
    const service = (state: string) => [{ name: "web", command: "serve", state, restarts: 0 }];
    store.services("s");
    store.controlService("s", "web", "stop");
    await flush();
    reads[0]!.resolve(service("running"));
    await flush();
    expect(reads).toHaveLength(2);
    reads[1]!.resolve(service("stopped"));
    await flush();
    expect(store.services("s").map((x) => x.state)).toEqual(["stopped"]);
  });
});

describe("Cua Driver changed while its status is being read", () => {
  it("says it is paused once Pause has answered", async () => {
    const reads: Asked = [];
    const adapter = host({ "driver.status": asks(reads), "driver.config": () => ({}), "driver.pause": () => null });
    const { result } = renderHook(() => useDriver(), { wrapper: wrap(adapter) });
    await act(flush);
    let done = false;
    await act(async () => {
      void result.current.pause(true).then(() => (done = true));
      await flush();
    });
    await act(async () => {
      reads[0]!.resolve({ paused: false });
      await flush();
    });
    expect(done).toBe(false);
    expect(reads).toHaveLength(2);
    await act(async () => {
      reads[1]!.resolve({ paused: true });
      await flush();
    });
    expect(done).toBe(true);
    expect(result.current.status).toMatchObject({ paused: true });
  });

  it("keeps a setting that was saved after the settings were asked for", async () => {
    const reads: Asked = [];
    const adapter = host({
      "driver.status": () => ({ paused: false }),
      "driver.config": asks(reads),
      "driver.setConfig": () => ({ cursor: { float: "off" } }),
    });
    const { result } = renderHook(() => useDriver(), { wrapper: wrap(adapter) });
    await act(flush);
    await act(async () => {
      await result.current.setConfig({ "cursor.float": "off" });
      reads[0]!.resolve({ cursor: { float: "on" } });
      await flush();
    });
    expect(result.current.config).toEqual({ cursor: { float: "off" } });
  });
});

describe("a pairing code and the team it is for", () => {
  it("made for one team is replaced when the sheet opens on another", async () => {
    const made: unknown[] = [];
    const adapter = host({
      "devices.createPairingCode": (a: { team: string | null }) => {
        made.push(a.team);
        return { id: `pc_${made.length}`, code: `CODE-${made.length}`, state: "active", expiresAt: Date.now() / 1000 + 1_800 } as unknown as PairingCode;
      },
      "devices.pairingCodes": () => [],
    } as unknown as Override);
    const { result, rerender } = renderHook((p: { open: boolean; team: string | null }) => usePairingCode({ enabled: true, account: "ada", ...p }), {
      wrapper: wrap(adapter),
      initialProps: { open: true, team: "design" as string | null },
    });
    await act(flush);
    expect(made).toEqual(["design"]);
    rerender({ open: false, team: "design" });
    rerender({ open: false, team: "ops" });
    rerender({ open: true, team: "ops" });
    await act(flush);
    expect(made).toEqual(["design", "ops"]);
    expect(result.current).toMatchObject({ phase: "ready", code: { code: "CODE-2" } });
    // The same team again: the code stays.
    rerender({ open: false, team: "ops" });
    rerender({ open: true, team: "ops" });
    await act(flush);
    expect(made).toHaveLength(2);
  });
});

describe("the default Space of the account before", () => {
  const settings = (id: string) => ({ defaultSpace: id, fallback: [`${id}-2`], fallbackOn: true, updatedAt: 1 });

  it("is not the next account's, even when its own can't be read", async () => {
    setStorageAccount("ada");
    let fails = false;
    const adapter = host({
      "spaces.settings": () => (fails ? Promise.reject(new Error("offline")) : settings("relay:adas-mac")),
      "spaces.resolveDefault": () => null,
    });
    const { result } = renderHook(() => useSpacesDefault(), { wrapper: wrap(adapter) });
    await act(flush);
    expect(result.current.settings?.defaultSpace).toBe("relay:adas-mac");
    fails = true;
    await act(async () => {
      setStorageAccount("bob");
      await flush();
    });
    expect(result.current.settings).toBeNull();
  });
});

describe("two choices in Settings, the first one refused late", () => {
  const feature = (override: Override, core: CoreClient = noCore()) => createSettingsFeature({ adapter: host(override), core } as never, Date.now);

  it("keeps the update channel chosen last", async () => {
    const sets: Asked = [];
    const first = { version: "1", channel: "stable", autoCheck: true, autoInstall: true, checking: false };
    const f = feature({ "about.get": () => first, "about.set": asks(sets) });
    f.ensure("about");
    await flush();
    const a = f.setAbout({ autoCheck: false }).catch(() => "refused");
    const b = f.setAbout({ channel: "beta" as never });
    await flush();
    sets[1]!.resolve({ ...first, channel: "beta" });
    await b;
    sets[0]!.reject(new Error("disk full"));
    expect(await a).toBe("refused");
    expect(f.get<AboutData>("about").data?.input).toMatchObject({ channel: "beta", autoCheck: true });
    f.dispose();
  });

  it.skipIf(!wasmBuilt)("keeps the experiment switched last", async () => {
    const sets: Asked = [];
    const f = feature({ "experiments.get": () => ({}), "experiments.set": asks(sets) }, await testCore());
    f.ensure("experiments");
    await flush();
    const rows = (f.get<ExperimentsData>("experiments").data!.page?.sections ?? []).flatMap((s) => s.rows).filter((r) => r.kind === "toggle");
    expect(rows.length).toBeGreaterThan(1);
    const flip = (i: number) => f.chooseExperiment(rows[i]!.id, rows[i]!.value === "on" ? "off" : "on");
    const a = flip(0).catch(() => "refused");
    const b = flip(1);
    await flush();
    const saved = { ...f.get<ExperimentsData>("experiments").data!.experiments };
    sets[1]!.resolve(saved);
    await b;
    sets[0]!.reject(new Error("disk full"));
    expect(await a).toBe("refused");
    expect(f.get<ExperimentsData>("experiments").data!.experiments).toEqual(saved);
    f.dispose();
  });
});

describe.skipIf(!wasmBuilt)("a device approval closed while the host answers", () => {
  async function devices(override: Override) {
    const f = createSettingsFeature({ adapter: host(override), core: await testCore(), signIn: async () => null } as never, Date.now);
    f.ensure("devices");
    await until(() => expect(f.get<DevicesData>("devices").data?.view?.approvals.length).toBeGreaterThan(0));
    const data = () => f.get<DevicesData>("devices").data!;
    return { f, data, id: data().view!.approvals[0]!.deviceId };
  }

  it("does not close, or fail, the one opened since", async () => {
    const approvals: Asked = [];
    const { f, data, id } = await devices({ "devices.approve": asks(approvals) });
    for (const end of ["resolve", "reject"] as const) {
      const going = f.addMachine(id).catch(() => "failed");
      await flush();
      f.closeApproval();
      f.openApproval(id);
      const open = data().approve!.state;
      if (end === "resolve") approvals.at(-1)!.resolve(null);
      else approvals.at(-1)!.reject(new Error("Touch ID was cancelled"));
      // The person who pressed Add still hears that it failed.
      expect(await going).toBe(end === "reject" ? "failed" : undefined);
      expect(data().approve?.state).toEqual(open);
      f.closeApproval();
    }
    f.dispose();
  });

  it("a registration left for a new one does not put its code in the new sheet", async () => {
    const enrolls: Asked = [];
    const { f, data } = await devices({ "devices.enroll": asks(enrolls), "devices.checkEnrolled": () => true });
    f.startEnroll();
    void f.chooseEnroll("approve");
    await flush();
    f.closeEnroll();
    f.startEnroll();
    void f.chooseEnroll("approve");
    await flush();
    expect(enrolls).toHaveLength(2);
    enrolls[0]!.reject(new Error("the first one timed out"));
    await flush();
    expect(data().enroll?.state.phase).toBe("registering");
    f.dispose();
  });
});

describe.skipIf(!wasmBuilt)("a browser's review left for another app", () => {
  async function plan(t: TeleportStore, app: string) {
    t.setQuery(app);
    await t.activate(
      t
        .getSession()!
        .grid.sections.flatMap((x) => x.tiles)
        .find((x) => x.id.toLowerCase().includes(app)),
    );
    t.send({ type: "move", move: "app_with_state" });
    t.send({ type: "sensitive", group: "sign_ins", value: true });
    await t.plan();
  }
  const open = async (t: TeleportStore) => {
    t.open({ id: "local:aurora", name: "Aurora" });
    await until(() => expect(t.getSession()!.state.step).toBe("pick"));
  };

  it("its sites do not fill in, or unlock, the review of the next one", async () => {
    const sites: Asked = [];
    const t = new TeleportStore(host({ "teleport.sites": asks(sites), "teleport.remembered": () => null }), await testCore());
    await open(t);
    void plan(t, "chrome");
    await until(() => expect(sites).toHaveLength(1));
    t.send({ type: "back" });
    void t.plan();
    await until(() => expect(sites).toHaveLength(2));
    sites[0]!.resolve({ domains: [{ domain: "from-before.example", cookies: 3 }], total: 3 });
    await flush();
    expect(JSON.stringify(t.getSession()!.state.choice)).not.toContain("from-before.example");
    expect(t.getSession()!.readingSites).toBe(true);
    expect(t.getSession()!.frame.review!.canConfirm).toBe(false);
  });

  it("an earlier profile's check does not choose that profile again", async () => {
    localStorage.setItem("cua.demo.teleportSetup", "profiles");
    const demo = createDemoAdapter({ latencyMs: 0 });
    const checks: { profile: string | null; d: ReturnType<typeof deferred> }[] = [];
    const t = new TeleportStore(
      host({
        "teleport.readiness": (a: { providerId: string; profile: string | null }) => {
          if (!a.profile) return demo.call("teleport.readiness", a as never);
          const d = deferred();
          checks.push({ profile: a.profile, d });
          return d.promise.then(() => demo.call("teleport.readiness", a as never));
        },
      } as unknown as Override),
      await testCore(),
    );
    await open(t);
    await plan(t, "chrome");
    await until(() => expect(t.getSession()!.setup?.open).toBe(true));
    void t.chooseProfile("Profile 1");
    void t.chooseProfile("Profile 2");
    await flush();
    expect(checks.map((c) => c.profile)).toEqual(["Profile 1", "Profile 2"]);
    checks[1]!.d.resolve(null);
    await until(() => expect(t.getSession()!.setup!.checking).toBe(false));
    checks[0]!.d.resolve(null);
    await new Promise((r) => setTimeout(r, 10));
    expect(t.getSession()!.setup!.profile).toBe("Profile 2");
  });

  it("the profile chosen for one browser is not sent with another app", async () => {
    localStorage.setItem("cua.demo.teleportSetup", "profiles");
    const runs: { consent: { profile?: string } }[] = [];
    const demo = createDemoAdapter({ latencyMs: 0, stepMs: 2 });
    const t = new TeleportStore(
      host({
        "teleport.run": (a: { consent: { profile?: string } }) => {
          runs.push(a);
          return demo.call("teleport.run", a as never);
        },
      } as unknown as Override),
      await testCore(),
    );
    await open(t);
    await plan(t, "chrome");
    await until(() => expect(t.getSession()!.setup?.open).toBe(true));
    await t.chooseProfile("Profile 2");
    t.send({ type: "back" });
    t.send({ type: "back" });
    await plan(t, "slack");
    t.send({ type: "acknowledge", value: true });
    await until(() => expect(t.getSession()!.frame.review!.canConfirm).toBe(true));
    await t.confirm();
    expect(runs).toHaveLength(1);
    expect(runs[0]!.consent.profile).toBeUndefined();
  });
});

describe.skipIf(!wasmBuilt)("a New Space sheet closed while the host answers", () => {
  it("an address that answers late does not close, or fail, the one opened since", async () => {
    const adds: Asked = [];
    const { result } = renderHook(() => useNewSpaceWizard(), { wrapper: wrap(host({ "spaces.add": asks(adds) }), await testCore()) });
    await act(flush);
    for (const end of ["resolve", "reject"] as const) {
      act(() => result.current.showAddress());
      act(() => result.current.send({ type: "set-address", url: "studio.local:7400" }));
      act(() => void result.current.submitAddress());
      await act(flush);
      act(() => result.current.close());
      act(() => result.current.showAddress());
      act(() => result.current.send({ type: "set-address", url: "other.local:7400" }));
      act(() => void result.current.submitAddress());
      await act(async () => {
        const first = adds.at(-2) ?? adds[0]!;
        if (end === "resolve") first.resolve(null);
        else first.reject(new Error("studio.local refused"));
        await flush();
      });
      expect(result.current.open).toBe(true);
      expect(result.current.address.url).toBe("other.local:7400");
      expect(result.current.view?.address.error ?? "").not.toContain("studio.local");
      act(() => result.current.close());
    }
  });

  it("a cloud that answers late keeps its hands off the sheet and token of the next one", async () => {
    const connects: Asked = [];
    const opened: string[] = [];
    const adapter = host({
      "clouds.connect": asks(connects),
      "session.openExternal": (a: { url: string }) => void opened.push(a.url),
    } as unknown as Override);
    const { result } = renderHook(() => useConnectCloud(), { wrapper: wrap(adapter, await testCore()) });
    await act(() => new Promise((r) => setTimeout(r, 20)));
    const answers = [
      (d: Asked[number]) => d.resolve({ connected: true, status: "connected" }),
      (d: Asked[number]) => d.resolve({ connected: false, status: "needs-trust", next: { open: "https://aws.example/trust", paste: "" } }),
      (d: Asked[number]) => d.reject(new Error("AWS timed out")),
    ];
    for (const answer of answers) {
      act(() => result.current.show("aws"));
      await act(() => new Promise((r) => setTimeout(r, 10)));
      act(() => void result.current.send({ type: "press" }));
      await act(flush);
      act(() => result.current.close());
      act(() => result.current.show("hetzner"));
      act(() => result.current.setToken("typed-for-hetzner"));
      const before = result.current.view?.title;
      await act(async () => {
        answer(connects.at(-1)!);
        await new Promise((r) => setTimeout(r, 20));
      });
      expect(result.current.open).toBe(true);
      expect(result.current.view?.title).toBe(before);
      expect(result.current.token).toBe("typed-for-hetzner");
      expect(opened).toEqual([]);
      act(() => result.current.close());
    }
    expect(connects).toHaveLength(3);
  });
});

describe.skipIf(!wasmBuilt)("a provider's sheet closed while its key is saved", () => {
  it("does not close the sheet of the provider opened since", async () => {
    const saves: Asked = [];
    const { result } = renderHook(() => useConnectors(), { wrapper: wrap(host({ "agentKeys.set": asks(saves) }), await testCore()) });
    await act(() => new Promise((r) => setTimeout(r, 20)));
    act(() => result.current.openProvider("anthropic"));
    const way = result.current.sheet!.ways.find((w) => w.id === "key")!;
    act(() => void result.current.runWay(way, "sk-ant-test"));
    await act(flush);
    expect(saves).toHaveLength(1);
    act(() => result.current.closeProvider());
    act(() => result.current.openProvider("openai"));
    await act(async () => {
      saves[0]!.resolve(null);
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(result.current.sheet?.provider).toBe("openai");
  });
});
