// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, describe, expect, it, vi } from "vitest";

import { AudioPlayer, MAX_AUDIO_TRACKS, pcmS16leToPlanes } from "./audio";

describe("pcmS16leToPlanes", () => {
  it("de-interleaves s16le into planar floats", () => {
    // Two frames, stereo: (L=16384, R=-32768), (L=0, R=32767).
    const bytes = new Uint8Array(8);
    const view = new DataView(bytes.buffer);
    view.setInt16(0, 16384, true);
    view.setInt16(2, -32768, true);
    view.setInt16(4, 0, true);
    view.setInt16(6, 32767, true);
    const planes = pcmS16leToPlanes(bytes, 2, 2)!;
    expect(planes).toHaveLength(2);
    expect([...planes[0]!]).toEqual([0.5, 0]);
    expect(planes[1]![0]).toBe(-1);
    expect(planes[1]![1]).toBeCloseTo(32767 / 32768);
  });

  it("drops a payload whose length does not match (§12.2)", () => {
    expect(pcmS16leToPlanes(new Uint8Array(6), 2, 2)).toBeNull();
    expect(pcmS16leToPlanes(new Uint8Array(0), 0, 0)).toBeNull();
  });
});

describe("AudioPlayer without WebAudio (jsdom)", () => {
  it("counts packets, loss and late packets per track and never throws", () => {
    const player = new AudioPlayer();
    player.configure({
      track_id: 3,
      config_epoch: 1,
      direction: "down",
      codec: "pcm_s16le",
      sample_rate_hz: 48_000,
      channels: 1,
      frame_ms: 20,
    });
    const header = (sequence: number, configEpoch = 1) => ({
      flags: 0,
      discontinuity: false,
      dtx: false,
      trackId: 3,
      sequence,
      ptsUs: sequence * 20_000,
      frameSamples: 960,
      configEpoch,
    });
    const pcm = new Uint8Array(960 * 2);
    player.packet(header(10), pcm);
    player.packet(header(11), pcm);
    player.packet(header(14), pcm); // 2 lost
    player.packet(header(12), pcm); // late: dropped
    player.packet(header(15, 0), pcm); // stale config epoch: dropped
    player.packet({ ...header(16), trackId: 9 }, pcm); // unknown track: dropped
    const [stats] = player.stats();
    expect(stats).toMatchObject({ trackId: 3, packets: 3, lost: 2, late: 1, concealed: 2 });
    expect(stats!.bufferTargetMs).toBeGreaterThanOrEqual(20);
    player.close();
  });

  it.each([
    ["continues after audio the server dropped", 21],
    ["continues when the track restarts behind its last sequence", 3],
  ])("%s, without adding silence", (_name, sequence) => {
    const player = new AudioPlayer();
    player.configure({
      track_id: 3,
      config_epoch: 1,
      direction: "down",
      codec: "pcm_s16le",
      sample_rate_hz: 48_000,
      channels: 1,
      frame_ms: 20,
    });
    const send = (sequence: number, ptsUs: number, discontinuity = false) =>
      player.packet(
        { flags: 0, discontinuity, dtx: false, trackId: 3, sequence, ptsUs, frameSamples: 960, configEpoch: 1 },
        new Uint8Array(960 * 2),
      );
    send(10, 200_000);
    send(sequence, 420_000, true);
    send(sequence + 1, 440_000);
    expect(player.stats()[0]).toMatchObject({ packets: 3, decoded: 3, lost: 0, late: 0, concealed: 0 });
    // A late packet stays late, whatever its flag says.
    send(sequence, 420_000, true);
    expect(player.stats()[0]).toMatchObject({ packets: 3, late: 1 });
    player.close();
  });

  it("ignores uplink configs (the downlink player only plays down tracks)", () => {
    const player = new AudioPlayer();
    player.configure({
      track_id: 2,
      config_epoch: 0,
      direction: "up",
      codec: "opus",
      sample_rate_hz: 48_000,
      channels: 1,
      frame_ms: 20,
    });
    expect(player.stats()).toEqual([]);
  });
});

describe("AudioPlayer with WebAudio", () => {
  const config = {
    track_id: 3,
    config_epoch: 1,
    direction: "down",
    codec: "pcm_s16le",
    sample_rate_hz: 48_000,
    channels: 2,
    frame_ms: 20,
  };

  afterEach(() => vi.unstubAllGlobals());

  /** Runs the real worklet processor behind each AudioWorkletNode. */
  async function webAudio() {
    const processors: Array<{ process(inputs: unknown[], outputs: Float32Array[][]): boolean }> = [];
    let Processor!: new () => (typeof processors)[number];
    vi.stubGlobal("sampleRate", 48_000);
    vi.stubGlobal(
      "AudioWorkletProcessor",
      class {
        port = { onmessage: null, postMessage: () => {} };
      },
    );
    vi.stubGlobal("registerProcessor", (_name: string, registered: typeof Processor) => (Processor = registered));
    vi.resetModules();
    // @ts-expect-error a plain script: it only registers its processor
    await import("./audioWorklet.js");
    vi.stubGlobal(
      "AudioContext",
      class {
        audioWorklet = { addModule: async () => {} };
        destination = {};
        resume = async () => {};
        close = async () => {};
      },
    );
    vi.stubGlobal(
      "AudioWorkletNode",
      class {
        port: { onmessage: unknown; postMessage: (data: unknown) => void };
        constructor() {
          const processor = new Processor() as (typeof processors)[number] & { port: { onmessage(event: { data: unknown }): void } };
          processors.push(processor);
          this.port = { onmessage: null, postMessage: (data) => processor.port.onmessage({ data }) };
        }
        connect() {}
        disconnect() {}
      },
    );
    const alive = () => processors.map((p) => p.process([], [[new Float32Array(128), new Float32Array(128)]]));
    return { alive };
  }

  it("ends the processor of a track that is replaced or closed", async () => {
    const { alive } = await webAudio();
    const player = new AudioPlayer();
    player.configure(config);
    await vi.waitFor(() => expect(alive()).toEqual([true]));
    player.configure({ ...config, config_epoch: 2 });
    await vi.waitFor(() => expect(alive()).toEqual([false, true]));
    player.close();
    expect(alive()).toEqual([false, false]);
  });
});

describe("AudioPlayer Opus decoder", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it.each(["reports an error", "throws"])("plays on after the decoder %s", (how) => {
    vi.useFakeTimers();
    const decoders: Array<{ decoded: number; closed: boolean; fail: () => void; broken: boolean }> = [];
    vi.stubGlobal("AudioContext", class {
      audioWorklet = { addModule: () => new Promise(() => {}) };
      close = async () => {};
    });
    vi.stubGlobal("AudioWorkletNode", class {});
    vi.stubGlobal("EncodedAudioChunk", class {});
    vi.stubGlobal(
      "AudioDecoder",
      class {
        decoded = 0;
        closed = false;
        broken = false;
        fail: () => void;
        constructor(init: { error: () => void }) {
          this.fail = init.error;
          decoders.push(this);
        }
        configure() {}
        decode() {
          if (this.broken) throw new Error("broken");
          this.decoded += 1;
        }
        close() {
          this.closed = true;
        }
      },
    );
    const player = new AudioPlayer();
    player.configure({ track_id: 3, config_epoch: 1, direction: "down", codec: "opus", sample_rate_hz: 48_000, channels: 2, frame_ms: 20 });
    let sequence = 0;
    const packets = (count: number) => {
      for (let i = 0; i < count; i++) {
        vi.advanceTimersByTime(20);
        sequence += 1;
        player.packet(
          { flags: 0, discontinuity: false, dtx: false, trackId: 3, sequence, ptsUs: sequence * 20_000, frameSamples: 960, configEpoch: 1 },
          new Uint8Array(8),
        );
      }
    };
    packets(5);
    expect(decoders.map((d) => d.decoded)).toEqual([5]);
    if (how === "throws") {
      decoders[0]!.broken = true;
      packets(1);
      expect(decoders[0]!.closed).toBe(true);
    } else {
      decoders[0]!.fail();
    }
    packets(60);
    expect(decoders).toHaveLength(2);
    expect(decoders[1]!.decoded).toBeGreaterThan(0);
    // One that fails every time is not reopened for every packet.
    for (let i = 0; i < 100; i++) {
      decoders.at(-1)!.fail();
      packets(1);
    }
    expect(decoders.length).toBeLessThanOrEqual(4);
    player.close();
  });
});

describe("AudioPlayer limits", () => {
  const config = (track_id: number, config_epoch = 1) => ({
    track_id,
    config_epoch,
    direction: "down",
    codec: "opus",
    sample_rate_hz: 48_000,
    channels: 2,
    frame_ms: 20,
  });

  it("holds a bounded number of tracks", () => {
    const player = new AudioPlayer();
    for (let id = 0; id < 1000; id++) player.configure(config(id));
    const ids = () => player.stats().map((t) => t.trackId);
    expect(ids()).toHaveLength(MAX_AUDIO_TRACKS);
    // A track that exists can still change, and one that ends makes room.
    player.configure(config(7, 2));
    expect(ids()).toContain(7);
    player.configure(config(999));
    expect(ids()).not.toContain(999);
    player.trackState(7, "ended");
    player.configure(config(999));
    expect(ids()).toContain(999);
    expect(ids()).toHaveLength(MAX_AUDIO_TRACKS);
    player.close();
  });

  it.each([
    [5760, 9],
    [5761, 0],
    [65_535, 0],
  ])("after a loss, frames of %s samples conceal %s packets", (frameSamples, concealed) => {
    const player = new AudioPlayer();
    player.configure(config(3));
    for (const sequence of [1, 11]) {
      player.packet(
        { flags: 0, discontinuity: false, dtx: false, trackId: 3, sequence, ptsUs: sequence * 120_000, frameSamples, configEpoch: 1 },
        new Uint8Array(8),
      );
    }
    expect(player.stats()[0]).toMatchObject({ packets: 2, lost: 9, concealed });
    player.close();
  });
});

describe("AudioPlayer channel count", () => {
  it.each([0, -1, 1.5, 9, 4_000_000_000, undefined])("ignores a track of %s channels", (channels) => {
    const player = new AudioPlayer();
    player.configure({
      track_id: 3,
      config_epoch: 1,
      direction: "down",
      codec: "pcm_s16le",
      sample_rate_hz: 48_000,
      channels: channels as number,
      frame_ms: 20,
    });
    expect(player.stats()).toEqual([]);
  });
});
