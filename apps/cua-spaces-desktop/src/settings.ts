// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { app } from "electron";
import { readFileSync, writeFileSync, renameSync, mkdirSync } from "node:fs";
import * as path from "node:path";
import type { ThemeSource } from "./channels";
import { keepDamaged } from "./damaged";
import type { GpuFailure } from "./gpu";

export interface WindowBounds {
  x?: number;
  y?: number;
  width: number;
  height: number;
  maximized?: boolean;
}

/** The one-time takeover of the Swift app's state (migrate-swift.ts). */
export interface SwiftMigration {
  at: string;
  /** The Swift app had left state on this Mac. */
  found: boolean;
  /** The Swift app's files copied (settings.json, onboarding.json). */
  copied: string[];
  /** The version the Swift app last ran as. */
  from?: string;
  /** Sparkle's "check automatically" / "download and install" when the user had changed them. */
  sparkleAutomaticChecks?: boolean;
  sparkleAutomaticDownloads?: boolean;
}

export interface Settings {
  windowBounds?: WindowBounds;
  themeSource?: ThemeSource;
  /** Automatic update checks, as chosen in this app (unset: see update-prefs.ts). */
  autoUpdate?: boolean;
  /** Download and install updates on their own (Settings → About; unset: see update-prefs.ts). */
  autoInstall?: boolean;
  /** The last update check (ms). */
  lastUpdateCheck?: number;
  /** Update channel; defaults to the one the build was cut for (see updater.ts). `beta`, from before Nightly, reads as `nightly` (update-prefs.ts). */
  updateChannel?: "stable" | "nightly" | "beta";
  /** The channel was picked in this app (Settings → About), not carried over from the Swift app. */
  updateChannelChosen?: boolean;
  /** Where the last picture-in-picture panel was left (pip.ts). */
  pipBounds?: { x: number; y: number; width: number; height: number };
  /** Where the last Space viewer was left, and its content's width (viewer.ts). */
  viewerBounds?: { x: number; y: number; width: number };
  /** The keys that bring the app forward from any app, as an Electron accelerator (Settings, General; unset: ⌘⇧Space). */
  globalShortcut?: string;
  /** Present once the Swift app's state was taken over (macOS). */
  swiftMigration?: SwiftMigration;
  /** Linux: the GPU process failed under this Chromium, so launches start with the GPU off (gpu.ts). */
  gpuFailure?: GpuFailure;
}

const file = () => path.join(app.getPath("userData"), "settings.json");
let cache: Settings | null = null;
/** Changes made while the file could not be read: they join it once it can. */
let unsaved: Partial<Settings> = {};

/** What the file holds: `{}` for none, or a damaged one (kept as `.damaged`); null when it is there but could not be read. */
function load(): Settings | null {
  let text: string;
  try {
    text = readFileSync(file(), "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return {};
    console.warn("[cua-spaces] could not read settings:", error);
    return null;
  }
  try {
    const parsed: unknown = JSON.parse(text);
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) return parsed as Settings;
  } catch {
    // damaged: below
  }
  keepDamaged(file());
  return {};
}

export function readSettings(): Settings {
  if (cache) return cache;
  const loaded = load();
  // Not read this time: read again on the next call.
  if (!loaded) return unsaved;
  cache = { ...loaded, ...unsaved };
  unsaved = {};
  return cache;
}

export function writeSettings(patch: Partial<Settings>): void {
  const next = { ...readSettings(), ...patch };
  if (!cache) {
    // Saving now would replace settings nobody has seen.
    unsaved = next;
    return;
  }
  cache = next;
  try {
    mkdirSync(path.dirname(file()), { recursive: true });
    const tmp = `${file()}.${process.pid}.tmp`;
    writeFileSync(tmp, JSON.stringify(cache, null, 2));
    renameSync(tmp, file());
  } catch (error) {
    console.warn("[cua-spaces] could not save settings:", error);
  }
}
