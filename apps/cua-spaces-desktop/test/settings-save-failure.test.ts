// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Settings that could not be saved (a full disk, a file the app may not
// write). The page shows a choice as made when the host answers it, so a
// failed save must answer with the failure and leave the setting as it was:
// Public TCP shares shown off while the daemon still allows them is a false
// sense of safety. No native layer here: the store below writes the settings
// file, then the switches in the cua home, as the core's `app_settings_save` does.
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { BridgeContext } from "../src/bridge/context";
import { BridgeRegistry } from "../src/bridge/host";
import { hostParts } from "../src/bridge/host-parts";
import { settingsMethods } from "../src/bridge/settings";
import { AppModel } from "../src/model/app-model";
import { FixtureLoginItem, LoginItemModel } from "../src/model/login-item";
import type { Native } from "../src/native/load";
import type { AppExperiments, AppSettings } from "../src/native/generated/index";

const REASON = "No space left on device (os error 28)";

function store() {
  const s = {
    file: {
      menuBar: false,
      autoConnect: true,
      keyvaultSiteIcons: true,
      currentTeamId: "team-a",
      launchAtLogin: true as boolean | undefined,
      notchPinned: ["local:a"],
      agentMenuShown: [] as string[],
      agentMenuHidden: [] as string[],
      agentMenuSeen: [] as string[],
      tips: { off: false, done: [] as string[] },
      dismissedAccess: [] as string[],
      experiments: { cuaVolume: false, ciRunners: false, tcpShares: true, mobile: false },
    },
    home: { ciRunners: false, tcpShares: true, mobile: false },
    /** What cannot be written now. */
    broken: null as "file" | "home" | null,
  };
  const known: Record<string, unknown> = {
    appThumbnailPolicy: () => ({ openIntervalMs: 1n, backgroundIntervalMs: 1n, maxDimension: 1 }),
    appSettingsLoad: () => structuredClone({ ...s.file, experiments: { ...s.file.experiments, ...s.home } }),
    appSettingsSave: (_path: string, settings: AppSettings) => {
      if (s.broken === "file") throw new Error(REASON);
      s.file = structuredClone(settings) as unknown as typeof s.file;
      const { ciRunners, tcpShares, mobile } = settings.experiments;
      const next = { ciRunners, tcpShares, mobile };
      // Only a change is written.
      if (JSON.stringify(next) === JSON.stringify(s.home)) return;
      if (s.broken === "home") throw new Error(REASON);
      s.home = next;
    },
    kvPage: () => ({}),
    appSettingsChoose: (now: AppSettings, row: string, option: string) => (row === "tips" ? { ...now, tips: { ...now.tips, off: option === "off" } } : now),
    appExperimentsChoose: (now: AppExperiments, row: string, option: string) => ({ ...now, [row.slice("experiment:".length)]: option === "on" }),
    appTelemetryExperimentsChanged: (a: AppExperiments, b: AppExperiments) => (JSON.stringify(a) === JSON.stringify(b) ? [] : ["changed"]),
  };
  // Every other call answers nothing.
  const native = new Proxy(known, {
    get: (k, key: string) => (key in k ? k[key] : Object.assign(function () {}, { Category: class {}, Idle: class {}, All: 0, Macos: 0 })),
  }) as unknown as Native;
  return Object.assign(s, { native });
}

describe("a setting that could not be saved", () => {
  let s: ReturnType<typeof store>;
  let model: AppModel;
  let registry: BridgeRegistry;
  let ctx: BridgeContext;
  const recorded: unknown[] = [];
  const login = new FixtureLoginItem("enabled");

  beforeEach(() => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    recorded.length = 0;
    login.calls.length = 0;
    login.current = "enabled";
    s = store();
    model = new AppModel({
      native: s.native,
      account: null,
      host: {},
      devices: {},
      backend: {},
      startup: {},
      cloud: {},
      telemetry: null,
      settingsPath: "settings.json",
      servicesIn: () => false,
      cpus: 4,
    } as unknown as ConstructorParameters<typeof AppModel>[0]);
    model.observeChecklist = () => {};
    // The page's teams and storage are not what is tested.
    model.teams.input = () => ({ state: { tag: "SignedOut" } }) as unknown as ReturnType<typeof model.teams.input>;
    Object.assign(model, { telemetry: { record: (signals: unknown) => recorded.push(signals), status: () => undefined } });
    ctx = {
      model,
      events: { emit: () => {} },
      system: { loginItem: login, updater: null },
      ui: {},
      platform: "linux",
      env: {},
      version: "1.0.0",
    } as unknown as BridgeContext;
    registry = new BridgeRegistry();
    registry.register(settingsMethods(ctx));
  });

  const choose = (row: string, option: string) => registry.dispatch({ id: "1", method: "settings.choose", args: { row, option } });
  const failed = { ok: false, error: { code: "failed", message: `Could not save your settings: ${REASON}` } };

  for (const broken of ["file", "home"] as const) {
    it(`turning Public TCP shares off is not shown as done (the ${broken} cannot be written)`, async () => {
      s.broken = broken;
      expect(await choose("experiment:tcpShares", "off")).toMatchObject(failed);
      // Still on, as the daemon has it, here and at the next launch.
      expect(s.home.tcpShares).toBe(true);
      expect(s.file.experiments.tcpShares).toBe(true);
      expect(model.settings.experiments.tcpShares).toBe(true);
      // Nothing changed, so nothing is counted.
      expect(recorded).toEqual([]);
    });
  }

  it.each([
    ["notch", "hide"],
    ["auto-connect", "off"],
    ["keyvault-site-icons", "off"],
    ["team-current", "team-b"],
    ["tips", "off"],
  ])("%s goes back to what was saved", async (row, option) => {
    const before = structuredClone(model.settings);
    s.broken = "file";
    expect(await choose(row, option)).toMatchObject(failed);
    expect(model.settings).toEqual(before);
  });

  it("the notch's pins go back too", async () => {
    s.broken = "file";
    expect(await registry.dispatch({ id: "1", method: "settings.update", args: { notchPinned: [] } })).toMatchObject(failed);
    expect(model.settings.notchPinned).toEqual(["local:a"]);
  });

  it("launch at login is neither recorded nor applied", async () => {
    s.broken = "file";
    expect(await choose("launch-at-login", "off")).toMatchObject(failed);
    expect(model.settings.launchAtLogin).toBe(true);
    expect(login.calls).toEqual([]);
    expect(hostParts(ctx).loginItem.status).toBe("enabled");
    expect(hostParts(ctx).loginItem.busy).toBe(false);
  });

  it("does not come along with the next change that is saved", async () => {
    s.broken = "file";
    await choose("auto-connect", "off");
    s.broken = null;
    expect(await choose("notch", "hide")).toMatchObject({ ok: true });
    expect(s.file).toMatchObject({ menuBar: true, autoConnect: true });
  });

  it("is made by trying again", async () => {
    s.broken = "file";
    await choose("experiment:tcpShares", "off");
    s.broken = null;
    expect(await choose("experiment:tcpShares", "off")).toMatchObject({ ok: true });
    expect(s.home.tcpShares).toBe(false);
    expect(recorded).toEqual([["changed"]]);
  });

  it("does not stop what the app keeps for itself", () => {
    s.broken = "file";
    expect(() => model.keyvault.onDismissed?.(["import-1"])).not.toThrow();
    expect(model.settings.dismissedAccess).toEqual(["import-1"]);
  });

  it("does not stop the launch when the login item's default cannot be recorded", async () => {
    const item = new FixtureLoginItem();
    const native = { appLoginItemLaunchPlan: () => ({ register: true, record: true }) } as unknown as Native;
    const unsaved = () => {
      throw new Error(REASON);
    };
    const launch = new LoginItemModel(native, item, { get: () => undefined, set: unsaved }, { providesSpaces: () => true, runsAgents: () => false });
    await expect(launch.applyAtLaunch(true)).resolves.toBeUndefined();
    expect(launch.status).toBe("enabled");
  });
});
