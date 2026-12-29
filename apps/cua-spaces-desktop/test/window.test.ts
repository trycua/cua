// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The app's windows as Electron sees them. What a window's page told the shell
// (a Space has the keyboard, a dialog's backdrop, a dark surface) ends with
// that page: a notch, tray, notification or link click loads a new page in the
// same window, whose preload reports only what changes from nothing. And only
// a window made with a title bar overlay takes its colours.
import { EventEmitter } from "node:events";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const shell = vi.hoisted(() => ({
  heard: new Map<string, (event: unknown, value: unknown) => void>(),
  windows: [] as { webContents: unknown }[],
}));

vi.mock("electron", async () => {
  const { EventEmitter: Emitter } = await import("node:events");
  class BrowserWindow extends Emitter {
    static fromWebContents = (contents: unknown) => shell.windows.find((w) => w.webContents === contents) ?? null;
    webContents = Object.assign(new Emitter(), { setWindowOpenHandler: vi.fn(), setIgnoreMenuShortcuts: vi.fn() });
    setBackgroundColor = vi.fn();
    setTitleBarOverlay = vi.fn(() => {
      // As Electron does on Windows and Linux.
      if (!this.options.titleBarOverlay) throw new TypeError("Titlebar overlay is not enabled");
    });
    isDestroyed = () => false;
    constructor(private readonly options: { titleBarOverlay?: unknown }) {
      super();
      shell.windows.push(this);
    }
  }
  return {
    app: { isPackaged: false, getPath: () => "", getName: () => "Cua Spaces" },
    BrowserWindow,
    ipcMain: { on: (channel: string, f: (event: unknown, value: unknown) => void) => void shell.heard.set(channel, f) },
    nativeTheme: { shouldUseDarkColors: false, themeSource: "light", on: vi.fn() },
    protocol: {},
    screen: {},
    session: {},
    shell: { openExternal: vi.fn() },
  };
});

import { KEYBOARD_CHANNEL } from "../src/keyboard";
import { DIM_CHANNEL, SURFACE_CHANNEL, overlayColors } from "../src/overlay";
import { appWindow, applyThemeToWindow, handleOverlayDim, handleOverlaySurface, handleViewerKeyboard } from "../src/window";

const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
beforeEach(() => void Object.defineProperty(process, "platform", { ...platform, value: "linux" }));
afterEach(() => void Object.defineProperty(process, "platform", platform));

describe("a window with the system's title bar (a Space's viewer, picture-in-picture)", () => {
  it("follows a theme change, and a new page, without a title bar overlay to colour", () => {
    const win = appWindow({ titleBarStyle: "default", titleBarOverlay: false });
    expect(() => applyThemeToWindow(win)).not.toThrow();
    expect(win.setBackgroundColor).toHaveBeenCalledWith("#f7f8fa");
    expect(() => win.webContents.emit("did-navigate")).not.toThrow();
  });
});

describe("a new page in the same window", () => {
  beforeEach(() => {
    handleOverlayDim();
    handleOverlaySurface();
    handleViewerKeyboard();
  });

  /** The window, and its page's preload reporting `value` on `channel`. */
  function open() {
    const win = appWindow({});
    const contents = win.webContents as unknown as EventEmitter;
    const report = (channel: string, value: unknown) => shell.heard.get(channel)!({ sender: contents, senderFrame: { url: "cua-spaces://app/spaces" } }, value);
    return { win, contents, report };
  }

  it("gives the menu shortcuts back when the last page had a Space's keyboard", () => {
    const { win, contents, report } = open();
    report(KEYBOARD_CHANNEL, true);
    expect(win.webContents.setIgnoreMenuShortcuts).toHaveBeenLastCalledWith(true);
    contents.emit("did-navigate");
    expect(win.webContents.setIgnoreMenuShortcuts).toHaveBeenLastCalledWith(false);
  });

  it.each([
    ["dialog's backdrop", DIM_CHANNEL, true],
    ["dark surface", SURFACE_CHANNEL, "#0b0b0f"],
  ])("draws the title bar without the last page's %s", (_what, channel, value) => {
    const { win, contents, report } = open();
    const plain = overlayColors("light", false);
    report(channel, value);
    expect(win.setTitleBarOverlay).not.toHaveBeenLastCalledWith(expect.objectContaining(plain));
    contents.emit("did-navigate");
    expect(win.setTitleBarOverlay).toHaveBeenLastCalledWith(expect.objectContaining(plain));
  });
});
