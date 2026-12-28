// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// A Space's live desktop (or one window) for the page's WebCodecs player
// (`spaces.openStream {spaceId, tier, windowId?, epoch?, activate?}`, only this host: the Mac app draws
// video natively): a media ticket from this app's daemon
// (`media-bridge.ts`), started when it isn't running. The video goes from
// the page straight to the daemon's loopback listener, never through IPC.
import { cuaHome } from "../model/daemon";
import { createStreamOpener, StreamUnavailableError, type Fetch } from "../media-bridge";
import type { BridgeContext } from "./context";
import { Failure, type Handlers } from "./host";

/** Maximum clipboard text size accepted by `ComputerService.SetClipboard` (1 MiB UTF-8). */
export const MAX_CLIPBOARD_TEXT_BYTES = 1024 * 1024;

/**
 * Whether a paste in the viewer sends this computer's clipboard under the
 * Space's clipboard setting (empty is the default, `viewing`). Matches the
 * macOS native viewer: `off` sends nothing and `ask` needs a prompt this
 * viewer does not have yet.
 */
export function pasteSendsClipboard(setting: string): boolean {
  const word = setting.trim().toLowerCase();
  return word === "" || word === "viewing";
}

interface ClipboardTrack {
  started: number;
  inFlight: number;
  newestLanded: number;
  newestText: string | null;
}

export function streamMethods({ supervisor, env, model, system }: BridgeContext): Handlers {
  const open = createStreamOpener({
    cuaHome: cuaHome(env),
    fetch: globalThis.fetch as unknown as Fetch,
    hasCua: async () => supervisor !== null,
    // Success is daemon.json appearing; the opener waits for it.
    startDaemon: async () => {
      await supervisor?.start();
    },
    testStreamUrl: env.CUA_SPACES_TEST_STREAM_URL || null,
  });
  const clipboardTracks = new Map<string, ClipboardTrack>();
  const trackOf = (spaceId: string): ClipboardTrack => {
    let track = clipboardTracks.get(spaceId);
    if (!track) {
      track = { started: 0, inFlight: 0, newestLanded: 0, newestText: null };
      clipboardTracks.set(spaceId, track);
    }
    return track;
  };
  const releaseTrack = (spaceId: string, track: ClipboardTrack) => {
    track.inFlight -= 1;
    // Drop the cached text once nothing else can land late (no lingering clipboard in memory).
    if (track.inFlight === 0) clipboardTracks.delete(spaceId);
  };
  const runWrite = async (
    spaceId: string,
    text: string,
    clipboardSetting: (id: string) => Promise<string>,
    setClipboard: (id: string, value: string) => Promise<void>,
    existing?: { track: ClipboardTrack; seq: number },
  ): Promise<boolean> => {
    const track = existing?.track ?? trackOf(spaceId);
    const seq = existing?.seq ?? ++track.started;
    if (!existing) track.inFlight += 1;
    let repair: { text: string; seq: number } | null = null;
    let ok = false;
    try {
      await setClipboard(spaceId, text);
      ok = true;
      if (seq >= track.newestLanded || track.newestText === null) {
        track.newestLanded = seq;
        track.newestText = text;
      } else {
        // An older write landed after a newer one (for example after the viewer's
        // wait expired): reserve the repair's sequence and hold the track before
        // releasing this write, so a newer paste cannot be overwritten by stale text.
        repair = { text: track.newestText, seq: ++track.started };
        track.inFlight += 1;
      }
    } catch {
      ok = false;
    } finally {
      releaseTrack(spaceId, track);
    }
    if (repair !== null) {
      const pending = repair;
      void (async () => {
        try {
          if (!pasteSendsClipboard(await clipboardSetting(spaceId)) || pending.seq < track.newestLanded) {
            releaseTrack(spaceId, track);
            return;
          }
          await runWrite(spaceId, pending.text, clipboardSetting, setClipboard, { track, seq: pending.seq });
        } catch {
          releaseTrack(spaceId, track);
        }
      })();
    }
    return ok;
  };
  return {
    "spaces.openStream": async (args) => {
      const { spaceId, tier, windowId, epoch, activate } = args;
      if (typeof spaceId !== "string" || spaceId === "") throw Failure.badArgs("spaceId: string");
      if (tier !== "tile" && tier !== "full") throw Failure.badArgs("tier: tile | full");
      if (windowId !== undefined && (typeof windowId !== "string" || windowId === "")) throw Failure.badArgs("windowId: string");
      if (epoch !== undefined && (typeof epoch !== "number" || !Number.isInteger(epoch) || epoch < 0)) throw Failure.badArgs("epoch: number");
      try {
        const ticket = await open({ spaceId, tier, windowId, epoch, activate: activate === true });
        // A viewer opening is the `space_open_viewer` usage event the SwiftUI and Tauri apps record; this host
        // recorded none, so the daily report's viewer count fell to zero from 0.9.0. The grid's tiles are not viewers.
        if (tier === "full" && !epoch) {
          try {
            model.recordFeature("space_open_viewer");
          } catch {
            // Telemetry never fails a stream.
          }
        }
        return ticket;
      } catch (error) {
        if (error instanceof StreamUnavailableError) throw Failure.unsupported(error.message);
        throw error;
      }
    },
    "spaces.pasteClipboard": async (args) => {
      const { spaceId } = args;
      if (typeof spaceId !== "string" || spaceId === "") throw Failure.badArgs("spaceId: string");
      const backend = model?.backend;
      if (!backend?.clipboardSetting || !backend?.setClipboard || !system?.readClipboard) return { sent: false };
      let setting: string;
      try {
        setting = await backend.clipboardSetting(spaceId);
      } catch {
        return { sent: false };
      }
      if (!pasteSendsClipboard(setting)) return { sent: false };
      let text: string | null;
      try {
        text = await system.readClipboard();
      } catch {
        return { sent: false };
      }
      if (!text || new TextEncoder().encode(text).byteLength > MAX_CLIPBOARD_TEXT_BYTES) return { sent: false };
      const sent = await runWrite(
        spaceId,
        text,
        (id) => backend.clipboardSetting!(id),
        (id, value) => backend.setClipboard!(id, value),
      );
      return { sent };
    },
  };
}
