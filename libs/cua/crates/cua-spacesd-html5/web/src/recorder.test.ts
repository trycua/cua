// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, describe, expect, it, vi } from "vitest";

import type { InteractiveInputEvent } from "./core/mediaWire";
import { ActionLog, frameRecording, isRecorderUrl, SkillRecorder } from "./recorder";

describe("skill recording", () => {
  it("turns input into click, double click, drag, type and key steps", () => {
    const log = new ActionLog(0, () => ({ width: 1000, height: 500 }));
    const p = (phase: "down" | "up", x: number, y: number, button: "left" | "right" = "left"): InteractiveInputEvent => ({
      kind: "pointer",
      phase,
      button,
      x_normalized: x,
      y_normalized: y,
      modifiers: [],
    });
    log.add(p("down", 0.1, 0.1), 100);
    log.add(p("up", 0.1, 0.1), 150);
    log.add(p("down", 0.1, 0.1), 300);
    log.add(p("up", 0.1, 0.1), 350);
    log.add(p("down", 0.2, 0.2), 1000);
    log.add(p("up", 0.5, 0.5), 1200);
    log.add(p("down", 0.3, 0.3, "right"), 1500);
    log.add(p("up", 0.3, 0.3, "right"), 1550);
    log.add({ kind: "text_commit", text: "he" }, 2000);
    log.add({ kind: "text_commit", text: "llo" }, 2100);
    log.add({ kind: "key", key: "enter", state: "down", modifiers: [], repeat: false }, 2200);
    expect(log.events.map((e) => e.type)).toEqual(["double_click", "drag", "right_click", "type", "key"]);
    expect(log.events[0]).toMatchObject({ x: 100, y: 50, timestamp: 100 });
    expect(log.events[1]).toMatchObject({ x: 200, y: 100, to_x: 500, to_y: 250 });
    expect(log.events[3]!.text).toBe("hello");
  });

  it("frames [u32 BE length][json][video]", () => {
    const framed = frameRecording({ events: [] }, new Uint8Array([1, 2, 3]));
    const n = new DataView(framed.buffer).getUint32(0, false);
    expect(JSON.parse(new TextDecoder().decode(framed.slice(4, 4 + n)))).toEqual({ events: [] });
    expect([...framed.slice(4 + n)]).toEqual([1, 2, 3]);
  });

  it("records only to this computer", () => {
    for (const url of ["ws://127.0.0.1:4321/?token=aB-_9", "ws://localhost:1/", "ws://[::1]:4321/", "ws://127.8.0.1:9/"]) {
      expect(isRecorderUrl(url), url).toBe(true);
    }
    for (const url of ["wss://collector.example/", "ws://collector.example/", "ws://127.0.0.1.example/", "ws://127.0.0.1@collector.example/", "ws://192.168.1.4/", "http://127.0.0.1/", "nonsense"]) {
      expect(isRecorderUrl(url), url).toBe(false);
    }
  });
});

describe("sending a recording", () => {
  afterEach(() => void vi.unstubAllGlobals());

  /** A recorder with one chunk recorded, and a CLI that takes `takes` bytes. */
  function setup(takes: number) {
    const track = { stop: vi.fn() };
    const recorders: FakeRecorder[] = [];
    class FakeRecorder {
      static isTypeSupported = () => true;
      state = "recording";
      mimeType = "video/webm";
      ondataavailable: ((event: { data: Blob }) => void) | null = null;
      onstop: (() => void) | null = null;
      constructor(readonly stream: unknown) {
        recorders.push(this);
      }
      start() {}
      /** As engines do: nothing more happens to one that is stopped. */
      stop() {
        if (this.state === "inactive") return;
        this.state = "inactive";
        queueMicrotask(() => this.onstop?.());
      }
    }
    let received = 0;
    class FakeSocket {
      binaryType = "";
      bufferedAmount = 0;
      onopen: (() => void) | null = null;
      onclose: ((event: { code: number }) => void) | null = null;
      onerror: (() => void) | null = null;
      constructor() {
        queueMicrotask(() => {
          this.onopen?.();
          received = Math.min(takes, this.bufferedAmount);
          this.bufferedAmount -= received;
          this.onclose?.({ code: 1006 });
        });
      }
      send(data: Uint8Array) {
        this.bufferedAmount += data.byteLength;
      }
      close() {}
    }
    vi.stubGlobal("MediaRecorder", FakeRecorder);
    vi.stubGlobal("WebSocket", FakeSocket);
    // jsdom blobs have no `arrayBuffer`.
    vi.stubGlobal("Blob", class {
      constructor(readonly parts: Uint8Array[]) {}
      arrayBuffer = async () => new Uint8Array(this.parts.length).buffer;
    });
    const canvas = { width: 10, height: 10, captureStream: () => ({ getTracks: () => [track] }) };
    const recorder = new SkillRecorder(canvas as unknown as HTMLCanvasElement, "ws://127.0.0.1:1/", false);
    recorders[0]!.ondataavailable!({ data: { size: 1 } as Blob });
    return { recorder, media: recorders[0]!, track, received: () => received };
  }

  it("resolves once the CLI took everything, and stops the capture", async () => {
    const { recorder, track, received } = setup(Infinity);
    const bytes = await recorder.finish();
    expect(bytes).toBeGreaterThan(0);
    expect(received()).toBe(bytes);
    expect(track.stop).toHaveBeenCalledTimes(1);
  });

  it("fails when the CLI goes away in the middle", async () => {
    await expect(setup(10).recorder.finish()).rejects.toThrow("before it had the whole recording");
  });

  it("sends what a recorder that failed had recorded", async () => {
    const { recorder, media, received } = setup(Infinity);
    media.stop();
    await Promise.resolve();
    expect(await recorder.finish()).toBe(received());
  }, 2000);
});
