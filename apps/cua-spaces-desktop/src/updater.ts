// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// electron-updater against the feed electron-builder bakes into
// app-update.yml: the rolling `cua-spaces-latest` release of the repository
// the build came from (electron-builder.config.cjs). It stands where Sparkle
// does in the Swift app (Settings → About, `model/updates.ts`): automatic
// checks, the channel, Check Now, and the last check.
//
// The update UX is T3 Code's: a check on launch (after a short delay) and
// every few hours, ON by default (update-prefs.ts: only an explicit off in
// Settings → About, `"autoUpdate": false` in settings.json, or an off carried
// over from Sparkle stops it). A found update downloads in the background,
// with no window; the page's quiet in-app indicator (`update.get`) shows
// "Update ready" with "Restart to update" and a link to the release notes.
// Nothing restarts without that click (`installNow`); a downloaded update is
// also applied when the app next quits unless "install automatically" is
// off. The state machine is update-state.ts.
//
// Channels: Stable reads `latest*.yml` on the rolling `cua-spaces-latest`
// release; Nightly reads `nightly*.yml` on the rolling `cua-spaces-nightly`
// release (nightly-cua-spaces.yml builds main every night). The feed is set
// for the chosen channel before each check (setFeedURL), whatever URL the
// build baked into app-update.yml, so one build follows either channel. Both
// are served on Windows and Linux. On macOS the shipped app is the Swift app
// (Sparkle reads the same two releases' appcasts); this app has no macOS
// feed until the Sparkle cutover (docs/sparkle-cutover.md) publishes
// `latest-mac.yml` and STABLE_FEED turns on. There are no betas any more: a
// saved `beta` is Nightly (update-prefs.ts).
import { app, BrowserWindow, dialog } from "electron";
import { existsSync, readFileSync } from "node:fs";
import * as path from "node:path";
import { electronUpdater } from "./electron-updater";
import type { UpdaterDriving } from "./model/updates";
import { describeUpdateError } from "./update-error";
import { reportUpdateFailure } from "./update-report";
import { safeLogger } from "./stdio-guard";
import { readSettings, writeSettings } from "./settings";
import { autoCheckPref, autoInstallPref, channelPref, type UpdateChannel } from "./update-prefs";
import { initialUpdateState, reduceUpdate, UPDATE_POLL_MS, UPDATE_STARTUP_DELAY_MS, type UpdateEvent, type UpdateStateValue } from "./update-state";

export type { UpdateChannel } from "./update-prefs";

/** macOS only: off until stable releases publish the Electron macOS feed (the cutover). */
export const STABLE_FEED = false;

/** The channel a version was cut for: X.Y.Z-suffix (a nightly, or a beta from before Nightly) is Nightly. */
export const buildChannel = (version = app.getVersion()): UpdateChannel => (/^\d+\.\d+\.\d+-/.test(version) ? "nightly" : "stable");

/** The feed file electron-updater reads: `nightly*.yml` or `latest*.yml`. */
export const feedChannel = (channel: UpdateChannel) => (channel === "nightly" ? "nightly" : "latest");

/** The rolling release that holds each channel's feed. */
const FEED_RELEASE: Record<UpdateChannel, string> = { stable: "cua-spaces-latest", nightly: "cua-spaces-nightly" };

/**
 * The feed URL for `channel`, next to the one the build baked in (`baked`,
 * app-update.yml's `url`: .../releases/download/cua-spaces-latest or
 * .../cua-spaces-nightly of the repository the build came from).
 */
export function feedUrlFor(channel: UpdateChannel, baked: string): string {
  const base = baked.replace(/\/+$/, "").replace(/\/(cua-spaces-latest|cua-spaces-nightly)$/, "");
  return `${base}/${FEED_RELEASE[channel]}`;
}

/** The `url` electron-builder baked into app-update.yml (`fallback` when it can't be read). */
export function bakedFeedUrl(text: string | null, fallback = "https://github.com/trycua/cua/releases/download/cua-spaces-latest"): string {
  const url = text ? /^url:\s*['"]?(https:\/\/[^'"\s]+)['"]?\s*$/m.exec(text)?.[1] : undefined;
  return url ?? fallback;
}

/** Electron builds exist for Windows and Linux on both channels; macOS waits for STABLE_FEED (Stable only). */
export const channelServed = (channel: UpdateChannel, stableFeed = STABLE_FEED, platform: NodeJS.Platform = process.platform) =>
  platform === "win32" || platform === "linux" || (channel === "stable" && stableFeed);

export const updateChannel = (): UpdateChannel => channelPref(readSettings(), buildChannel(), (c) => channelServed(c));

/** A packaged build with a feed (electron-builder's app-update.yml); a development run has no updater. */
export const hasFeed = () => app.isPackaged && existsSync(path.join(process.resourcesPath, "app-update.yml"));

export const updatesEnabled = () => app.isPackaged && autoCheckPref(readSettings(), process.env) && channelServed(updateChannel());

type AutoUpdater = (typeof import("electron-updater"))["autoUpdater"];

/** The window an update dialog belongs to (the focused one, else any). */
const parent = () => BrowserWindow.getFocusedWindow() ?? BrowserWindow.getAllWindows()[0] ?? null;

async function message(options: Electron.MessageBoxOptions): Promise<number> {
  app.focus({ steal: true });
  const win = parent();
  const r = win ? await dialog.showMessageBox(win, options) : await dialog.showMessageBox(options);
  return r.response;
}

/** Settings → About's updater: electron-updater with Sparkle's choices and windows. */
export class ElectronUpdater implements UpdaterDriving {
  onChange: (() => void) | null = null;
  onUpdateEvent: ((event: string) => void) | null = null;
  private checking = false;
  /** The check the user started shows "up to date" and errors; a background one only what it found. */
  private userCheck = false;
  private poll: NodeJS.Timeout | null = null;
  private startup: NodeJS.Timeout | null = null;
  state: UpdateStateValue = initialUpdateState(app.getVersion());
  /** The app is restarting to update; an install that fails ends it (`failed`). */
  private installing = false;
  private loaded: Promise<AutoUpdater> | null = null;
  private listening = false;
  /** This check's failure was reported (electron-updater both emits and rejects). */
  private reported = false;
  /** Counts the channels chosen: what electron-updater does for an earlier one is discarded. */
  private feed = 0;
  /** The feed electron-updater works for now (its events don't say). */
  private workingFeed = 0;
  /** A download started by a check: how to stop it, and its end. */
  private download: { cancel(): void; ended: Promise<void> } | null = null;
  /** electron-updater, once a check loaded it. */
  private lib: AutoUpdater | null = null;

  /** The updater for this build; null in a development run (no feed). */
  static start(): ElectronUpdater | null {
    if (!hasFeed()) return null;
    const u = new ElectronUpdater();
    u.schedule();
    return u;
  }

  get automaticallyChecks(): boolean {
    return autoCheckPref(readSettings(), process.env);
  }
  set automaticallyChecks(on: boolean) {
    writeSettings({ autoUpdate: on });
    this.schedule();
    this.onChange?.();
  }

  get automaticallyInstalls(): boolean {
    return autoInstallPref(readSettings());
  }
  set automaticallyInstalls(on: boolean) {
    writeSettings({ autoInstall: on });
    void this.updater().then(() => this.followAutoInstall());
    this.onChange?.();
  }

  get lastCheck(): number | null {
    return readSettings().lastUpdateCheck ?? null;
  }

  get canCheck(): boolean {
    return !this.checking;
  }

  get channel(): UpdateChannel {
    return updateChannel();
  }
  set channel(channel: UpdateChannel) {
    // The model sets the channel it shows at launch: only a change is the user's choice.
    if (channel === updateChannel()) return;
    writeSettings({ updateChannel: channel, updateChannelChosen: true });
    this.loaded = null;
    // What the channel left behind found or downloaded is no longer wanted:
    // not offered, and not installed when the app quits.
    this.feed += 1;
    this.leftDownload = this.lib !== null;
    this.state = initialUpdateState(app.getVersion());
    this.followAutoInstall();
    this.download?.cancel();
    this.schedule();
    this.onChange?.();
  }

  /** electron-updater may still hold the update of a channel left behind; the next download replaces it. */
  private leftDownload = false;

  /** Install on quit follows the setting, but never installs an update of a channel left behind. */
  private followAutoInstall(): void {
    if (this.lib) this.lib.autoInstallOnAppQuit = this.automaticallyInstalls && !this.leftDownload;
  }

  checkNow(): void {
    // One of the channel left behind runs again for the chosen one by itself.
    if (this.checking) return void (this.userCheck ||= this.feed !== this.workingFeed);
    if (!channelServed(this.channel)) {
      void message({
        type: "info",
        message: "This app doesn’t update itself on Mac yet",
        detail: "Updates for this version of Cua Spaces come from the Mac app. Download the newest Cua Spaces from spaces.cua.ai to update now.",
        buttons: ["OK"],
      });
      return;
    }
    this.userCheck = true;
    void this.check();
  }

  /** Feeds the state machine; the page hears of a change. */
  private report(event: UpdateEvent): void {
    const next = reduceUpdate(this.state, event);
    if (next === this.state) return;
    this.state = next;
    this.onChange?.();
  }

  /** "Restart to update": the only way an update restarts the app. */
  installNow(): void {
    if (this.installing || this.state.status !== "downloaded") return;
    this.installing = true;
    this.onUpdateEvent?.("installed");
    void this.updater()
      .then((u) => u.quitAndInstall())
      .catch((e: unknown) => {
        // Not one the "error" event already reported.
        if (this.installing) this.failed(e instanceof Error ? e : new Error(String(e)));
      });
  }

  /** A check shortly after launch, then every few hours, while automatic checks are on and the channel is served. */
  private schedule(): void {
    if (this.poll) clearInterval(this.poll);
    if (this.startup) clearTimeout(this.startup);
    this.poll = this.startup = null;
    if (!this.automaticallyChecks || !channelServed(this.channel)) return;
    this.startup = setTimeout(() => void this.check(), UPDATE_STARTUP_DELAY_MS);
    this.startup.unref();
    this.poll = setInterval(() => void this.check(), UPDATE_POLL_MS);
    this.poll.unref();
  }

  private updater(): Promise<AutoUpdater> {
    this.loaded ??= (async () => {
      const { autoUpdater } = await electronUpdater();
      const channel = this.channel;
      // The chosen channel's own release, never only the baked URL: Stable
      // reads latest*.yml on cua-spaces-latest, Nightly nightly*.yml on
      // cua-spaces-nightly, so Stable never sees a nightly.
      let baked: string | null = null;
      try {
        baked = readFileSync(path.join(process.resourcesPath, "app-update.yml"), "utf8");
      } catch {
        // No baked feed: the default repository's.
      }
      // Never the bare console: a closed stdout must not fail an update check (stdio-guard.ts).
      autoUpdater.logger = safeLogger;
      autoUpdater.setFeedURL({ provider: "generic", url: feedUrlFor(channel, bakedFeedUrl(baked)), channel: feedChannel(channel) });
      autoUpdater.channel = feedChannel(channel);
      autoUpdater.allowPrerelease = channel === "nightly";
      // Setting `channel` allows downgrades; an update only ever moves forward.
      autoUpdater.allowDowngrade = false;
      // Found updates download in the background; they install on a click, or on quit when allowed.
      autoUpdater.autoDownload = true;
      this.lib = autoUpdater;
      this.followAutoInstall();
      if (!this.listening) {
        this.listening = true;
        const current =
          <A extends unknown[]>(heard: (...args: A) => void) =>
          (...args: A) => {
            if (this.workingFeed === this.feed) heard(...args);
          };
        autoUpdater.on(
          "checking-for-update",
          current(() => this.report({ type: "checking" })),
        );
        autoUpdater.on(
          "update-available",
          current((i) => this.found(i.version)),
        );
        autoUpdater.on(
          "update-not-available",
          current(() => this.notFound()),
        );
        autoUpdater.on(
          "download-progress",
          current((p) => this.report({ type: "progress", percent: p.percent })),
        );
        autoUpdater.on(
          "update-downloaded",
          current((i) => this.downloaded(i.version)),
        );
        autoUpdater.on(
          "error",
          current((e) => this.failed(e)),
        );
      }
      return autoUpdater;
    })();
    return this.loaded;
  }

  private async check(): Promise<void> {
    if (this.checking) return;
    this.checking = true;
    this.onChange?.();
    // The channel changed while it ran: its answer was for the other one.
    do await this.checkFeed();
    while (this.workingFeed !== this.feed && channelServed(this.channel));
    this.checking = false;
    // A check that ended without saying anything found nothing.
    if (this.state.status === "checking") this.report({ type: "none" });
    this.onChange?.();
  }

  /** One check of the chosen channel's feed. */
  private async checkFeed(): Promise<void> {
    this.reported = false;
    try {
      // electron-updater runs one download at a time, and hands a new check the old one's.
      while (this.download && this.workingFeed !== this.feed) {
        this.download.cancel();
        await this.download.ended;
      }
      this.workingFeed = this.feed;
      const feed = this.feed;
      const u = await this.updater();
      if (feed !== this.feed) return;
      const result = await u.checkForUpdates();
      // autoDownload starts the download behind this check and hands back its
      // promise. Nothing awaits it (a check ends when the update is found), so
      // a failed download would reject unhandled and Sentry would report it as
      // a crash. It is a handled failure: the "error" event has already fed
      // the state machine; this only catches the rejection.
      if (result?.downloadPromise) {
        const download = {
          cancel: () => result.cancellationToken?.cancel(),
          ended: result.downloadPromise.then(
            () => {},
            (error: unknown) => {
              if (feed === this.feed && !this.reported) this.failed(error instanceof Error ? error : new Error(String(error)));
            },
          ),
        };
        // A check during a download is handed that download, which only its own token stops.
        if (!this.download) {
          this.download = download;
          void download.ended.then(() => (this.download = null));
        }
      }
    } catch (error) {
      if (this.workingFeed === this.feed && !this.reported) this.failed(error instanceof Error ? error : new Error(String(error)));
    } finally {
      writeSettings({ lastUpdateCheck: Date.now() });
    }
  }

  private found(version: string): void {
    this.onUpdateEvent?.("found");
    this.userCheck = false;
    this.report({ type: "available", version });
  }

  private notFound(): void {
    this.onUpdateEvent?.("not_found");
    // Silent: Settings → About shows the check's time, and an update shows in the indicator.
    this.userCheck = false;
    this.report({ type: "none" });
  }

  private downloaded(version: string): void {
    // It replaced whatever an earlier channel left.
    this.leftDownload = false;
    this.followAutoInstall();
    this.onUpdateEvent?.("downloaded");
    this.report({ type: "downloaded", version });
  }

  /**
   * A check, a download or an install failed. A failed install (an administrator
   * prompt declined) mostly comes as electron-updater's "error" event, not as a
   * throw: it gets a window like a failed Check Now, and the button works again.
   */
  private failed(error: Error): void {
    this.reported = true;
    this.onUpdateEvent?.("failed");
    const user = this.userCheck || this.installing;
    this.userCheck = false;
    this.installing = false;
    const reason = describeUpdateError(error);
    safeLogger.warn(`[cua-spaces] update: ${reason}`);
    reportUpdateFailure(error, reason);
    this.report({ type: "error", message: reason });
    if (!user) return;
    void message({ type: "warning", message: "Update Error!", detail: `An error occurred while updating: ${reason}`, buttons: ["OK"] });
  }
}
