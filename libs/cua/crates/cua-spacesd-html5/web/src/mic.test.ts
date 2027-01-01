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
  let capture = () => {};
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
      port: { onmessage?: (event: { data: { planes: Float32Array[] } }) => void } = {};
      disconnect = () => {};
      constructor() {
        capture = () => this.port.onmessage?.({ data: { planes: [new Float32Array(960)] } });
      }
    },
  );
  return { track, close, capture: () => capture() };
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

  it.each([
    ["no frame length", { frameMs: 0 }],
    ["frames shorter than a sample", { frameMs: 0.001 }],
    ["frames of days", { frameMs: 4_000_000_000 }],
    ["no channels", { channels: 0 }],
    ["no sample rate", { sampleRate: 0 }],
  ])("refuses a grant with %s before opening the microphone", async (_name, bad) => {
    const { track } = microphone(async () => {});
    const getUserMedia = vi.spyOn(navigator.mediaDevices, "getUserMedia");
    const mic = new MicUplink({ ...grant, ...bad }, () => true, () => {});
    await expect(mic.start()).rejects.toThrow("unusable microphone settings");
    expect(getUserMedia).not.toHaveBeenCalled();
    expect(track.stop).not.toHaveBeenCalled();
  });

  describe("encoder", () => {
    /** Encoders that send one 3-byte packet per frame until they fail. */
    function encoders() {
      const opened: Array<{ state: string; fail: () => void }> = [];
      vi.stubGlobal(
        "AudioEncoder",
        class {
          state = "configured";
          fail: () => void;
          constructor(private readonly init: { output: (chunk: unknown) => void; error: (e: Error) => void }) {
            this.fail = () => {
              this.state = "closed";
              init.error(new Error("encoder failed"));
            };
            opened.push(this);
          }
          configure() {}
          encode() {
            this.init.output({ byteLength: 3, duration: 20_000, copyTo: () => {} });
          }
          close() {
            this.state = "closed";
          }
        },
      );
      vi.stubGlobal("AudioData", class {
        close() {}
      });
      return opened;
    }

    it("sends again after the encoder failed", async () => {
      const opened = encoders();
      const { capture } = microphone(async () => {});
      let now = 5_000;
      vi.spyOn(performance, "now").mockImplementation(() => now);
      try {
        const mic = new MicUplink({ ...grant, codec: "opus" }, () => true, () => {});
        await mic.start();
        capture();
        expect(mic.packetsSent).toBe(1);
        opened[0]!.fail();
        for (let i = 0; i < 60; i++) {
          now += 20;
          capture();
        }
        expect(opened).toHaveLength(2);
        expect(mic.packetsSent).toBeGreaterThan(1);
        mic.stop();
      } finally {
        vi.restoreAllMocks();
      }
    });

    it("follows the encoding from PCM to Opus and back", async () => {
      const opened = encoders();
      const { capture } = microphone(async () => {});
      const sizes: number[] = [];
      const mic = new MicUplink(grant, (packet) => sizes.push(packet.byteLength) > 0, () => {});
      await mic.start();
      capture();
      mic.reconfigure({ ...grant, codec: "opus", configEpoch: 2 });
      capture();
      mic.reconfigure({ ...grant, configEpoch: 3 });
      capture();
      expect(sizes).toHaveLength(3);
      expect(sizes[0]! - sizes[1]!).toBe(960 * 2 - 3);
      expect(sizes[2]).toBe(sizes[0]);
      expect(opened.map((e) => e.state)).toEqual(["closed"]);
      mic.stop();
    });
  });
});
