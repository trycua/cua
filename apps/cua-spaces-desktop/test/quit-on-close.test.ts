// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What closing the last window does. On Windows the app lives on in the tray,
// also when the main window was never made: a quiet launch at login, then a
// Space's viewer an agent opened and someone closed. This runs main.ts and the
// real tray.ts under the e2e demo switch (no native host), with Electron faked.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const shell = vi.hoisted(() => ({
  app: null as unknown as import("node:events").EventEmitter & { isPackaged: boolean; quit: ReturnType<typeof vi.fn> },
  windows: 0,
  trays: 0,
}));

vi.mock("electron", async () => {
  const { EventEmitter: Emitter } = await import("node:events");
  const app = Object.assign(new Emitter(), {
    isPackaged: false,
    commandLine: { appendSwitch: () => {} },
    getAppPath: () => "/app",
    getLoginItemSettings: () => ({ wasOpenedAtLogin: true }),
    getPath: () => "/nowhere",
    getVersion: () => "1.0.0",
    quit: vi.fn(),
    requestSingleInstanceLock: () => true,
    setAppUserModelId: () => {},
    setAsDefaultProtocolClient: () => {},
    setDesktopName: () => {},
    setName: () => {},
    whenReady: () => Promise.resolve(),
  });
  shell.app = app;
  class BrowserWindow extends Emitter {
    static getAllWindows = () => [];
    constructor() {
      super();
      shell.windows += 1;
    }
  }
  class Tray {
    constructor() {
      shell.trays += 1;
    }
    on = () => {};
    setContextMenu = () => {};
    setToolTip = () => {};
  }
  const image = { resize: () => image, setTemplateImage: () => {} };
  return {
    app,
    BrowserWindow,
    dialog: {},
    globalShortcut: {},
    ipcMain: Object.assign(new Emitter(), { handle: () => {} }),
    Menu: { buildFromTemplate: () => ({}) },
    nativeImage: { createFromPath: () => image },
    nativeTheme: { on: () => {}, shouldUseDarkColors: false, themeSource: "system" },
    net: {},
    Notification: {},
    protocol: { registerSchemesAsPrivileged: () => {}, handle: () => {} },
    screen: {},
    shell: {},
    Tray,
  };
});
vi.mock("../src/gpu", () => ({ applyGpuSwitches: () => {}, isGpuFailure: () => false, safeGpuMode: () => false }));
vi.mock("../src/crash-reporting-main", () => ({ initCrashReporting: () => {} }));
vi.mock("../src/settings", () => ({ readSettings: () => ({}), writeSettings: () => {} }));
vi.mock("../src/menu", () => ({ installMenu: () => {} }));

const saved = {
  platform: Object.getOwnPropertyDescriptor(process, "platform")!,
  resourcesPath: Object.getOwnPropertyDescriptor(process, "resourcesPath"),
  argv: process.argv,
  env: process.env,
};

/** main.ts started quietly at login on `platform`, to the end of its start. */
async function startAtLogin(platform: NodeJS.Platform, { packaged = false } = {}): Promise<void> {
  Object.defineProperty(process, "platform", { ...saved.platform, value: platform });
  process.argv = ["cua-spaces", "--hidden"];
  const electron = await import("electron");
  (electron.app as unknown as { isPackaged: boolean }).isPackaged = packaged;
  await import("../src/main");
  // Registered at the end of the start, after the tray.
  await vi.waitFor(() => expect(shell.app.listenerCount("activate")).toBe(1));
  expect(shell.windows).toBe(0);
}

beforeEach(() => {
  vi.resetModules();
  // The faked Electron outlives a module reset.
  shell.app?.removeAllListeners();
  shell.app?.quit.mockClear();
  shell.windows = shell.trays = 0;
  process.env = { ...saved.env, CUA_SPACES_E2E_DEMO: "1" };
});
afterEach(() => {
  Object.defineProperty(process, "platform", saved.platform);
  if (saved.resourcesPath) Object.defineProperty(process, "resourcesPath", saved.resourcesPath);
  else Reflect.deleteProperty(process, "resourcesPath");
  process.argv = saved.argv;
  process.env = saved.env;
});

// The first import compiles all of main.ts.
describe("closing the last window after a quiet launch at login", { timeout: 30_000 }, () => {
  it("keeps the app in the tray on Windows", async () => {
    await startAtLogin("win32");
    expect(shell.trays).toBe(1);
    shell.app.emit("window-all-closed");
    expect(shell.app.quit).not.toHaveBeenCalled();
  });

  it("quits on Windows when there is no tray to come back from", async () => {
    Object.defineProperty(process, "resourcesPath", { configurable: true, value: "/nowhere" });
    await startAtLogin("win32", { packaged: true });
    expect(shell.trays).toBe(0);
    shell.app.emit("window-all-closed");
    expect(shell.app.quit).toHaveBeenCalledOnce();
  });

  it("quits on Linux, where many desktops show no tray", async () => {
    await startAtLogin("linux");
    shell.app.emit("window-all-closed");
    expect(shell.app.quit).toHaveBeenCalledOnce();
  });

  it("stays in the menu bar on macOS", async () => {
    await startAtLogin("darwin");
    shell.app.emit("window-all-closed");
    expect(shell.app.quit).not.toHaveBeenCalled();
  });
});
