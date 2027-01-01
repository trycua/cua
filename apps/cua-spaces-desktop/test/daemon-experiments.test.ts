// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The experiments the daemon enforces (CI runners, Public TCP shares, Phone
// app) are kept in the cua home, where `cua experiments enable|disable` sets
// them while the app runs. Saving any other setting must leave them as they
// are there. No native layer here: the store below reads and writes as the
// core's `app_settings_load` and `app_settings_save` do.
import { beforeEach, describe, expect, it } from "vitest";
import { chooseExperiment } from "../src/bridge/settings";
import { AppModel } from "../src/model/app-model";
import type { Native } from "../src/native/load";
import type { AppExperiments, AppSettings } from "../src/native/generated/index";

type Switch = "ciRunners" | "tcpShares" | "mobile";
const SWITCHES: readonly Switch[] = ["ciRunners", "tcpShares", "mobile"];

/** The app's settings file, and the switches in the cua home. */
function store(on: Partial<Record<Switch, boolean>> = {}) {
  let file = {
    dismissedAccess: [] as string[],
    notchPinned: [] as string[],
    experiments: { cuaVolume: false, ciRunners: false, tcpShares: false, mobile: false },
  };
  const home: Partial<Record<Switch, boolean>> = { ...on };
  const known: Record<string, unknown> = {
    appThumbnailPolicy: () => ({ openIntervalMs: 1n, backgroundIntervalMs: 1n, maxDimension: 1 }),
    // What the home keeps wins over the file.
    appSettingsLoad: () => structuredClone({ ...file, experiments: { ...file.experiments, ...home } }),
    appSettingsSave: (_path: string, settings: AppSettings) => {
      file = structuredClone(settings) as unknown as typeof file;
      for (const s of SWITCHES) home[s] = settings.experiments[s];
    },
    appExperimentsChoose: (now: AppExperiments, row: string, option: string) => ({ ...now, [row.slice("experiment:".length)]: option === "on" }),
    appTelemetryExperimentsChanged: (a: AppExperiments, b: AppExperiments) => (JSON.stringify(a) === JSON.stringify(b) ? [] : ["changed"]),
  };
  // Every other call answers nothing.
  const native = new Proxy(known, {
    get: (k, key: string) => (key in k ? k[key] : Object.assign(function () {}, { Category: class {}, Idle: class {}, All: 0, Macos: 0 })),
  }) as unknown as Native;
  return { native, home, saved: () => file };
}

function app(native: Native): AppModel {
  const model = new AppModel({
    native,
    account: null,
    host: {},
    devices: {},
    backend: {},
    startup: {},
    cloud: {},
    telemetry: null,
    settingsPath: "settings.json",
    servicesIn: () => true,
    cpus: 4,
  } as unknown as ConstructorParameters<typeof AppModel>[0]);
  model.observeChecklist = () => {};
  return model;
}

describe("the experiments the daemon enforces", () => {
  let s: ReturnType<typeof store>;
  let model: AppModel;
  beforeEach(() => {
    s = store({ tcpShares: true });
    model = app(s.native);
  });

  it("stay off after the CLI turned one off and the app saved something else", () => {
    // `cua experiments disable tcp-shares`, then an access row dismissed from the notch.
    s.home.tcpShares = false;
    model.keyvault.onDismissed?.(["import-1"]);
    expect(s.home.tcpShares).toBe(false);
    expect(s.saved().dismissedAccess).toEqual(["import-1"]);
    expect(model.settings.experiments.tcpShares).toBe(false);
  });

  it("stay on after the CLI turned them on and the app saved something else", () => {
    Object.assign(s.home, { ciRunners: true, mobile: true });
    model.settings = { ...model.settings, notchPinned: ["local:a"] };
    model.saveSettings();
    expect(s.home).toEqual({ ciRunners: true, tcpShares: true, mobile: true });
    expect(s.saved().notchPinned).toEqual(["local:a"]);
  });

  it("change by the app's own switch, which leaves what the CLI set beside it", () => {
    s.home.tcpShares = false;
    chooseExperiment(model, "experiment:mobile", "on");
    expect(s.home).toEqual({ ciRunners: false, tcpShares: false, mobile: true });
    chooseExperiment(model, "experiment:mobile", "off");
    expect(s.home.mobile).toBe(false);
  });

  it("do not take the app's own experiments with them", () => {
    chooseExperiment(model, "experiment:cuaVolume", "on");
    s.home.ciRunners = true;
    model.saveSettings();
    expect(s.saved().experiments).toEqual({ cuaVolume: true, ciRunners: true, tcpShares: true, mobile: false });
  });
});
