// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Switching the update channel while the other channel's update is found,
// downloading or downloaded: it is not offered, and not installed when the
// app quits. electron-updater is a stand-in with its rules: one download at a
// time, handed to every check until it ends; the file it holds installs on
// quit while `autoInstallOnAppQuit` is on.
import { EventEmitter } from "node:events";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Settings } from "../src/settings";

let settings: Settings = {};
let lib: FakeUpdater;

vi.mock("electron", () => ({
  app: { getVersion: () => "1.0.0", isPackaged: true, focus: vi.fn() },
  BrowserWindow: { getFocusedWindow: () => null, getAllWindows: () => [] },
  dialog: { showMessageBox: vi.fn(async () => ({ response: 0 })) },
}));
vi.mock("../src/settings", () => ({ readSettings: () => settings, writeSettings: (change: Settings) => void (settings = { ...settings, ...change }) }));
vi.mock("../src/electron-updater", () => ({ electronUpdater: async () => ({ autoUpdater: lib }) }));

import { dialog } from "electron";
import { ElectronUpdater } from "../src/updater";

class FakeUpdater extends EventEmitter {
  channel = "";
  autoInstallOnAppQuit = true;
  /** The newest version on each channel. */
  versions: Record<string, string> = { latest: "1.1.0", nightly: "1.2.0-nightly.1" };
  checks: string[] = [];
  /** The update it holds. */
  file: string | null = null;
  installed: string | null = null;
  /** Holds a check's answer until released. */
  hold: Promise<void> | null = null;
  finishDownload: () => void = () => {};
  /** Why the next install fails; electron-updater emits it and returns, it never throws. */
  installError: Error | null = null;
  installs = 0;
  private download: Promise<string[]> | null = null;

  setFeedURL() {}
  async checkForUpdates() {
    const version = this.versions[this.channel]!;
    this.checks.push(this.channel);
    this.emit("checking-for-update");
    if (this.hold) await this.hold;
    this.emit("update-available", { version });
    let cancel = () => {};
    this.download ??= new Promise<string[]>((resolve, reject) => {
      cancel = () => reject(new Error("cancelled"));
      this.finishDownload = () => {
        this.file = version;
        this.emit("update-downloaded", { version });
        resolve([version]);
      };
    }).finally(() => (this.download = null));
    return { cancellationToken: { cancel }, downloadPromise: this.download };
  }
  quitAndInstall() {
    this.installs++;
    if (this.installError) this.emit("error", this.installError);
  }
  quit() {
    if (this.autoInstallOnAppQuit && this.file) this.installed = this.file;
  }
}

const flush = async () => {
  for (let i = 0; i < 50; i++) await Promise.resolve();
};

describe("an update of the channel left behind", () => {
  const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
  let updater: ElectronUpdater;
  beforeEach(() => {
    Object.defineProperty(process, "platform", { ...platform, value: "linux" });
    settings = { updateChannel: "nightly", updateChannelChosen: true, autoUpdate: false, autoInstall: true };
    lib = new FakeUpdater();
    updater = new ElectronUpdater();
  });
  afterEach(() => void Object.defineProperty(process, "platform", platform));

  it("is not offered or installed on quit once downloaded, and the new channel's is", async () => {
    updater.checkNow();
    await flush();
    lib.finishDownload();
    expect(updater.state).toMatchObject({ status: "downloaded" });
    updater.channel = "stable";
    expect(updater.state.status).toBe("idle");
    lib.quit();
    expect(lib.installed).toBeNull();
    updater.checkNow();
    await flush();
    lib.finishDownload();
    expect(updater.state).toMatchObject({ status: "downloaded", version: "1.1.0" });
    lib.quit();
    expect(lib.installed).toBe("1.1.0");
  });

  it("stops downloading, and the next check downloads the new channel's", async () => {
    updater.checkNow();
    await flush();
    expect(updater.state.status).toBe("available");
    updater.channel = "stable";
    updater.checkNow();
    await flush();
    lib.finishDownload();
    await flush();
    expect(updater.state).toMatchObject({ status: "downloaded", version: "1.1.0" });
    lib.quit();
    expect(lib.installed).toBe("1.1.0");
  });

  it("is not taken from a check that was running: it runs again for the new channel", async () => {
    let answer = () => {};
    lib.hold = new Promise((resolve) => (answer = resolve));
    updater.checkNow();
    await flush();
    updater.channel = "stable";
    updater.checkNow();
    answer();
    await flush();
    lib.finishDownload();
    await flush();
    expect(lib.checks).toEqual(["nightly", "latest"]);
    expect(updater.state).toMatchObject({ status: "downloaded", version: "1.1.0" });
  });

  it("does not come back when install on quit is turned off and on", async () => {
    updater.checkNow();
    await flush();
    lib.finishDownload();
    updater.channel = "stable";
    updater.automaticallyInstalls = false;
    updater.automaticallyInstalls = true;
    await flush();
    lib.quit();
    expect(lib.installed).toBeNull();
  });
});

describe("Restart to update", () => {
  const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
  let updater: ElectronUpdater;
  let events: string[];
  beforeEach(async () => {
    Object.defineProperty(process, "platform", { ...platform, value: "linux" });
    vi.mocked(dialog.showMessageBox).mockClear();
    settings = { updateChannel: "stable", updateChannelChosen: true, autoUpdate: false, autoInstall: true };
    lib = new FakeUpdater();
    updater = new ElectronUpdater();
    events = [];
    updater.checkNow();
    await flush();
    lib.finishDownload();
    await flush();
    updater.onUpdateEvent = (event) => events.push(event);
  });
  afterEach(() => void Object.defineProperty(process, "platform", platform));

  it("says why an install failed (the administrator prompt was declined), and works again", async () => {
    lib.installError = new Error("Command pkexec exited with code 126");
    updater.installNow();
    await flush();
    expect(dialog.showMessageBox).toHaveBeenCalledTimes(1);
    expect(updater.state).toMatchObject({ status: "downloaded", version: "1.1.0" });
    lib.installError = null;
    updater.installNow();
    await flush();
    expect(lib.installs).toBe(2);
    expect(events).toEqual(["installed", "failed", "installed"]);
  });

  it("installs once however often it is pressed", async () => {
    updater.installNow();
    updater.installNow();
    await flush();
    updater.installNow();
    await flush();
    expect(lib.installs).toBe(1);
  });

  it("reports an install that throws once", async () => {
    lib.quitAndInstall = () => {
      throw new Error("no installer");
    };
    updater.installNow();
    await flush();
    expect(events).toEqual(["installed", "failed"]);
    expect(dialog.showMessageBox).toHaveBeenCalledTimes(1);
  });
});
