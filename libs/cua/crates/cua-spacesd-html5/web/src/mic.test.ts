// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, describe, expect, it, vi } from "vitest";

import { MicUplink } from "./mic";

const grant = { trackId: 7, codec: "pcm" as const, sampleRate: 48000, channels: 1, frameMs: 20, bitrateKbps: 32, configEpoch: 1 };

afterEach(() => vi.unstubAllGlobals());

/** A microphone whose capture module loads as `addModule` says. */
function microphone(addModule: () => Promise<void>) {
  const track = { stop: vi.fn() };
  const close = vi.fn(async () => {});
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: async () => ({ getTracks: () => [track] }) } });
  vi.stubGlobal(
    "AudioContext",
    class {
      sampleRate = 48000;
      state = "running";
      audioWorklet = { addModule };
      close = close;
      resume = async () => {};
      createMediaStreamSource = () => ({ connect: () => {} });
    },
  );
  vi.stubGlobal(
    "AudioWorkletNode",
    class {
      port = {};
      disconnect = () => {};
    },
  );
  return { track, close };
}

describe("microphone uplink", () => {
  it("turns the microphone off when starting fails", async () => {
    const { track, close } = microphone(() => Promise.reject(new Error("no worklet")));
    const mic = new MicUplink(grant, () => true, () => {});
    await expect(mic.start()).rejects.toThrow("no worklet");
    expect(track.stop).toHaveBeenCalledOnce();
    expect(close).toHaveBeenCalledOnce();
  });

  it("turns the microphone off when stopped while starting", async () => {
    let loaded = () => {};
    const { track } = microphone(() => new Promise((resolve) => (loaded = resolve)));
    const control: unknown[] = [];
    const mic = new MicUplink(grant, () => true, (_type, payload) => control.push(payload));
    const started = mic.start();
    mic.stop(); // before the browser hands over the stream
    await vi.waitFor(() => expect(track.stop).toHaveBeenCalled());
    loaded();
    await started;
    expect(control).toEqual([{ track_id: 7, muted: true }]);
  });
});
