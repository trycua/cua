// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Opening the app again while it starts (a second double-click, a link, the
// global shortcut, a menu command, an agent asking for a viewer). A page's
// preload blocks until the main process answers it, which it does only once
// the native host is in (`installBridgeIpc`): a window opened before that
// stays blank. This runs main.ts itself, with Electron and the native host
// faked and the start held open.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ControlActions } from "../src/control-server";
import type { MenuActions } from "../src/menu";

const PRELOAD_INIT_CHANNEL = "cua-desktop:init";

interface FakeWindow {
  /** Whether the main process answered pages when it was made. */
  answered: boolean;
  urls: string[];
  sent: { event: string }[];
  shown: number;
  /** Its page finished loading. */
  loaded(): void;
}

const shell = vi.hoisted(() => ({
  windows: [] as FakeWindow[],
  app: null as unknown as import("node:events").EventEmitter,
  ipc: null as unknown as import("node:events").EventEmitter,
  shortcut: null as (() => void) | null,
  menu: null as MenuActions | null,
  /** An agent asks for a viewer as soon as the control server listens, before the start ends. */
  agentAsks: false,
  /** Ends the start (the native library loaded). */
  load: (() => {}) as () => void,
}));

vi.mock("electron", async () => {
  const { EventEmitter: Emitter } = await import("node:events");
  const app = Object.assign(new Emitter(), {
    isPackaged: false,
    commandLine: { appendSwitch: () => {}, getSwitchValue: () => "" },
    getAppPath: () => "/app",
    getName: () => "Cua Spaces",
    getPath: () => "/nowhere",
    getPreferredSystemLanguages: () => ["en"],
    getVersion: () => "1.0.0",
    exit: vi.fn(),
    focus: () => {},
    quit: vi.fn(),
    requestSingleInstanceLock: () => true,
    setAppUserModelId: () => {},
    setDesktopName: () => {},
    setName: () => {},
    whenReady: () => Promise.resolve(),
  });
  const ipcMain = Object.assign(new Emitter(), { handle: () => {} });
  shell.app = app;
  shell.ipc = ipcMain;
  class BrowserWindow extends Emitter {
    static getAllWindows = () => [];
    static fromWebContents = () => null;
    private readonly seen: FakeWindow = {
      answered: ipcMain.listenerCount(PRELOAD_INIT_CHANNEL) > 0,
      urls: [],
      sent: [],
      shown: 0,
      loaded: () => void this.webContents.emit("did-finish-load"),
    };
    webContents = Object.assign(new Emitter(), {
      isLoading: () => true,
      send: (_channel: string, e: { event: string }) => void this.seen.sent.push(e),
      setIgnoreMenuShortcuts: () => {},
      setWindowOpenHandler: () => {},
    });
    constructor() {
      super();
      shell.windows.push(this.seen);
    }
    focus = () => {};
    isDestroyed = () => false;
    isMinimized = () => false;
    loadURL = async (url: string) => void this.seen.urls.push(url);
    setBackgroundColor = () => {};
    setTitleBarOverlay = () => {};
    show = () => void (this.seen.shown += 1);
  }
  return {
    app,
    BrowserWindow,
    dialog: { showErrorBox: vi.fn() },
    globalShortcut: { register: (_keys: string, press: () => void) => Boolean((shell.shortcut = press)), unregisterAll: () => {} },
    ipcMain,
    Menu: {},
    nativeImage: {},
    nativeTheme: { on: () => {}, shouldUseDarkColors: false, themeSource: "system" },
    net: {},
    Notification: { isSupported: () => false },
    protocol: { registerSchemesAsPrivileged: () => {}, handle: () => {} },
    screen: {
      getAllDisplays: () => [{ workArea: { x: 0, y: 0, width: 1440, height: 900 } }],
      getPrimaryDisplay: () => ({ workArea: { x: 0, y: 0, width: 1440, height: 900 }, bounds: { x: 0, y: 0, width: 1440, height: 900 } }),
    },
    shell: {},
    Tray: class {},
  };
});

const model = {
  loaded: false,
  spaces: [{ id: "local:aurora", name: "Aurora", os: "linux" }],
  streamableSpaceIds: [],
  subscribe: () => () => {},
  startListPoll: () => {},
  keyvault: { startPoll: () => {} },
  thumbnails: { keepFresh: () => {} },
};

vi.mock("../src/bridge/machines", () => ({}));
vi.mock("../src/gpu", () => ({ applyGpuSwitches: () => {}, isGpuFailure: () => false, safeGpuMode: () => false }));
vi.mock("../src/notch-feed", () => ({ notchTeleport: () => null, notchThumbnail: () => null }));
vi.mock("../src/crash-reporting-main", () => ({ initCrashReporting: () => {} }));
vi.mock("../src/settings", () => ({ readSettings: () => ({}), writeSettings: () => {} }));
vi.mock("../src/native/load", () => ({ loadNative: () => new Promise((resolve) => (shell.load = () => resolve({}))) }));
vi.mock("../src/model/linux-runtime", () => ({
  nodeLinuxSystem: () => ({}),
  LinuxRuntime: class {
    relaunchIfNeeded = async () => false;
  },
}));
vi.mock("../src/model/environment", () => ({
  makeModel: () => ({ model, supervisor: null, cua: null, onboardingPath: "" }),
  readOnboardingCompleted: () => true,
}));
vi.mock("../src/model/update-refresh", () => ({ recordLaunch: () => false, refreshAfterUpdate: async () => null }));
vi.mock("../src/bridge", () => ({ createBridge: () => ({ registry: {}, events: { subscribe: () => {} }, context: {} }) }));
vi.mock("../src/bridge/host-start", () => ({ menuItems: () => [], realSpaces: () => [], startHost: () => ({ onMenuChange: () => () => {} }) }));
vi.mock("../src/system", () => ({ makeSystem: () => ({}) }));
vi.mock("../src/prompts", () => ({ electronKeyvaultPrompts: async () => ({}) }));
vi.mock("../src/notch", () => ({ connectNotch: async () => null }));
vi.mock("../src/tray", () => ({ closesToTray: () => false, installTray: () => {}, isQuitting: () => false }));
vi.mock("../src/menu", () => ({ installMenu: (actions: MenuActions) => void (shell.menu = actions) }));
vi.mock("../src/control-server", () => ({
  resolveSpace: () => null,
  startControlServer: async (_file: string, actions: ControlActions) => {
    if (shell.agentAsks) actions.openViewer("local:aurora");
    return null;
  },
}));

const saved = { platform: Object.getOwnPropertyDescriptor(process, "platform")!, argv: process.argv, env: process.env };
const settle = () => new Promise((r) => setTimeout(r, 20));

/** Runs main.ts up to the native library's load, on `platform`, started with `args`. */
async function start(platform: NodeJS.Platform, args: string[] = []): Promise<void> {
  Object.defineProperty(process, "platform", { ...saved.platform, value: platform });
  process.argv = ["cua-spaces", ...args];
  await import("../src/main");
  await settle();
  expect(shell.ipc.listenerCount(PRELOAD_INIT_CHANNEL)).toBe(0);
}

/** The native library is in: the start ends. */
async function finish(): Promise<void> {
  shell.load();
  await vi.waitFor(() => expect(shell.windows.length).toBeGreaterThan(0));
  await settle();
}

beforeEach(() => {
  vi.resetModules();
  // The faked Electron outlives a module reset.
  shell.app?.removeAllListeners();
  shell.ipc?.removeAllListeners();
  process.env = { ...saved.env };
  shell.windows = [];
  shell.shortcut = shell.menu = null;
  shell.agentAsks = false;
});
afterEach(() => {
  Object.defineProperty(process, "platform", saved.platform);
  process.argv = saved.argv;
  process.env = saved.env;
});

// The first import compiles all of main.ts.
describe("opening the app again while it starts", { timeout: 30_000 }, () => {
  for (const platform of ["win32", "linux"] as const) {
    it(`waits for the start after a second launch on ${platform}, then shows the one window`, async () => {
      await start(platform);
      shell.app.emit("second-instance", {}, ["cua-spaces"]);
      expect(shell.windows).toEqual([]);
      await finish();
      expect(shell.windows).toHaveLength(1);
      expect(shell.windows[0]).toMatchObject({ answered: true, shown: 1 });
    });
  }

  it("still opens the window when the first launch was the quiet one at login", async () => {
    await start("win32", ["--hidden"]);
    shell.app.emit("second-instance", {}, ["cua-spaces"]);
    await finish();
    expect(shell.windows).toHaveLength(1);
    expect(shell.windows[0]!.answered).toBe(true);
  });

  it("waits after the global shortcut", async () => {
    await start("darwin");
    shell.shortcut!();
    await finish();
    expect(shell.windows.map((w) => w.answered)).toEqual([true]);
  });

  it("waits after a menu command, and the page still hears it", async () => {
    await start("darwin");
    shell.menu!.settings();
    await finish();
    expect(shell.windows.map((w) => w.answered)).toEqual([true]);
    // The page listens once it has loaded.
    vi.useFakeTimers();
    shell.windows[0]!.loaded();
    vi.advanceTimersByTime(500);
    vi.useRealTimers();
    expect(shell.windows[0]!.sent.map((e) => e.event)).toEqual(["settings.openRequested"]);
  });

  it("waits when an agent asks for a Space's viewer", async () => {
    shell.agentAsks = true;
    await start("win32");
    await finish();
    expect(shell.windows.map((w) => w.answered)).toEqual([true, true]);
    expect(shell.windows.flatMap((w) => w.urls).filter((u) => u.includes("/viewer?"))).toHaveLength(1);
  });

  it("opens links in the order they came: the one it was started with, then a second launch's", async () => {
    await start("win32", ["cua://add/K7QM4XPB2RHD"]);
    shell.app.emit("second-instance", {}, ["cua-spaces", "cua://add/A7QM4XPB2RHD"]);
    await finish();
    expect(shell.windows).toHaveLength(1);
    expect(shell.windows[0]!.urls.slice(1).map((u) => new URL(u).searchParams.get("join"))).toEqual(["K7QM4XPB2RHD", "A7QM4XPB2RHD"]);
  });

  it("opens at once after the start", async () => {
    await start("win32", ["--hidden"]);
    shell.load();
    await vi.waitFor(() => expect(shell.ipc.listenerCount(PRELOAD_INIT_CHANNEL)).toBe(1));
    await settle();
    expect(shell.windows).toEqual([]);
    shell.app.emit("second-instance", {}, ["cua-spaces"]);
    expect(shell.windows.map((w) => w.answered)).toEqual([true]);
  });
});
