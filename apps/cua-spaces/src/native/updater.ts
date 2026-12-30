// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * In-app auto-update. On portal launch we quietly ask the release feed whether a
 * newer signed build exists and download it. Nothing is installed and nothing
 * restarts until the user presses Restart to update, in any window: a restart
 * ends their streams and transfers. Everything is dynamically imported so the
 * browser/test builds (no Tauri, no plugins) simply no-op.
 *
 * Only the portal may update the app (capabilities/default.json), so the
 * other windows follow it over events (`state/appUpdate.ts`).
 *
 * The feed + signature are configured in `tauri.conf.json` under
 * `plugins.updater` (endpoint + pubkey); CI signs each release with the matching
 * private key (TAURI_SIGNING_PRIVATE_KEY).
 */
import type { Update } from "@tauri-apps/plugin-updater";

import { telemetryBridge, type TelemetryBridge } from "./telemetry";

/** Portal to every window: an `AppUpdate`. */
export const UPDATE_STATUS_EVENT = "app-update:status";
/** Any window to the portal: say the status again (it opened later). */
export const UPDATE_QUERY_EVENT = "app-update:query";
/** Any window to the portal: the user pressed Restart to update. */
export const UPDATE_RESTART_EVENT = "app-update:restart";

/** A downloaded update. */
export interface AppUpdate {
  version: string;
  phase: "ready" | "installing" | "failed";
}

type Action = "checked" | "found" | "not_found" | "installed" | "failed";

export async function checkForUpdateSilently(telemetry: TelemetryBridge = telemetryBridge()): Promise<void> {
  // Whether people update: a check, what it found, the install (fixed
  // words; this updater has one feed, the stable channel).
  const record = (action: Action) =>
    telemetry.recordSignals([{ type: "app-update", action, channel: "stable", trigger: "background" }]);
  let checked = false;
  try {
    const { check } = await import("@tauri-apps/plugin-updater");
    const update = await check();
    checked = true;
    record("checked");
    if (!update) {
      record("not_found");
      return;
    }
    record("found");
    await update.download();
    await offerRestart(update, record);
  } catch {
    // No updater (browser/dev), offline, or an unconfigured feed: never block
    // startup on it. Only a failure after a check is an update failure.
    if (checked) record("failed");
  }
}

/** Tells every window the update is ready, and installs it when one asks. */
async function offerRestart(update: Update, record: (action: Action) => void): Promise<void> {
  const { emit, listen } = await import("@tauri-apps/api/event");
  let phase: AppUpdate["phase"] = "ready";
  let installed = false;
  const publish = () => emit(UPDATE_STATUS_EVENT, { version: update.version, phase } satisfies AppUpdate);
  const restart = async () => {
    if (phase === "installing") return;
    phase = "installing";
    await publish();
    try {
      if (!installed) {
        // On Windows the installer quits the app here and opens the new one.
        await update.install();
        installed = true;
        record("installed");
      }
      const { relaunch } = await import("@tauri-apps/plugin-process");
      await relaunch();
    } catch (error) {
      console.error("[Cua Spaces] update failed", error);
      record("failed");
      phase = "failed";
      await publish();
    }
  };
  await listen(UPDATE_QUERY_EVENT, () => void publish());
  await listen(UPDATE_RESTART_EVENT, () => void restart());
  await publish();
}
