// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The page reads the Spaces, Settings and Machines again only when the bridge
// says they changed: every answer's own fields count as a change, not just
// the rows. No native layer here.
import { afterEach, describe, expect, it } from "vitest";
import { createBridge, type Bridge } from "../src/bridge/index";
import type { BridgeEvent } from "../src/bridge/host";
import type { AppModel, ModelChange } from "../src/model/app-model";

/** The parts of an AppModel its events are told from, as plain values the test changes. */
function app() {
  const listeners = new Set<(c: ModelChange) => void>();
  const devices = {
    snapshot: { machines: [] as unknown[], devices: [] as unknown[] },
    view: { rows: [] },
    relayOnline: {} as Record<string, boolean>,
    deviceStates: {} as Record<string, string>,
    devices: () => null,
  };
  const teams = { state: { tag: "Loading" } as unknown, input: () => ({ accountAppUrl: "", state: teams.state }) };
  const model = {
    native: {
      AppUpdateChannel: { Stable: "stable", Nightly: "nightly" },
      appUpdatesInitial: () => ({}),
    },
    startup: { subscribe: () => () => {} },
    subscribe: (l: (c: ModelChange) => void) => {
      listeners.add(l);
      return () => listeners.delete(l);
    },
    changed: (c: ModelChange) => listeners.forEach((l) => l(c)),
    spaces: [],
    selectedSpaceId: null,
    loaded: true,
    creates: { deleting: [] },
    rosterError: null,
    daemonNotice: null,
    listIncomplete: true,
    listReaching: 2,
    listStale: true,
    creatingElsewhere: [] as unknown[],
    settings: { updateChannel: "stable" },
    lumeSource: null,
    linuxSource: null,
    runtimes: { kinds: undefined } as unknown,
    runtimesInput: () => model.runtimes,
    teams,
    host: { state: null },
    devices,
    relayHostnames: {} as Record<string, string>,
    machineHealth: new Map<string, unknown>(),
    agents: { persistent: { input: {} }, coding: { rows: [], pending: [] }, keys: {} },
    keyvault: { overview: {}, busy: false, dismissed: [] },
    checklist: { stored: {} },
    identity: null,
    cloudConfigured: false,
    signIn: null,
    signInUrl: null,
    chrome: {},
  };
  return model;
}

const settle = () => new Promise((r) => setTimeout(r, 5));

describe("what tells the page to read again", () => {
  let bridge: Bridge | undefined;
  afterEach(() => bridge?.stop());

  /** The events that go out when `change` is made and the model says `kind` changed, twice. */
  async function told(kind: ModelChange, change: (m: ReturnType<typeof app>) => void): Promise<string[]> {
    const model = app();
    bridge = createBridge({
      model: model as unknown as AppModel,
      supervisor: null,
      version: "1.2.3",
      platform: "darwin",
      env: {},
      ui: { openSpace: () => {}, setBackground: () => {}, activate: () => {} },
    });
    const events: string[] = [];
    bridge.events.subscribe((e: BridgeEvent) => events.push(e.event));
    // Said to have changed with nothing different: the page is left alone.
    model.changed(kind);
    await settle();
    expect(events).toEqual([]);
    change(model);
    model.changed(kind);
    await settle();
    model.changed(kind);
    await settle();
    return events;
  }

  it.each<[string, (m: ReturnType<typeof app>) => void]>([
    ["every computer has answered", (m) => (m.listIncomplete = false)],
    ["fewer computers are still being reached", (m) => (m.listReaching = 1)],
    ["the other computers' rows are confirmed", (m) => (m.listStale = false)],
    ["another computer starts creating a Space", (m) => (m.creatingElsewhere = [{ machineId: "m1", name: "studio", percent: 10 }])],
  ])("the Spaces list, once %s, with the same rows", async (_, change) => {
    expect(await told("spaces", change)).toEqual(["spaces.changed"]);
  });

  it.each<[string, (m: ReturnType<typeof app>) => void]>([
    ["the runtimes were read", (m) => (m.runtimes = { kinds: [{ kind: "vm", source: "auto" }] })],
    ["the teams were read", (m) => (m.teams.state = { tag: "Loaded" })],
  ])("Settings, once %s", async (_, change) => {
    expect(await told("settings", change)).toEqual(["settings.changed"]);
  });

  it.each<[string, (m: ReturnType<typeof app>) => void]>([
    ["the relay sees a computer go offline", (m) => (m.devices.relayOnline = { m1: false })],
    ["a machine joins a team", (m) => (m.devices.snapshot = { machines: [{ id: "m1", team: "org_1", role: "owner" }], devices: [] })],
    ["a machine's health was checked", (m) => m.machineHealth.set("m1", { id: "m1", cuaVersion: "1", checks: [] })],
    ["a machine reported its hostname", (m) => (m.relayHostnames = { m1: "studio.local" })],
  ])("the Machines page, once %s", async (_, change) => {
    expect(await told("machines", change)).toEqual(["machines.changed"]);
  });
});
