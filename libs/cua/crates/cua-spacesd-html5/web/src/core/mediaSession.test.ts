// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { commandAsControl, DEFAULT_PASTE_WAIT_MS, isPasteShortcut, MediaSession, type FrameTiming, type MediaSessionOptions, type MediaStatus } from "./mediaSession";
import { encodeAudioPacket, encodeVideoPacket, type VideoDescriptor } from "./mediaWire";

/**
 * In-memory WebSocket stand-in. Records every socket the session opens and
 * every text frame it sends; tests drive server frames and closes back.
 */
class MockSocket {
  static OPEN = 1;
  static CLOSED = 3;
  static all: MockSocket[] = [];
  readyState = MockSocket.OPEN;
  binaryType = "";
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  readonly sent: Array<{ type: string; payload?: Record<string, unknown> }> = [];
  constructor(
    public readonly url: string,
    public readonly protocols?: string[],
  ) {
    MockSocket.all.push(this);
  }
  send(data: string): void {
    this.sent.push(JSON.parse(data));
  }
  close(): void {
    this.readyState = MockSocket.CLOSED;
  }
  server(type: string, payload?: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ type, payload }) });
  }
  binary(buffer: ArrayBuffer): void {
    this.onmessage?.({ data: buffer });
  }
  drop(code: number): void {
    this.readyState = MockSocket.CLOSED;
    this.onclose?.({ code });
  }
  of(type: string) {
    return this.sent.filter((m) => m.type === type);
  }
  static get last(): MockSocket {
    return MockSocket.all[MockSocket.all.length - 1]!;
  }
}

const KEYFRAME = new Uint8Array([0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0xff]);
const DELTA = new Uint8Array([0, 0, 0, 1, 0x41, 0x9a, 0x00]);

function frame(overrides: Partial<VideoDescriptor>, payload: Uint8Array): ArrayBuffer {
  return encodeVideoPacket(
    {
      session_id: "m-1",
      sequence: 900_001,
      geometry_epoch: 1,
      codec_epoch: 1,
      width_px: 800,
      height_px: 600,
      capture_timestamp_us: 1_000,
      codec: "h264",
      keyframe: false,
      ...overrides,
    },
    payload,
  );
}

type DecoderEntry = {
  configured: boolean;
  closed: boolean;
  decoded: number;
  fail: () => void;
  config?: Record<string, unknown>;
  /** Hands out a decoded frame for the chunk with this timestamp. */
  emit: (timestamp: number) => void;
};
let decoders: DecoderEntry[];
const saved: Record<string, unknown> = {};

beforeEach(() => {
  vi.useFakeTimers();
  MockSocket.all = [];
  for (const k of ["WebSocket", "VideoDecoder", "EncodedVideoChunk"]) saved[k] = (globalThis as Record<string, unknown>)[k];
  (globalThis as Record<string, unknown>).WebSocket = MockSocket;
  decoders = [];
  (globalThis as Record<string, unknown>).VideoDecoder = class {
    state = "configured";
    decodeQueueSize = 0;
    private readonly entry: DecoderEntry = { configured: false, closed: false, decoded: 0, fail: () => {}, emit: () => {} };
    constructor(init: { error: () => void; output: (frame: unknown) => void }) {
      this.entry.fail = () => init.error();
      this.entry.emit = (timestamp) => init.output({ timestamp, displayWidth: 800, displayHeight: 600, close() {} });
      decoders.push(this.entry);
    }
    configure(config: Record<string, unknown>) {
      this.entry.configured = true;
      this.entry.config = config;
    }
    decode() {
      this.entry.decoded += 1;
    }
    close() {
      this.entry.closed = true;
      this.state = "closed";
    }
  };
  (globalThis as Record<string, unknown>).EncodedVideoChunk = class {
    constructor(public readonly init: unknown) {}
  };
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null as unknown as CanvasRenderingContext2D);
});

afterEach(() => {
  for (const [k, v] of Object.entries(saved)) (globalThis as Record<string, unknown>)[k] = v;
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function start(overrides: Partial<MediaSessionOptions> = {}) {
  const statuses: Array<[MediaStatus, string | undefined]> = [];
  const canvas = document.createElement("canvas");
  const session = new MediaSession({
    canvas,
    ticket: { wsUrl: "ws://10.0.0.5:3211/media?ticket=t1", ticketExpiresAt: "2999-01-01T00:00:00Z" },
    interactive: true,
    audio: false,
    onStatus: (s, d) => statuses.push([s, d]),
    ...overrides,
  });
  session.start();
  return { session, canvas, statuses, socket: MockSocket.last };
}

function handshake(socket: MockSocket, extra: Record<string, unknown> = {}) {
  socket.server("hello", {
    protocol: "rcdp",
    versions: [2],
    selected_version: 2,
    capabilities: ["input.interactive.v2", "desktop.v1", "keyframe_on_attach.v1", "audio.v1"],
  });
  socket.server("session_opened", {
    session_id: "m-1",
    target: { kind: "display", display_id: "primary" },
    geometry: { width_px: 1280, height_px: 800, scale_factor: 1 },
    geometry_epoch: 1,
    codec: "h264",
    policy: "allow_activation",
    geometry_control: "observe_only",
    ...extra,
  });
}

describe("MediaSession attach + handshake", () => {
  it("attaches the ticketed URL with the rcdp.v2 subprotocol and never speaks first", () => {
    const { socket, session, canvas, statuses } = start();
    expect(socket.url).toBe("ws://10.0.0.5:3211/media?ticket=t1");
    expect(socket.protocols).toEqual(["rcdp.v2"]);
    expect(socket.sent).toHaveLength(0);
    handshake(socket);
    expect(session.id).toBe("m-1");
    expect(session.serverCapabilities).toContain("keyframe_on_attach.v1");
    expect(statuses.at(-1)?.[0]).toBe("streaming");
    expect([canvas.width, canvas.height]).toEqual([1280, 800]);
    // No authenticate, no hello, no open_session: v2 is server-first.
    expect(socket.sent).toHaveLength(0);
    session.stop();
  });

  it("follows lifecycle geometry_changed as the authoritative frame size", () => {
    const onGeometry = vi.fn();
    const { socket, canvas } = start({ onGeometry });
    handshake(socket);
    socket.server("lifecycle", {
      session_id: "m-1",
      event: { kind: "geometry_changed", geometry_epoch: 2, geometry: { width_px: 640, height_px: 400, scale_factor: 1 } },
    });
    expect(onGeometry).toHaveBeenLastCalledWith(640, 400);
    expect([canvas.width, canvas.height]).toEqual([640, 400]);
  });
});

describe("MediaSession video (keyframe on attach, epochs)", () => {
  it("decodes from the first packet (a keyframe) whatever its sequence, without asking", () => {
    const { socket, session } = start();
    handshake(socket);
    socket.binary(frame({ keyframe: true, sequence: 3_000_000_000 }, KEYFRAME));
    socket.binary(frame({ sequence: 3_000_000_004, capture_timestamp_us: 2_000 }, DELTA));
    expect(decoders).toHaveLength(1);
    expect(decoders[0]!.decoded).toBe(2);
    expect(socket.of("request_keyframe")).toHaveLength(0);
    expect(session.lastFrameSequence).toBe(3_000_000_004);
  });

  it("rebuilds the decoder on a codec_epoch change from the next keyframe", () => {
    const { socket } = start();
    handshake(socket);
    socket.binary(frame({ keyframe: true }, KEYFRAME));
    socket.binary(frame({ codec_epoch: 2, sequence: 900_002 }, DELTA)); // no IDR yet
    expect(socket.of("request_keyframe")).toHaveLength(1);
    socket.binary(frame({ codec_epoch: 2, keyframe: true, sequence: 900_003 }, KEYFRAME));
    expect(decoders).toHaveLength(2);
    expect(decoders[0]!.closed).toBe(true);
    expect(decoders[1]!.decoded).toBe(1);
  });

  it("drops a failed decoder, asks for an IDR (throttled to 1/s) and rebuilds", () => {
    const { socket } = start();
    handshake(socket);
    socket.binary(frame({ keyframe: true }, KEYFRAME));
    decoders[0]!.fail();
    expect(decoders[0]!.closed).toBe(true);
    for (let i = 0; i < 5; i++) socket.binary(frame({ sequence: 900_010 + i }, DELTA));
    expect(socket.of("request_keyframe")).toHaveLength(1);
    expect(socket.of("request_keyframe")[0]!.payload).toEqual({ session_id: "m-1" });
    vi.advanceTimersByTime(1_100);
    socket.binary(frame({ sequence: 900_020 }, DELTA));
    expect(socket.of("request_keyframe")).toHaveLength(2);
    socket.binary(frame({ keyframe: true, sequence: 900_021 }, KEYFRAME));
    expect(decoders).toHaveLength(2);
  });

  it("ignores frames for another session and tolerates audio with audio off", () => {
    const { socket } = start();
    handshake(socket);
    socket.binary(frame({ keyframe: true, session_id: "other" }, KEYFRAME));
    socket.binary(encodeAudioPacket({ trackId: 1, sequence: 1, ptsUs: 0, frameSamples: 960, configEpoch: 0 }, new Uint8Array(8)));
    expect(decoders).toHaveLength(0);
  });
});

describe("MediaSession interactive input (§6)", () => {
  it("batches events under the session id with an adopted base, then continues contiguously", async () => {
    const { socket, session } = start();
    handshake(socket);
    session.queueInput({ kind: "text_commit", text: "h" });
    session.queueInput({ kind: "text_commit", text: "i" });
    session.queueInput({ kind: "key", key: "enter", state: "down", modifiers: [], repeat: false });
    await Promise.resolve();
    const [first] = socket.of("interactive_input");
    expect(first!.payload!.session_id).toBe("m-1");
    const base = first!.payload!.first_sequence as number;
    expect(base).toBeGreaterThan(0);
    expect((first!.payload!.events as unknown[]).length).toBe(2); // "hi" coalesced + enter
    session.queueInput({ kind: "text_commit", text: "!" });
    await Promise.resolve();
    expect(socket.of("interactive_input")[1]!.payload!.first_sequence).toBe(base + 2);
  });

  it("sends long text in batches the server accepts", async () => {
    const { socket, session } = start();
    handshake(socket);
    // Three and four bytes a character: the limit falls inside one.
    const text = "€".repeat(50_000) + "😀".repeat(20_000);
    session.queueInput({ kind: "text_commit", text: "a" });
    session.queueInput({ kind: "text_commit", text });
    session.queueInput({ kind: "key", key: "enter", state: "down", modifiers: [], repeat: false });
    await Promise.resolve();
    const batches = socket.of("interactive_input").map((m) => m.payload as { first_sequence: number; events: Array<{ text?: string }> });
    let sequence = batches[0]!.first_sequence;
    for (const { first_sequence, events } of batches) {
      expect(first_sequence).toBe(sequence);
      sequence += events.length;
      const bytes = events.reduce((sum, e) => sum + new TextEncoder().encode(e.text).byteLength, 0);
      expect(bytes).toBeLessThanOrEqual(64 * 1024);
      expect(events.length).toBeLessThanOrEqual(256);
    }
    expect(batches.flatMap((b) => b.events.map((e) => e.text ?? "")).join("") === `a${text}`).toBe(true);
  });

  it("re-syncs to expected_sequence after input_sequence_gap", async () => {
    const { socket, session } = start();
    handshake(socket);
    socket.server("error", { code: "input_sequence_gap", message: "gap", expected_sequence: 77 });
    session.queueInput({ kind: "text_commit", text: "x" });
    await Promise.resolve();
    expect(socket.of("interactive_input")[0]!.payload!.first_sequence).toBe(77);
  });

  it("maps pointer positions over the video, not the letterboxed canvas box", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    // A 1280x800 desktop in a 956x284 box under `object-fit: contain`: the video is 454.4 wide, centred.
    canvas.width = 1280;
    canvas.height = 800;
    vi.spyOn(window, "getComputedStyle").mockReturnValue({ objectFit: "contain" } as CSSStyleDeclaration);
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue({ left: 593, top: 323, width: 956, height: 284, right: 1549, bottom: 607, x: 593, y: 323, toJSON: () => ({}) });
    const press = (clientX: number, clientY: number) => canvas.dispatchEvent(new MouseEvent("pointerdown", { clientX, clientY, button: 0 }));
    press(1071, 465); // the middle of the box
    press(843.8 + 454.4 * 0.25, 323 + 284 * 0.5); // a quarter of the way across the video
    press(700, 323); // in the left bar: pinned to the video's left edge
    await Promise.resolve();
    const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<{ x_normalized: number; y_normalized: number }>);
    expect(events).toHaveLength(3);
    expect(events[0]!.x_normalized).toBeCloseTo(0.5, 2);
    expect(events[0]!.y_normalized).toBeCloseTo(0.5, 2);
    expect(events[1]!.x_normalized).toBeCloseTo(0.25, 2);
    expect(events[2]!.x_normalized).toBe(0);
  });

  it("sends no input on a view_only session or a non-interactive one", async () => {
    const viewOnly = start();
    handshake(viewOnly.socket, { policy: "view_only" });
    viewOnly.session.queueInput({ kind: "text_commit", text: "x" });
    await Promise.resolve();
    expect(viewOnly.socket.of("interactive_input")).toHaveLength(0);

    const pip = start({ interactive: false });
    handshake(pip.socket);
    pip.session.queueInput({ kind: "text_commit", text: "x" });
    await Promise.resolve();
    expect(pip.socket.of("interactive_input")).toHaveLength(0);
  });

  it("sends set_window_geometry only with a bidirectional grant, revisions increasing", () => {
    const observe = start();
    handshake(observe.socket);
    expect(observe.session.setWindowGeometry(800, 600)).toBe(false);

    const owner = start();
    handshake(owner.socket, { geometry_control: "bidirectional" });
    expect(owner.session.setWindowGeometry(800, 600)).toBe(true);
    owner.session.setWindowGeometry(820, 610);
    const sent = owner.socket.of("set_window_geometry").map((m) => m.payload!.revision);
    expect(sent).toEqual([1, 2]);
  });
});

describe("MediaSession disconnects and tickets (§2, §10)", () => {
  it("re-attaches with the SAME ticket after a network drop while it is valid", () => {
    const reopen = vi.fn();
    const { socket, statuses } = start({ reopen });
    handshake(socket);
    socket.drop(1006);
    expect(statuses.at(-1)?.[0]).toBe("reconnecting");
    vi.advanceTimersByTime(1_600);
    expect(MockSocket.all).toHaveLength(2);
    expect(MockSocket.last.url).toBe("ws://10.0.0.5:3211/media?ticket=t1");
    expect(reopen).not.toHaveBeenCalled();
  });

  it("mints a new ticket on 4401 and on expiry", async () => {
    const reopen = vi.fn(async () => ({ wsUrl: "ws://10.0.0.5:3211/media?ticket=t2" }));
    const { socket } = start({ reopen });
    handshake(socket);
    socket.drop(4401);
    await vi.advanceTimersByTimeAsync(1_600);
    expect(reopen).toHaveBeenCalledTimes(1);
    expect(MockSocket.last.url).toBe("ws://10.0.0.5:3211/media?ticket=t2");

    const expired = start({
      reopen,
      ticket: { wsUrl: "ws://h/media?ticket=old", ticketExpiresAt: "2000-01-01T00:00:00Z" },
    });
    expired.socket.drop(1006);
    await vi.advanceTimersByTimeAsync(1_600);
    expect(reopen).toHaveBeenCalledTimes(2);
  });

  it("ends for good on 4404 / 4410 and does not reconnect", () => {
    const onGone = vi.fn();
    const { socket, statuses } = start({ onGone });
    handshake(socket);
    socket.drop(4410);
    vi.advanceTimersByTime(10_000);
    expect(MockSocket.all).toHaveLength(1);
    expect(statuses.at(-1)?.[0]).toBe("ended");
    expect(onGone).toHaveBeenCalledWith("the window is gone");
  });

  it("ends a borrowed ticket (no reopen) instead of minting one", async () => {
    const onGone = vi.fn();
    const { socket } = start({ onGone, reopen: undefined });
    socket.drop(4401);
    await vi.advanceTimersByTimeAsync(1_600);
    expect(onGone).toHaveBeenCalledWith("ticket expired");
    expect(MockSocket.all).toHaveLength(1);
  });

  it("gives up after a bounded number of failed attaches", async () => {
    const { socket, statuses } = start();
    socket.drop(1006);
    for (let i = 0; i < 25; i++) {
      await vi.advanceTimersByTimeAsync(1_600);
      MockSocket.last.drop(1006);
    }
    expect(statuses.at(-1)?.[0]).toBe("failed");
    expect(MockSocket.all.length).toBeLessThanOrEqual(22);
  });

  describe("once the stream is over", () => {
    const ends: Array<[string, (socket: MockSocket, session: MediaSession) => void | Promise<void>]> = [
      ["target closed", (s) => s.server("lifecycle", { session_id: "m-1", event: { kind: "closed" } })],
      ["session closed (4404)", (s) => s.drop(4404)],
      ["normal close (1000)", (s) => s.drop(1000)],
      [
        "ticket expired",
        async (s) => {
          s.drop(4401);
          await vi.advanceTimersByTimeAsync(1_600);
        },
      ],
      [
        "attaches failed",
        async (s) => {
          s.drop(1006);
          for (let i = 0; i < 25; i++) {
            await vi.advanceTimersByTimeAsync(1_600);
            MockSocket.last.drop(1006);
          }
        },
      ],
      ["stopped", (_s, session) => session.stop()],
    ];
    it.each(ends)("lets go of the video and audio decoders: %s", async (_name, end) => {
      const contexts: Array<{ closed: boolean }> = [];
      vi.stubGlobal(
        "AudioContext",
        class {
          closed = false;
          audioWorklet = { addModule: () => new Promise(() => {}) };
          resume = async () => {};
          close = async () => void (this.closed = true);
          constructor() {
            contexts.push(this);
          }
        },
      );
      vi.stubGlobal("AudioWorkletNode", class {});
      try {
        const audioConfig = {
          track_id: 3,
          config_epoch: 1,
          direction: "down",
          codec: "pcm_s16le",
          sample_rate_hz: 48_000,
          channels: 2,
          frame_ms: 20,
        };
        const { socket, session } = start({ audio: true });
        handshake(socket);
        socket.server("audio_config", audioConfig);
        socket.binary(frame({ keyframe: true }, KEYFRAME));
        expect(contexts.map((c) => c.closed)).toEqual([false]);
        expect(decoders.map((d) => d.closed)).toEqual([false]);
        await end(socket, session);
        expect(contexts.map((c) => c.closed)).toEqual([true]);
        expect(decoders.map((d) => d.closed)).toEqual([true]);
      } finally {
        vi.unstubAllGlobals();
      }
    });

    it("opens no decoder for packets that arrive after it", () => {
      const { socket, session } = start();
      handshake(socket);
      session.stop();
      socket.binary(frame({ keyframe: true }, KEYFRAME));
      expect(decoders).toHaveLength(0);
    });
  });

  it("stop() closes the socket and never reconnects", () => {
    const { socket, session } = start();
    session.stop();
    expect(socket.readyState).toBe(MockSocket.CLOSED);
    vi.advanceTimersByTime(10_000);
    expect(MockSocket.all).toHaveLength(1);
  });
});

describe("MediaSession in the Electron shell (hardware decode, keys, scrolls, timing)", () => {
  it("asks for the hardware decoder at low latency, and decodes in software once it failed before a frame", () => {
    const { socket } = start({ hardwareAcceleration: "prefer-hardware" });
    handshake(socket);
    socket.binary(frame({ keyframe: true }, KEYFRAME));
    expect(decoders[0]!.config).toMatchObject({ optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" });
    decoders[0]!.fail();
    socket.binary(frame({ keyframe: true, sequence: 900_002 }, KEYFRAME));
    expect(decoders[1]!.config).toMatchObject({ optimizeForLatency: true, hardwareAcceleration: "no-preference" });
  });

  it("keeps the hardware decoder after a failure once it had drawn a frame", () => {
    const { socket } = start({ hardwareAcceleration: "prefer-hardware" });
    handshake(socket);
    socket.binary(frame({ keyframe: true, capture_timestamp_us: 1_000 }, KEYFRAME));
    decoders[0]!.emit(1_000);
    decoders[0]!.fail();
    socket.binary(frame({ keyframe: true, sequence: 900_002 }, KEYFRAME));
    expect(decoders[1]!.config).toMatchObject({ hardwareAcceleration: "prefer-hardware" });
  });

  it("decodes with no preference by default (the HTML5 viewer)", () => {
    const { socket } = start();
    handshake(socket);
    socket.binary(frame({ keyframe: true }, KEYFRAME));
    expect(decoders[0]!.config).toMatchObject({ hardwareAcceleration: "no-preference" });
  });

  it("times each drawn frame from its packet's arrival", () => {
    const timings: FrameTiming[] = [];
    const { socket } = start({ onFrameTiming: (t) => timings.push(t) });
    handshake(socket);
    vi.setSystemTime(10_000);
    socket.binary(frame({ keyframe: true, capture_timestamp_us: 5_000 }, KEYFRAME));
    vi.advanceTimersByTime(12);
    decoders[0]!.emit(5_000);
    expect(timings).toHaveLength(1);
    expect(timings[0]!.drawnAt - timings[0]!.receivedAt).toBeCloseTo(12, 0);
  });

  it("sends a Mac's command as Control to a Linux or Windows guest", () => {
    const { socket, canvas } = start({ metaAsControl: true });
    handshake(socket);
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "c", metaKey: true }));
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "C", metaKey: true, shiftKey: true }));
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "a" }));
    vi.runAllTicks();
    return Promise.resolve().then(() => {
      const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);
      expect(events).toEqual([
        { kind: "key", key: "c", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "c", state: "down", modifiers: ["shift", "control"], repeat: false },
        { kind: "text_commit", text: "a" },
      ]);
      expect(commandAsControl({ kind: "key", key: "meta", state: "down", modifiers: ["command"], repeat: false })).toEqual({
        kind: "key",
        key: "control",
        state: "down",
        modifiers: ["control"],
        repeat: false,
      });
    });
  });

  it("sends the right command held alone as Super to a Linux or Windows guest", async () => {
    const { socket, canvas } = start({ metaAsControl: true, wholeCommandChords: true });
    handshake(socket);
    const key = (type: string, init: KeyboardEventInit) => canvas.dispatchEvent(new KeyboardEvent(type, init));
    key("keydown", { key: "Meta", code: "MetaRight", metaKey: true });
    key("keydown", { key: "Enter", code: "Enter", metaKey: true });
    key("keyup", { key: "Meta", code: "MetaRight", metaKey: false });
    key("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    key("keydown", { key: "c", code: "KeyC", metaKey: true });
    key("keyup", { key: "Meta", code: "MetaLeft", metaKey: false });
    await Promise.resolve();
    const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);
    expect(events).toEqual([
      { kind: "key", key: "meta", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "enter", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "enter", state: "up", modifiers: ["command"], repeat: false },
      { kind: "key", key: "meta", state: "up", modifiers: [], repeat: false },
      { kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false },
      { kind: "key", key: "c", state: "down", modifiers: ["control"], repeat: false },
      { kind: "key", key: "c", state: "up", modifiers: ["control"], repeat: false },
      { kind: "key", key: "control", state: "up", modifiers: [], repeat: false },
    ]);
  });

  it("forgets the held command keys when the canvas loses focus", async () => {
    const { socket, canvas } = start({ metaAsControl: true });
    handshake(socket);
    const key = (type: string, init: KeyboardEventInit) => canvas.dispatchEvent(new KeyboardEvent(type, init));
    key("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    canvas.dispatchEvent(new FocusEvent("blur"));
    key("keydown", { key: "Meta", code: "MetaRight", metaKey: true });
    key("keydown", { key: "Enter", code: "Enter", metaKey: true });
    await Promise.resolve();
    const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);
    expect(events.slice(-2)).toEqual([
      { kind: "key", key: "meta", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "enter", state: "down", modifiers: ["command"], repeat: false },
    ]);
  });

  it("releases the keys it pressed when the canvas loses focus (#5677)", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    const key = (type: string, init: KeyboardEventInit) => canvas.dispatchEvent(new KeyboardEvent(type, init));
    // Super+N: the host compositor takes the N and moves focus away, so
    // neither key-up reaches the canvas.
    key("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    key("keydown", { key: "n", code: "KeyN", metaKey: true });
    key("keydown", { key: "Shift", code: "ShiftLeft", shiftKey: true });
    key("keyup", { key: "Shift", code: "ShiftLeft" });
    canvas.dispatchEvent(new FocusEvent("blur"));
    canvas.dispatchEvent(new FocusEvent("blur"));
    await Promise.resolve();
    // The presses first, then each release in a batch of its own: a guest
    // that can't map one key still gets the others' releases.
    const batches = socket.of("interactive_input").map((m) => m.payload!.events as Array<Record<string, unknown>>);
    expect(batches.flat().slice(0, 4).map((e) => [e.key, e.state])).toEqual([
      ["meta", "down"],
      ["n", "down"],
      ["shift", "down"],
      ["shift", "up"],
    ]);
    expect(batches.slice(-2)).toEqual([
      [{ kind: "key", key: "n", state: "up", modifiers: [], repeat: false }],
      [{ kind: "key", key: "meta", state: "up", modifiers: [], repeat: false }],
    ]);
    expect(batches.flat()).toHaveLength(6);
  });

  it("releases the keys it pressed when the session stops", () => {
    const { socket, canvas, session } = start();
    handshake(socket);
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Meta", code: "MetaLeft", metaKey: true }));
    session.stop();
    const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);
    expect(events).toEqual([
      { kind: "key", key: "meta", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "meta", state: "up", modifiers: [], repeat: false },
    ]);
  });

  it("sends input still queued when the session stops", () => {
    const { socket, canvas, session } = start();
    handshake(socket);
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Meta", code: "MetaLeft", metaKey: true }));
    canvas.dispatchEvent(new KeyboardEvent("keyup", { key: "Meta", code: "MetaLeft" }));
    session.stop();
    const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);
    expect(events).toEqual([
      { kind: "key", key: "meta", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "meta", state: "up", modifiers: [], repeat: false },
    ]);
  });

  it("sends a ⌘ chord whole from a Mac, whose key-up Chromium never fires", async () => {
    const { socket, canvas } = start({ wholeCommandChords: true });
    handshake(socket);
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Meta", metaKey: true }));
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "c", metaKey: true }));
    canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "x" }));
    await Promise.resolve();
    const events = socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);
    expect(events).toEqual([
      { kind: "key", key: "meta", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "c", state: "down", modifiers: ["command"], repeat: false },
      { kind: "key", key: "c", state: "up", modifiers: ["command"], repeat: false },
      { kind: "text_commit", text: "x" },
    ]);
  });

  it("lets scrolls go to the page until the canvas has the keyboard", async () => {
    const { socket, canvas } = start({ scrollNeedsFocus: true });
    document.body.append(canvas);
    handshake(socket);
    const before = new WheelEvent("wheel", { deltaY: 40, cancelable: true });
    canvas.dispatchEvent(before);
    expect(before.defaultPrevented).toBe(false);
    canvas.focus();
    const after = new WheelEvent("wheel", { deltaY: 40, cancelable: true });
    canvas.dispatchEvent(after);
    expect(after.defaultPrevented).toBe(true);
    await Promise.resolve();
    expect(socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<{ kind: string }>).map((e) => e.kind)).toEqual(["scroll"]);
    canvas.remove();
  });

  it("hands input acknowledgements to the caller", () => {
    const acks: Record<string, unknown>[] = [];
    const { socket } = start({ onInputAck: (a) => acks.push(a) });
    handshake(socket);
    socket.server("interactive_input_acknowledgement", { through_sequence: 4, delivered: false, error: { code: "would_require_activation" } });
    expect(acks).toEqual([{ through_sequence: 4, delivered: false, error: { code: "would_require_activation" } }]);
  });

  describe("clipboard sync before paste shortcuts", () => {
    const inputEvents = (socket: MockSocket) =>
      socket.of("interactive_input").flatMap((m) => m.payload!.events as Array<Record<string, unknown>>);

    it("waits for onBeforePaste on Ctrl+V, holding subsequent keys in FIFO order", async () => {
      let resolvePaste!: () => void;
      const calls: string[] = [];
      const { socket, canvas } = start({
        onBeforePaste: () => {
          calls.push("sync");
          return new Promise<void>((r) => {
            resolvePaste = r;
          });
        },
      });
      handshake(socket);

      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true, cancelable: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", code: "KeyV", ctrlKey: true, cancelable: true }));
      canvas.dispatchEvent(new KeyboardEvent("keyup", { key: "v", code: "KeyV", ctrlKey: true, cancelable: true }));
      canvas.dispatchEvent(new KeyboardEvent("keyup", { key: "Control", code: "ControlLeft", cancelable: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "a", code: "KeyA", cancelable: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "b", code: "KeyB", cancelable: true }));
      await Promise.resolve();

      // Modifier down arrived before paste; paste and all following keys wait.
      expect(calls).toEqual(["sync"]);
      expect(inputEvents(socket)).toEqual([{ kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false }]);

      resolvePaste();
      await Promise.resolve();
      await Promise.resolve();

      expect(inputEvents(socket)).toEqual([
        { kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "v", state: "up", modifiers: ["control"], repeat: false },
        { kind: "key", key: "control", state: "up", modifiers: [], repeat: false },
        { kind: "text_commit", text: "ab" },
      ]);
    });

    it("waits for onBeforePaste on Cmd+V (macOS) before forwarding both press and release", async () => {
      let resolvePaste!: () => void;
      const onBeforePaste = vi.fn(() => new Promise<void>((r) => { resolvePaste = r; }));
      const { socket, canvas } = start({ metaAsControl: true, wholeCommandChords: true, onBeforePaste });
      handshake(socket);

      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Meta", code: "MetaLeft", metaKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", code: "KeyV", metaKey: true }));
      await Promise.resolve();

      expect(onBeforePaste).toHaveBeenCalledTimes(1);
      expect(inputEvents(socket)).toEqual([{ kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false }]);

      resolvePaste();
      await Promise.resolve();
      await Promise.resolve();

      expect(inputEvents(socket)).toEqual([
        { kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "v", state: "up", modifiers: ["control"], repeat: false },
      ]);
    });

    it("supports Ctrl+Shift+V, Cmd+Shift+V, and Shift+Insert, and skips right Cmd+V when mapped as Super", async () => {
      const onBeforePaste = vi.fn();
      const { socket, canvas } = start({ metaAsControl: true, onBeforePaste });
      handshake(socket);

      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "V", code: "KeyV", ctrlKey: true, shiftKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Insert", code: "Insert", shiftKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Meta", code: "MetaLeft", metaKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "V", code: "KeyV", metaKey: true, shiftKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keyup", { key: "Meta", code: "MetaLeft" }));
      // Right Cmd alone is forwarded as Super+V, not paste.
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Meta", code: "MetaRight", metaKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", code: "KeyV", metaKey: true }));
      await Promise.resolve();

      expect(onBeforePaste).toHaveBeenCalledTimes(3);
      expect(inputEvents(socket).at(-1)).toEqual({ kind: "key", key: "v", state: "down", modifiers: ["command"], repeat: false });
      expect(isPasteShortcut({ key: "v", ctrlKey: false, metaKey: true, shiftKey: false, altKey: false, repeat: false }, true)).toBe(false);
      expect(isPasteShortcut({ key: "v", ctrlKey: false, metaKey: true, shiftKey: false, altKey: false, repeat: false }, false)).toBe(true);
    });

    it("does not invoke onBeforePaste for non-paste keys or repeated Ctrl+V", async () => {
      const onBeforePaste = vi.fn();
      const { socket, canvas } = start({ onBeforePaste });
      handshake(socket);

      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v" }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "c", ctrlKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", altKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true, altKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true, metaKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true, repeat: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Insert", ctrlKey: true }));
      await Promise.resolve();

      expect(onBeforePaste).not.toHaveBeenCalled();
      expect(inputEvents(socket)).toHaveLength(7);
    });

    it("still delivers the paste shortcut when onBeforePaste rejects or throws", async () => {
      const { socket: s1, canvas: c1 } = start({ onBeforePaste: () => Promise.reject(new Error("denied")) });
      handshake(s1);
      c1.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      await Promise.resolve();
      await Promise.resolve();
      expect(inputEvents(s1)).toEqual([{ kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false }]);

      const { socket: s2, canvas: c2 } = start({
        onBeforePaste: () => {
          throw new Error("boom");
        },
      });
      handshake(s2);
      c2.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      await Promise.resolve();
      expect(inputEvents(s2)).toEqual([{ kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false }]);
    });

    it("releases held input after pasteWaitMs if onBeforePaste hangs", async () => {
      let resolveLate!: () => void;
      const { socket, canvas } = start({
        onBeforePaste: () => new Promise<void>((r) => { resolveLate = r; }),
      });
      handshake(socket);
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "x" }));
      vi.advanceTimersByTime(DEFAULT_PASTE_WAIT_MS - 1);
      expect(inputEvents(socket)).toEqual([]);

      vi.advanceTimersByTime(1);
      expect(inputEvents(socket)).toEqual([
        { kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false },
        { kind: "text_commit", text: "x" },
      ]);
      // Late resolution does not re-send.
      resolveLate();
      await Promise.resolve();
      expect(inputEvents(socket)).toHaveLength(2);
    });

    it("queues a second paste behind the first so their clipboard syncs stay ordered", async () => {
      const resolvers: Array<() => void> = [];
      const order: string[] = [];
      const { socket, canvas } = start({
        onBeforePaste: () => {
          const idx = resolvers.length + 1;
          order.push(`sync-${idx}`);
          return new Promise<void>((r) => resolvers.push(r));
        },
      });
      handshake(socket);

      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "a" }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "b" }));

      expect(order).toEqual(["sync-1"]);
      expect(inputEvents(socket)).toEqual([]);

      resolvers[0]!();
      await Promise.resolve();
      await Promise.resolve();
      expect(order).toEqual(["sync-1", "sync-2"]);
      expect(inputEvents(socket)).toEqual([
        { kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false },
        { kind: "text_commit", text: "a" },
      ]);

      resolvers[1]!();
      await Promise.resolve();
      await Promise.resolve();
      expect(inputEvents(socket)).toEqual([
        { kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false },
        { kind: "text_commit", text: "a" },
        { kind: "key", key: "v", state: "down", modifiers: ["control"], repeat: false },
        { kind: "text_commit", text: "b" },
      ]);
    });

    it("drops held paste input on blur and stop without releasing unsent keys", async () => {
      let resolvePaste!: () => void;
      const { socket, canvas, session } = start({
        onBeforePaste: () => new Promise<void>((r) => { resolvePaste = r; }),
      });
      handshake(socket);

      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true }));
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", code: "KeyV", ctrlKey: true }));
      canvas.dispatchEvent(new FocusEvent("blur"));
      resolvePaste();
      await Promise.resolve();
      // Only Control down/up went out; v was never sent and gets no spurious key-up.
      expect(inputEvents(socket)).toEqual([
        { kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "control", state: "up", modifiers: [], repeat: false },
      ]);

      let resolveStopPaste!: () => void;
      const { socket: s2, canvas: c2, session: sess2 } = start({
        onBeforePaste: () => new Promise<void>((r) => { resolveStopPaste = r; }),
      });
      handshake(s2);
      c2.dispatchEvent(new KeyboardEvent("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true }));
      c2.dispatchEvent(new KeyboardEvent("keydown", { key: "v", code: "KeyV", ctrlKey: true }));
      sess2.stop();
      resolveStopPaste();
      await Promise.resolve();
      expect(inputEvents(s2)).toEqual([
        { kind: "key", key: "control", state: "down", modifiers: ["control"], repeat: false },
        { kind: "key", key: "control", state: "up", modifiers: [], repeat: false },
      ]);
      session.stop();
    });

    it("skips onBeforePaste for view-only or unopened sessions", async () => {
      const onBeforePaste = vi.fn();
      const { socket, canvas } = start({ onBeforePaste });
      // Before handshake (no sessionId yet).
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      socket.server("session_opened", { session_id: "s-vo", policy: "view_only" });
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: "v", ctrlKey: true }));
      await Promise.resolve();
      expect(onBeforePaste).not.toHaveBeenCalled();
    });
  });
});

describe("MediaSession held input", () => {
  type Sent = { kind: string; phase?: string; button?: string | null; key?: string; state?: string; modifiers?: string[] };
  const sent = async (socket: MockSocket) => {
    await Promise.resolve();
    return socket.of("interactive_input").flatMap((m) => m.payload!.events as Sent[]);
  };
  const buttons = async (socket: MockSocket) =>
    (await sent(socket)).filter((e) => e.kind === "pointer" && e.phase !== "move").map((e) => `${e.phase} ${e.button}`);
  const pointer = (canvas: HTMLCanvasElement, type: string, init: MouseEventInit = {}) =>
    canvas.dispatchEvent(new MouseEvent(type, init));
  const key = (canvas: HTMLCanvasElement, type: string, init: KeyboardEventInit) =>
    canvas.dispatchEvent(new KeyboardEvent(type, init));

  it("releases a shortcut key whose modifier was let go first", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    key(canvas, "keydown", { key: "Control", code: "ControlLeft", ctrlKey: true });
    key(canvas, "keydown", { key: "!", code: "Digit1", ctrlKey: true, shiftKey: true });
    key(canvas, "keyup", { key: "Control", code: "ControlLeft" });
    key(canvas, "keyup", { key: "1", code: "Digit1" });
    expect((await sent(socket)).map((e) => `${e.state} ${e.key} ${e.modifiers}`)).toEqual([
      "down control control",
      "down ! shift,control",
      "up control ",
      "up ! ",
    ]);
  });

  it("captures the pointer, so a drag let go outside the canvas is released", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    canvas.setPointerCapture = vi.fn();
    pointer(canvas, "pointerdown", { button: 0, buttons: 1 });
    expect(canvas.setPointerCapture).toHaveBeenCalledOnce();
    pointer(canvas, "pointerup", { button: 0 });
    expect(await buttons(socket)).toEqual(["down left", "up left"]);
  });

  it("follows a second button pressed and released during a drag", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    pointer(canvas, "pointerdown", { button: 0, buttons: 1 });
    pointer(canvas, "pointermove", { button: 2, buttons: 3 });
    pointer(canvas, "pointermove", { button: 0, buttons: 2 });
    pointer(canvas, "pointerup", { button: 2, buttons: 0 });
    expect(await buttons(socket)).toEqual(["down left", "down right", "up left", "up right"]);
  });

  it("lets go of a button when the pointer is taken away or the session stops", async () => {
    const { socket, canvas, session } = start();
    handshake(socket);
    pointer(canvas, "pointerdown", { button: 0, buttons: 1 });
    pointer(canvas, "pointercancel");
    pointer(canvas, "pointerdown", { button: 2, buttons: 2 });
    session.stop();
    expect(await buttons(socket)).toEqual(["down left", "cancel left", "down right", "cancel right"]);
  });

  it("still releases a button when a waiting paste is dropped", async () => {
    const { socket, canvas } = start({ onBeforePaste: () => new Promise(() => {}) });
    handshake(socket);
    pointer(canvas, "pointerdown", { button: 0, buttons: 1 });
    key(canvas, "keydown", { key: "v", code: "KeyV", ctrlKey: true });
    pointer(canvas, "pointerup", { button: 0 });
    canvas.dispatchEvent(new FocusEvent("blur"));
    canvas.dispatchEvent(new MouseEvent("pointermove")); // flushes what is queued
    expect(await buttons(socket)).toEqual(["down left", "up left"]);
  });

  it("releases on the next socket what was let go while the stream was reconnecting", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    pointer(canvas, "pointerdown", { button: 0, buttons: 1 });
    key(canvas, "keydown", { key: "Shift", code: "ShiftLeft", shiftKey: true });
    await sent(socket);
    socket.drop(1006);
    pointer(canvas, "pointerup", { button: 0 });
    key(canvas, "keyup", { key: "Shift", code: "ShiftLeft" });
    // Pressed while nothing could be sent: neither half reaches the guest.
    key(canvas, "keydown", { key: "Escape", code: "Escape" });
    key(canvas, "keyup", { key: "Escape", code: "Escape" });
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(1_600);
    const next = MockSocket.last;
    expect(next).not.toBe(socket);
    // The new socket is open but has no session yet: nothing may go out.
    key(canvas, "keydown", { key: "Escape", code: "Escape" });
    await Promise.resolve();
    expect(next.of("interactive_input")).toEqual([]);
    handshake(next);
    expect((await sent(next)).map((e) => `${e.phase ?? e.state} ${e.button ?? e.key}`)).toEqual(["up left", "up shift"]);
    const first = next.of("interactive_input").map((m) => m.payload!.first_sequence as number);
    expect(first[1]).toBe(first[0]! + 1);
  });

  it("sends no click for the mouse's back and forward buttons", async () => {
    const { socket, canvas } = start();
    handshake(socket);
    for (const button of [3, 4]) {
      pointer(canvas, "pointerdown", { button, buttons: 1 << button });
      pointer(canvas, "pointerup", { button });
    }
    expect(await buttons(socket)).toEqual([]);
  });
});

describe("MediaSession BGRA video", () => {
  it("draws a frame whose size the canvas already has from another codec", () => {
    const put: number[] = [];
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({
      createImageData: (width: number, height: number) => ({ width, height, data: new Uint8ClampedArray(width * height * 4) }),
      putImageData: (image: ImageData) => put.push(image.width),
      drawImage: () => {},
    } as unknown as CanvasRenderingContext2D);
    const { socket } = start();
    handshake(socket);
    const bgra = (width: number) =>
      socket.binary(frame({ codec: "bgra", keyframe: true, width_px: width, height_px: 600 }, new Uint8Array(width * 600 * 4)));
    bgra(400);
    socket.binary(frame({ keyframe: true }, KEYFRAME));
    decoders[0]!.emit(1_000); // an 800x600 picture resizes the canvas
    bgra(800);
    expect(put).toEqual([400, 800]);
  });
});

describe("MediaSession PNG video", () => {
  it("decodes one frame at a time, skips to the newest, and draws nothing after stop", async () => {
    const drawn: unknown[] = [];
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({
      drawImage: (bitmap: { width: number }) => drawn.push(bitmap.width),
    } as unknown as CanvasRenderingContext2D);
    const decodes: Array<{ size: number; finish: () => void; fail: () => void }> = [];
    let closed = 0;
    vi.stubGlobal("createImageBitmap", (blob: Blob) =>
      new Promise((resolve, reject) => {
        const bitmap = { width: blob.size, close: () => (closed += 1) };
        decodes.push({ size: blob.size, finish: () => resolve(bitmap), fail: () => reject(new Error("bad png")) });
      }),
    );
    const settle = async () => {
      for (let i = 0; i < 5; i++) await Promise.resolve();
    };
    try {
      const { socket, session } = start();
      handshake(socket, { codec: "png" });
      const png = (size: number) => socket.binary(frame({ codec: "png", keyframe: true, sequence: size }, new Uint8Array(size)));
      for (const size of [1, 2, 3, 4]) png(size);
      expect(decodes.map((d) => d.size)).toEqual([1]);
      decodes[0]!.finish();
      await settle();
      expect(decodes.map((d) => d.size)).toEqual([1, 4]);
      decodes[1]!.fail(); // a damaged frame does not end the stream
      await settle();
      png(5);
      decodes[2]!.finish();
      await settle();
      expect(drawn).toEqual([1, 5]);
      png(6);
      session.stop();
      decodes[3]!.finish();
      await settle();
      expect(drawn).toEqual([1, 5]);
      expect(closed).toBe(3);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
