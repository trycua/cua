// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * One rcdp wire v2 media session rendered into a canvas (MEDIA.md).
 *
 * Session setup is gRPC (`open_space_stream` in the shell mints a ticket);
 * this class only attaches the ticketed WebSocket and plays what arrives:
 *
 * - server-first handshake: `hello`, `session_opened`, then one
 *   `audio_config` per audio track — the client never speaks first;
 * - keyframe on attach: the first video packet on every socket is a current
 *   keyframe, so decoding starts without asking; `request_keyframe` is only
 *   sent after a decoder loss (throttled to 1/s);
 * - frame sequences may start anywhere; `codec_epoch` changes rebuild the
 *   H.264 decoder from the next keyframe; BGRA/PNG need no WebCodecs;
 * - interactive input with the v2 sequencing rules (adopt any base, resync
 *   on `input_sequence_gap`);
 * - disconnects reattach with the SAME ticket until it expires, then a fresh
 *   ticket is minted; 4401 re-opens, 4404/4410 end the session.
 */

import { AudioPlayer, type AudioConfigMessage } from "./audio";

export type { AudioConfigMessage };
import { avcCodecFromAnnexB } from "./h264";
import {
  closeAction,
  CommandSides,
  decodeControl,
  encodeControl,
  HeldButtons,
  HeldKeys,
  inputBatches,
  InputSequencer,
  keyEventToInput,
  modifiersOf,
  normalizePoint,
  parseBinary,
  surfaceContentRect,
  ticketValid,
  type InteractiveInputEvent,
  type VideoDescriptor,
} from "./mediaWire";

/** Where to attach: a ticketed `ws(s)://…/media?ticket=…` URL. */
export interface MediaTicket {
  wsUrl: string;
  ticketExpiresAt?: string;
  mediaSessionId?: string;
}

export type MediaStatus = "connecting" | "streaming" | "reconnecting" | "ended" | "failed";

export interface SessionOpenedPayload {
  session_id: string;
  target?: { kind?: string; handle?: string; display_id?: string };
  geometry?: { width_px: number; height_px: number; scale_factor?: number };
  geometry_epoch?: number;
  codec?: string;
  policy?: string;
  geometry_control?: string;
  capabilities?: string[];
}

export interface MediaSessionOptions {
  canvas: HTMLCanvasElement;
  /** The first ticket. */
  ticket: MediaTicket;
  /** Mint a fresh ticket (expiry, 4401). Absent for a borrowed ticket
   * (`targetWindow.mediaUrl`): the session then ends instead of re-opening. */
  reopen?: () => Promise<MediaTicket>;
  /** Forward pointer/keyboard input (never for PiP / view-only). */
  interactive: boolean;
  /** Listen for pointer/keyboard events on the canvas itself (default
   * true). The HTML5 viewer has its own input controller and passes false,
   * then feeds events through `queueInput`. */
  wireInput?: boolean;
  /** Play downlink audio tracks the session negotiated. */
  audio: boolean;
  onStatus?: (status: MediaStatus, detail?: string) => void;
  onOpened?: (opened: SessionOpenedPayload) => void;
  /** Authoritative frame geometry (session_opened / geometry_changed). */
  onGeometry?: (width: number, height: number) => void;
  onTitle?: (title: string) => void;
  onSuspended?: (reason: string | null) => void;
  /** `window_geometry_result` (single-window resize sync). */
  onGeometryResult?: (result: { applied: boolean; width_points: number; height_points: number }) => void;
  /** Ended for good (4404/4410, lifecycle closed, or a borrowed ticket expired). */
  onGone?: (reason: string) => void;
  /** Every `audio_config` (downlink and uplink tracks). */
  onAudioConfig?: (config: AudioConfigMessage) => void;
  /** A server `error` control message. */
  onServerError?: (payload: Record<string, unknown>) => void;
  /** A frame was drawn (after decode). */
  onFrame?: (width: number, height: number) => void;
  /** When each drawn frame arrived and when it was drawn (`performance.now()` ms): the video bench. */
  onFrameTiming?: (timing: FrameTiming) => void;
  /** The WebCodecs decoder's preference (default `no-preference`). With
   * `prefer-hardware`, a decoder that fails before its first frame is
   * rebuilt in software from the next keyframe. */
  hardwareAcceleration?: HardwareAcceleration;
  /** Send the host's ⌘ as Control (a Mac viewing a Linux or Windows guest,
   * where ⌘ would arrive as Super: ⌘C would type "c"). The right ⌘ held
   * alone still goes as Super (`CommandSides`). */
  metaAsControl?: boolean;
  /** Send a ⌘ chord's press and release together (a Mac host): Chromium
   * does not fire the key-up of a key pressed with ⌘ held, and a press with
   * no release is a stuck key on the Space. A late real key-up is a
   * harmless repeat (the SwiftUI app's `sendChord`). */
  wholeCommandChords?: boolean;
  /** Scrolls go to the Space only while the canvas has the keyboard; until
   * then they scroll the page (the embedded viewer). */
  scrollNeedsFocus?: boolean;
  /** An input acknowledgement (`delivered`, `error`, `through_sequence`). */
  onInputAck?: (payload: Record<string, unknown>) => void;
  /** Called before forwarding a paste shortcut (`Ctrl+V`, `Cmd+V`,
   * `Ctrl/Cmd+Shift+V`, `Shift+Insert`) so the caller can transfer the local
   * clipboard first. Subsequent input waits in FIFO order until it settles or
   * `pasteWaitMs` elapses; failures never block or drop input. */
  onBeforePaste?: () => Promise<unknown> | void;
  /** Maximum time (ms) a paste shortcut waits for `onBeforePaste` before
   * forwarding the keys anyway (default 2000). */
  pasteWaitMs?: number;
}

/** One drawn frame's times, `performance.now()` ms. */
export interface FrameTiming {
  /** Its packet arrived on the socket. */
  receivedAt: number;
  /** It was decoded and drawn onto the canvas. */
  drawnAt: number;
}

/** Counters for the stats overlay and tests. */
export interface MediaCounters {
  framesReceived: number;
  framesDecoded: number;
  keyframes: number;
  bytesReceived: number;
  audioPackets: number;
  /** `performance.now()` of the last drawn frame, or 0. */
  lastFrameAt: number;
  /** Mean decode time (ms) of the last frames, WebCodecs only. */
  decodeMs: number;
  codec: string;
}

const RECONNECT_MS = 1500;
/** Consecutive failed attaches before giving up (then a user retry restarts). */
const MAX_ATTACH_FAILURES = 20;
/** Minimum gap between `request_keyframe` messages. */
const KEYFRAME_RETRY_MS = 1000;
/** A decoder with more than this many queued frames is overloaded. */
const MAX_DECODE_QUEUE = 4;
const POINTER_MOVE_INTERVAL_MS = 16;
/** Default maximum wait (ms) for `onBeforePaste` before releasing keys anyway. */
export const DEFAULT_PASTE_WAIT_MS = 2_000;

type HeldInputEntry =
  | { kind: "input"; event: InteractiveInputEvent; trackHeld: boolean }
  | { kind: "paste"; events: InteractiveInputEvent[] };

export class MediaSession {
  private socket: WebSocket | null = null;
  private stopped = false;
  private ticket: MediaTicket;
  private reconnectTimer: number | null = null;
  private failures = 0;
  private sessionId = "";
  private opened: SessionOpenedPayload | null = null;
  private helloCapabilities: string[] = [];

  // video
  private readonly context: CanvasRenderingContext2D | null;
  private decoder: VideoDecoder | null = null;
  private decoderEpoch = -1;
  private awaitingKeyframe = true;
  private lastKeyframeRequest = Number.NEGATIVE_INFINITY;
  private lastSequence: number | null = null;
  private readonly sequenceByTimestamp = new Map<number, number>();
  private imageData: ImageData | null = null;
  /** The newest PNG frame not yet decoding; older ones are never shown. */
  private nextPng: { d: VideoDescriptor; blob: Blob; receivedAt: number } | null = null;
  private pngDecoding = false;
  framesDecoded = 0;
  private readonly counters: MediaCounters = {
    framesReceived: 0,
    framesDecoded: 0,
    keyframes: 0,
    bytesReceived: 0,
    audioPackets: 0,
    lastFrameAt: 0,
    decodeMs: 0,
    codec: "",
  };
  private readonly decodeStartedAt = new Map<number, number>();
  /** The hardware decoder failed before its first frame: decode in software from now on. */
  private hardwareRejected = false;
  /** The current decoder drew a frame. */
  private decoderOutput = false;

  // input
  private readonly sequencer = new InputSequencer();
  private pending: InteractiveInputEvent[] = [];
  /** Keys and buttons whose press was sent and whose release was not. */
  private readonly sentDown = new Set<string>();
  /** Releases of sent presses made while detached. The server keeps them
   * held across a reattach, so they go out first on the next socket. */
  private owed: InteractiveInputEvent[] = [];
  private flushScheduled = false;
  private lastMove = 0;
  private readonly detachInput: Array<() => void> = [];
  private readonly heldKeys = new HeldKeys();
  // Over the video itself, not the canvas box: `object-fit: contain` letterboxes it.
  private readonly heldButtons = new HeldButtons((event) =>
    normalizePoint(event.clientX, event.clientY, surfaceContentRect(this.options.canvas)),
  );
  private heldInput: HeldInputEntry[] | null = null;
  private pasteTimer: number | null = null;
  private pasteGeneration = 0;
  private geometryRevision = 0;

  // audio
  private readonly audioPlayer: AudioPlayer | null;

  constructor(private readonly options: MediaSessionOptions) {
    this.ticket = options.ticket;
    this.context = safeContext(options.canvas);
    this.audioPlayer = options.audio ? new AudioPlayer() : null;
    if (options.interactive && options.wireInput !== false) this.wireInput();
  }

  /** Counters (a copy). */
  get stats(): MediaCounters {
    return { ...this.counters, framesDecoded: this.framesDecoded };
  }

  /** Downlink audio track stats. */
  audioStats() {
    return this.audioPlayer?.stats() ?? [];
  }

  /** Whether the socket is attached and the session opened. */
  get attached(): boolean {
    return this.socket?.readyState === WebSocket.OPEN && this.sessionId !== "";
  }

  /** Send a binary media message (uplink RAU2 audio packets). */
  sendBinary(data: ArrayBuffer): boolean {
    const socket = this.socket;
    if (!socket || socket.readyState !== WebSocket.OPEN) return false;
    socket.send(data);
    return true;
  }

  /** Send a control message on the media socket. */
  sendControl(type: string, payload?: unknown): void {
    this.send(type, payload);
  }

  /** Ask for a fresh keyframe (throttled). */
  keyframe(): void {
    this.requestKeyframe();
  }

  /** Current media session id (from `session_opened`). */
  get id(): string {
    return this.sessionId || this.ticket.mediaSessionId || "";
  }

  get sessionOpened(): SessionOpenedPayload | null {
    return this.opened;
  }

  /** Sequence of the last video frame received (they start anywhere). */
  get lastFrameSequence(): number | null {
    return this.lastSequence;
  }

  get serverCapabilities(): readonly string[] {
    return this.helloCapabilities;
  }

  start(): void {
    this.stopped = false;
    this.failures = 0;
    this.options.onStatus?.("connecting");
    this.attach();
  }

  stop(): void {
    this.stopped = true;
    if (this.reconnectTimer !== null) {
      window.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    // Drop input still waiting on an in-flight paste so it cannot reach a
    // closing stream, flush everything already queued, and release held keys.
    this.dropHeldInput();
    for (const event of this.heldButtons.cancel()) this.pushPending(event, false);
    this.flushInput();
    this.releaseHeldKeys();
    for (const off of this.detachInput.splice(0)) off();
    this.releaseMedia();
    const socket = this.socket;
    this.socket = null;
    this.sessionId = "";
    if (socket) {
      socket.onclose = null;
      try {
        socket.close(1000);
      } catch {
        // already gone
      }
    }
  }

  setAudioMuted(muted: boolean): void {
    this.audioPlayer?.setMuted(muted);
  }

  /** Ask the host to resize the window (single-window mode with a
   * bidirectional geometry grant). Revisions strictly increase. */
  setWindowGeometry(widthPoints: number, heightPoints: number): boolean {
    if (!this.sessionId || this.opened?.geometry_control !== "bidirectional") return false;
    this.geometryRevision += 1;
    this.send("set_window_geometry", {
      session_id: this.sessionId,
      revision: this.geometryRevision,
      width_points: Math.round(widthPoints),
      height_points: Math.round(heightPoints),
    });
    return true;
  }

  /** Queue an input event (also used by tests and programmatic typing). */
  queueInput(event: InteractiveInputEvent): void {
    this.enqueue(event, false);
  }

  // ---------------------------------------------------------------- socket

  private attach(): void {
    if (this.stopped) return;
    let socket: WebSocket;
    try {
      // The ticket in the URL authenticates the upgrade (MEDIA.md §2);
      // offering `rcdp.v2` lets the server confirm the wire version.
      socket = new WebSocket(this.ticket.wsUrl, ["rcdp.v2"]);
    } catch {
      this.scheduleRetry(false);
      return;
    }
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    socket.onmessage = (event: MessageEvent) => {
      // After the end, a late packet would open the decoders again.
      if (this.stopped || this.socket !== socket) return;
      try {
        if (typeof event.data === "string") this.handleControl(event.data);
        else this.handleBinary(event.data as ArrayBuffer);
      } catch {
        // A malformed frame must not tear the session down.
      }
    };
    socket.onclose = (event: CloseEvent) => this.onClose(event?.code ?? 1006);
    socket.onerror = () => {
      // `onclose` follows and decides.
    };
  }

  private onClose(code: number): void {
    this.socket = null;
    this.sessionId = "";
    this.dropHeldInput();
    this.flushInput();
    if (this.stopped) return;
    // A fresh attach resends a keyframe; drop decoder state tied to this socket.
    this.discardDecoder();
    this.awaitingKeyframe = true;
    const valid = ticketValid(this.ticket.ticketExpiresAt, Date.now());
    const action = closeAction(code, valid);
    if (action === "stop") {
      this.releaseMedia();
      this.options.onStatus?.("ended");
      return;
    }
    if (action === "gone") {
      this.stopped = true;
      this.releaseMedia();
      this.options.onStatus?.("ended", closeReason(code));
      this.options.onGone?.(closeReason(code));
      return;
    }
    this.scheduleRetry(action === "reopen");
  }

  private scheduleRetry(reopen: boolean): void {
    if (this.stopped || this.reconnectTimer !== null) return;
    this.failures += 1;
    if (this.failures > MAX_ATTACH_FAILURES) {
      this.releaseMedia();
      this.options.onStatus?.("failed", "the stream could not be re-attached");
      return;
    }
    this.options.onStatus?.("reconnecting");
    this.reconnectTimer = window.setTimeout(() => {
      this.reconnectTimer = null;
      if (this.stopped) return;
      if (!reopen) {
        this.attach();
        return;
      }
      if (!this.options.reopen) {
        this.stopped = true;
        this.releaseMedia();
        this.options.onStatus?.("ended", "the stream ticket expired");
        this.options.onGone?.("ticket expired");
        return;
      }
      this.options
        .reopen()
        .then((ticket) => {
          if (this.stopped) return;
          this.ticket = ticket;
          this.attach();
        })
        .catch(() => this.scheduleRetry(true));
    }, RECONNECT_MS);
  }

  private send(type: string, payload?: unknown): void {
    const socket = this.socket;
    if (!socket || socket.readyState !== WebSocket.OPEN) return;
    socket.send(encodeControl(type, payload));
  }

  // ---------------------------------------------------------------- control

  private handleControl(text: string): void {
    const message = decodeControl(text);
    if (!message) return;
    const p = message.payload;
    switch (message.type) {
      case "hello":
        this.helloCapabilities = Array.isArray(p.capabilities) ? (p.capabilities as string[]) : [];
        break;
      case "session_opened": {
        const opened = p as unknown as SessionOpenedPayload;
        this.opened = opened;
        this.sessionId = String(opened.session_id ?? "");
        this.failures = 0;
        // One batch each: a guest stops a batch at its first failed event.
        for (const release of this.owed.splice(0)) this.sendInput([release]);
        this.lastSequence = null;
        this.awaitingKeyframe = true;
        this.options.onStatus?.("streaming");
        this.options.onOpened?.(opened);
        if (opened.geometry) this.applyGeometry(opened.geometry.width_px, opened.geometry.height_px);
        break;
      }
      case "audio_config":
        this.audioPlayer?.configure(p as unknown as AudioConfigMessage);
        this.options.onAudioConfig?.(p as unknown as AudioConfigMessage);
        break;
      case "audio_track_state":
        this.audioPlayer?.trackState(Number(p.track_id), String(p.state ?? ""));
        break;
      case "lifecycle":
        this.handleLifecycle((p.event ?? {}) as Record<string, unknown>);
        break;
      case "window_geometry_result":
        this.options.onGeometryResult?.({
          applied: Boolean(p.applied),
          width_points: Number(p.width_points ?? 0),
          height_points: Number(p.height_points ?? 0),
        });
        break;
      case "interactive_input_acknowledgement":
      case "interactive_input_ack":
      case "input_ack":
        this.options.onInputAck?.(p);
        break;
      case "error":
        if (p.code === "input_sequence_gap") {
          this.sequencer.resync(Number(p.expected_sequence));
        }
        this.options.onServerError?.(p);
        break;
      default:
        break;
    }
  }

  private handleLifecycle(event: Record<string, unknown>): void {
    switch (event.kind) {
      case "geometry_changed": {
        const g = event.geometry as { width_px?: number; height_px?: number } | undefined;
        if (g?.width_px && g.height_px) this.applyGeometry(g.width_px, g.height_px);
        break;
      }
      case "title_changed":
        this.options.onTitle?.(String(event.title ?? ""));
        break;
      case "suspended":
        this.options.onSuspended?.(String(event.reason ?? "suspended"));
        break;
      case "resumed":
        this.options.onSuspended?.(null);
        break;
      case "closed":
        // The target is gone; the server closes with 4410 next.
        this.stopped = true;
        this.releaseMedia();
        this.options.onStatus?.("ended", "target closed");
        this.options.onGone?.("target closed");
        break;
      default:
        break;
    }
  }

  private applyGeometry(width: number, height: number): void {
    const canvas = this.options.canvas;
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
      this.imageData = null;
    }
    this.options.onGeometry?.(width, height);
  }

  // ---------------------------------------------------------------- media

  private handleBinary(buffer: ArrayBuffer): void {
    const packet = parseBinary(buffer);
    this.counters.bytesReceived += buffer.byteLength;
    if (packet.kind === "audio") {
      this.counters.audioPackets += 1;
      this.audioPlayer?.packet(packet.header, packet.payload);
      return;
    }
    if (packet.kind !== "video") return;
    const d = packet.descriptor;
    if (this.sessionId && String(d.session_id) !== this.sessionId) return;
    this.counters.framesReceived += 1;
    if (d.keyframe) this.counters.keyframes += 1;
    this.counters.codec = d.codec;
    if (d.codec === "bgra") this.drawBgra(d, packet.payload);
    else if (d.codec === "png") this.drawPng(d, packet.payload);
    else if (d.codec === "h264") this.drawH264(d, packet.payload);
    this.lastSequence = d.sequence;
  }

  private drawBgra(d: VideoDescriptor, payload: Uint8Array): void {
    const receivedAt = performance.now();
    const ctx = this.context;
    if (!ctx) return;
    if (payload.byteLength !== d.width_px * d.height_px * 4) return;
    const canvas = this.options.canvas;
    if (canvas.width !== d.width_px || canvas.height !== d.height_px) {
      canvas.width = d.width_px;
      canvas.height = d.height_px;
      this.imageData = null;
    }
    // The other codecs resize the canvas too.
    if (this.imageData?.width !== d.width_px || this.imageData.height !== d.height_px) this.imageData = ctx.createImageData(d.width_px, d.height_px);
    const rgba = this.imageData.data;
    for (let i = 0; i < payload.length; i += 4) {
      rgba[i] = payload[i + 2] ?? 0;
      rgba[i + 1] = payload[i + 1] ?? 0;
      rgba[i + 2] = payload[i] ?? 0;
      rgba[i + 3] = 255;
    }
    ctx.putImageData(this.imageData, 0, 0);
    this.framesDecoded += 1;
    this.frameDrawn(d.width_px, d.height_px, receivedAt);
  }

  private frameDrawn(width: number, height: number, receivedAt: number): void {
    const now = performance.now();
    this.counters.lastFrameAt = now;
    this.options.onFrame?.(width, height);
    this.options.onFrameTiming?.({ receivedAt, drawnAt: now });
  }

  private drawPng(d: VideoDescriptor, payload: Uint8Array): void {
    if (!this.context || typeof createImageBitmap === "undefined") return;
    this.nextPng = { d, blob: new Blob([payload.slice()], { type: "image/png" }), receivedAt: performance.now() };
    if (!this.pngDecoding) void this.decodePngs(this.context);
  }

  /** Decodes one PNG at a time, always the newest, so frames appear in order
   * and a burst can't pile up decoded bitmaps. */
  private async decodePngs(ctx: CanvasRenderingContext2D): Promise<void> {
    this.pngDecoding = true;
    while (this.nextPng) {
      const { d, blob, receivedAt } = this.nextPng;
      this.nextPng = null;
      const bitmap = await createImageBitmap(blob).catch(() => null); // null: a damaged frame
      if (!bitmap) continue;
      if (!this.stopped) {
        const canvas = this.options.canvas;
        canvas.width = d.width_px;
        canvas.height = d.height_px;
        ctx.drawImage(bitmap, 0, 0);
        this.framesDecoded += 1;
        this.frameDrawn(d.width_px, d.height_px, receivedAt);
      }
      bitmap.close();
    }
    this.pngDecoding = false;
  }

  private drawH264(d: VideoDescriptor, payload: Uint8Array): void {
    if (typeof VideoDecoder === "undefined") return; // no WebCodecs: ask for BGRA/PNG
    const epoch = Number(d.codec_epoch ?? 0);
    if (!this.decoder || this.decoderEpoch !== epoch) {
      if (!d.keyframe) {
        // Keyframe-on-attach means this only happens after a decoder loss or
        // an epoch change without an IDR in sight.
        this.requestKeyframe();
        return;
      }
      if (!this.configureDecoder(epoch, payload)) return;
    }
    const decoder = this.decoder;
    if (!decoder) return;
    if (this.awaitingKeyframe && !d.keyframe) {
      this.requestKeyframe();
      return;
    }
    if (decoder.decodeQueueSize > MAX_DECODE_QUEUE && !d.keyframe) {
      this.awaitingKeyframe = true;
      this.requestKeyframe();
      return;
    }
    if (d.keyframe) this.awaitingKeyframe = false;
    this.sequenceByTimestamp.set(d.capture_timestamp_us, d.sequence);
    this.decodeStartedAt.set(d.capture_timestamp_us ?? d.sequence, performance.now());
    if (this.decodeStartedAt.size > 256) {
      const oldest = this.decodeStartedAt.keys().next().value;
      if (oldest !== undefined) this.decodeStartedAt.delete(oldest);
    }
    if (this.sequenceByTimestamp.size > 256) {
      const oldest = this.sequenceByTimestamp.keys().next().value;
      if (oldest !== undefined) this.sequenceByTimestamp.delete(oldest);
    }
    try {
      decoder.decode(
        new EncodedVideoChunk({
          type: d.keyframe ? "key" : "delta",
          timestamp: d.capture_timestamp_us ?? d.sequence,
          data: payload,
        }),
      );
    } catch {
      this.discardDecoder();
      this.requestKeyframe();
    }
  }

  private configureDecoder(epoch: number, keyframe: Uint8Array): boolean {
    this.discardDecoder();
    const codec = avcCodecFromAnnexB(keyframe) ?? "avc1.42E01F";
    const ctx = this.context;
    const hardware = this.options.hardwareAcceleration === "prefer-hardware" && !this.hardwareRejected;
    try {
      const decoder = new VideoDecoder({
        output: (frame) => {
          try {
            const canvas = this.options.canvas;
            if (canvas.width !== frame.displayWidth) canvas.width = frame.displayWidth;
            if (canvas.height !== frame.displayHeight) canvas.height = frame.displayHeight;
            ctx?.drawImage(frame, 0, 0);
            this.framesDecoded += 1;
            this.decoderOutput = true;
            const started = this.decodeStartedAt.get(frame.timestamp);
            const now = performance.now();
            if (started !== undefined) {
              this.decodeStartedAt.delete(frame.timestamp);
              const ms = now - started;
              this.counters.decodeMs = this.counters.decodeMs === 0 ? ms : this.counters.decodeMs * 0.9 + ms * 0.1;
            }
            this.frameDrawn(frame.displayWidth, frame.displayHeight, started ?? now);
            const sequence = this.sequenceByTimestamp.get(frame.timestamp);
            if (sequence !== undefined) {
              this.sequenceByTimestamp.delete(frame.timestamp);
              this.send("frame_ack", {
                session_id: this.sessionId,
                sequence,
                decode_queue: this.decoder?.decodeQueueSize ?? 0,
              });
            }
          } finally {
            frame.close();
          }
        },
        error: () => {
          // A hardware decoder that failed before its first frame can't take
          // this stream here: decode in software from now on.
          if (hardware && !this.decoderOutput) this.hardwareRejected = true;
          // A WebCodecs decoder that errored is closed for good: rebuild from
          // the next keyframe.
          this.discardDecoder();
          this.requestKeyframe();
        },
      });
      // Annex B: SPS/PPS are in-band, so no `description`.
      decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: hardware ? "prefer-hardware" : "no-preference" });
      this.decoderOutput = false;
      this.decoder = decoder;
      this.decoderEpoch = epoch;
      this.awaitingKeyframe = true;
      return true;
    } catch {
      this.discardDecoder();
      return false;
    }
  }

  /** The stream is over: lets go of what decodes and plays it. */
  private releaseMedia(): void {
    this.discardDecoder();
    this.nextPng = null;
    this.imageData = null;
    this.audioPlayer?.close();
  }

  private discardDecoder(): void {
    try {
      if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    } catch {
      // already closed
    }
    this.decoder = null;
    this.decoderEpoch = -1;
    this.sequenceByTimestamp.clear();
    this.decodeStartedAt.clear();
  }

  private requestKeyframe(): void {
    const now = performance.now();
    if (now - this.lastKeyframeRequest < KEYFRAME_RETRY_MS) return;
    this.lastKeyframeRequest = now;
    if (this.sessionId) this.send("request_keyframe", { session_id: this.sessionId });
  }

  // ---------------------------------------------------------------- input

  private enqueue(event: InteractiveInputEvent, trackHeld: boolean): void {
    if (!this.options.interactive || this.stopped) return;
    if (this.heldInput !== null) {
      this.heldInput.push({ kind: "input", event, trackHeld });
      return;
    }
    this.pushPending(event, trackHeld);
    this.scheduleFlush();
  }

  private pushPending(event: InteractiveInputEvent, trackHeld: boolean): void {
    if (trackHeld) this.heldKeys.note(event);
    this.pending.push(event);
  }

  private scheduleFlush(): void {
    if (this.flushScheduled) return;
    this.flushScheduled = true;
    queueMicrotask(() => {
      this.flushScheduled = false;
      this.flushInput();
    });
  }

  private queuePaste(events: InteractiveInputEvent[]): void {
    if (!this.options.interactive || this.stopped) return;
    if (!this.sessionId || this.opened?.policy === "view_only" || !this.options.onBeforePaste) {
      for (const event of events) this.enqueue(event, true);
      return;
    }
    if (this.heldInput !== null) {
      this.heldInput.push({ kind: "paste", events });
      return;
    }
    this.beginPaste(events);
  }

  private beginPaste(events: InteractiveInputEvent[]): HeldInputEntry[] | null {
    // Anything already queued (such as the modifier key-down) came before this paste.
    this.flushInput();
    this.heldInput = events.map((event) => ({ kind: "input", event, trackHeld: true }));
    this.pasteGeneration += 1;
    const generation = this.pasteGeneration;
    let result: Promise<unknown> | void;
    try {
      result = this.options.onBeforePaste?.();
    } catch {
      this.releaseHeldInput(generation);
      return this.heldInput;
    }
    if (!result || typeof (result as Promise<unknown>).then !== "function") {
      this.releaseHeldInput(generation);
      return this.heldInput;
    }
    const waitMs = Math.max(0, this.options.pasteWaitMs ?? DEFAULT_PASTE_WAIT_MS);
    this.pasteTimer = window.setTimeout(() => {
      this.pasteTimer = null;
      this.releaseHeldInput(generation);
    }, waitMs);
    Promise.resolve(result).then(
      () => this.releaseHeldInput(generation),
      () => this.releaseHeldInput(generation),
    );
    return this.heldInput;
  }

  private releaseHeldInput(generation: number): void {
    if (generation !== this.pasteGeneration || this.stopped || this.heldInput === null) return;
    if (this.pasteTimer !== null) {
      window.clearTimeout(this.pasteTimer);
      this.pasteTimer = null;
    }
    const held = this.heldInput;
    this.heldInput = null;
    for (let i = 0; i < held.length; i += 1) {
      const entry = held[i]!;
      if (entry.kind === "input") {
        this.pushPending(entry.event, entry.trackHeld);
      } else {
        const nextHeld = this.beginPaste(entry.events);
        if (nextHeld !== null) {
          nextHeld.push(...held.slice(i + 1));
          return;
        }
      }
    }
    this.flushInput();
  }

  private dropHeldInput(): void {
    // A button let go meanwhile was pressed before: the guest must still hear of it.
    for (const entry of this.heldInput ?? []) {
      if (entry.kind === "input" && entry.event.kind === "pointer" && (entry.event.phase === "up" || entry.event.phase === "cancel")) {
        this.pushPending(entry.event, false);
      }
    }
    this.heldInput = null;
    this.pasteGeneration += 1;
    if (this.pasteTimer !== null) {
      window.clearTimeout(this.pasteTimer);
      this.pasteTimer = null;
    }
  }

  private flushInput(): void {
    const events = this.pending;
    this.pending = [];
    if (!this.attached) {
      for (const event of events) {
        const change = pressOrRelease(event);
        if (change && !change.down && this.sentDown.delete(change.name)) this.owed.push(event);
      }
      return;
    }
    if (this.opened?.policy === "view_only") return;
    for (const batch of inputBatches(events)) this.sendInput(batch);
  }

  private sendInput(events: InteractiveInputEvent[]): void {
    for (const event of events) {
      const change = pressOrRelease(event);
      if (change?.down) this.sentDown.add(change.name);
      else if (change) this.sentDown.delete(change.name);
    }
    this.send("interactive_input", {
      session_id: this.sessionId,
      first_sequence: this.sequencer.take(events.length),
      events,
    });
  }

  private wireInput(): void {
    const canvas = this.options.canvas;
    canvas.tabIndex = 0;
    const on = <K extends keyof HTMLElementEventMap>(
      type: K,
      handler: (event: HTMLElementEventMap[K]) => void,
      options?: AddEventListenerOptions,
    ) => {
      canvas.addEventListener(type, handler as EventListener, options);
      this.detachInput.push(() => canvas.removeEventListener(type, handler as EventListener, options));
    };
    const point = (event: MouseEvent) => normalizePoint(event.clientX, event.clientY, surfaceContentRect(canvas));
    const queueAll = (events: InteractiveInputEvent[]) => {
      for (const event of events) this.queueInput(event);
    };
    on("pointermove", (event) => {
      queueAll(this.heldButtons.move(event));
      const now = performance.now();
      if (now - this.lastMove < POINTER_MOVE_INTERVAL_MS) return;
      this.lastMove = now;
      this.queueInput({ kind: "pointer", phase: "move", button: null, ...point(event), modifiers: modifiersOf(event) });
    });
    on("pointerdown", (event) => {
      canvas.focus();
      queueAll(this.heldButtons.down(event));
      event.preventDefault();
      // A drag that ends outside the canvas still ends here.
      canvas.setPointerCapture?.(event.pointerId);
    });
    on("pointerup", (event) => queueAll(this.heldButtons.up(event)));
    on("pointercancel", () => queueAll(this.heldButtons.cancel()));
    on("contextmenu", (event) => event.preventDefault());
    on(
      "wheel",
      (event) => {
        if (this.options.scrollNeedsFocus && document.activeElement !== canvas) return;
        event.preventDefault();
        this.queueInput({
          kind: "scroll",
          ...point(event),
          delta_x: event.deltaX,
          delta_y: event.deltaY,
          phase: "none",
          momentum_phase: "none",
          precise: event.deltaMode === 0,
        });
      },
      { passive: false },
    );
    const sides = new CommandSides();
    /** What went down for each physical key: its release can carry another
     * name (Ctrl+C with Ctrl let go first). */
    const pressed = new Map<string, string>();
    const mapSent = (input: InteractiveInputEvent | null, asSuper: boolean): InteractiveInputEvent | null => {
      if (!input) return null;
      return this.options.metaAsControl && !asSuper ? commandAsControl(input) : input;
    };
    on("keydown", (event) => {
      event.preventDefault();
      const asSuper = sides.rightOnly(event, "down");
      const events: InteractiveInputEvent[] = [];
      const down = mapSent(keyEventToInput(event, "down"), asSuper);
      if (down) events.push(down);
      const whole = this.options.wholeCommandChords && event.metaKey && !MODIFIER_KEYS.has(event.key);
      if (down?.kind === "key" && !whole) pressed.set(event.code || event.key, down.key);
      if (whole) {
        const up = mapSent(keyEventToInput(event, "up"), asSuper);
        if (up) events.push(up);
      }
      if (events.length === 0) return;
      if (this.options.onBeforePaste && isPasteShortcut(event, Boolean(this.options.metaAsControl && asSuper))) {
        this.queuePaste(events);
        return;
      }
      for (const sent of events) this.enqueue(sent, true);
    });
    on("keyup", (event) => {
      event.preventDefault();
      const asSuper = sides.rightOnly(event, "up");
      const code = event.code || event.key;
      const key = pressed.get(code);
      pressed.delete(code);
      const sent =
        key === undefined
          ? mapSent(keyEventToInput(event, "up"), asSuper)
          : mapSent({ kind: "key", key, state: "up", modifiers: modifiersOf(event), repeat: false }, asSuper);
      if (sent) this.enqueue(sent.kind === "key" && key !== undefined ? { ...sent, key } : sent, true);
    });
    // Focus loss (a click elsewhere, the window deactivated, a host shortcut
    // such as Super+N that moves focus away): the key-ups go elsewhere, so
    // the Space would keep those keys held. Release them now.
    on("blur", () => {
      sides.reset();
      pressed.clear();
      this.dropHeldInput();
      this.releaseHeldKeys();
    });
  }

  /** Sends the key-up of every key this viewer pressed and has not released,
   * each in a batch of its own after the input already queued: a guest stops
   * a batch at its first failed event (a key it can't map), and that must not
   * keep the other keys held. */
  private releaseHeldKeys(): void {
    const releases = this.heldKeys.releaseAll();
    if (releases.length === 0) return;
    this.flushInput();
    if (!this.options.interactive) return;
    for (const event of releases) {
      this.pushPending(event, false);
      this.flushInput();
    }
  }
}

/** The key or button `event` presses or releases, if it does. */
function pressOrRelease(event: InteractiveInputEvent): { name: string; down: boolean } | null {
  if (event.kind === "key") return { name: `key ${event.key}`, down: event.state === "down" };
  if (event.kind !== "pointer" || event.phase === "move" || !event.button) return null;
  return { name: `button ${event.button}`, down: event.phase === "down" };
}

/** Keys that only change the modifiers. */
const MODIFIER_KEYS = new Set(["Meta", "OS", "Shift", "Alt", "Control"]);

/**
 * Whether a key-down is a paste shortcut (`Ctrl+V`, `Ctrl+Shift+V`, `Cmd+V`,
 * `Cmd+Shift+V`, or `Shift+Insert`). `asSuper` excludes right ⌘ held alone
 * when `metaAsControl` forwards it as Super instead of Control.
 */
export function isPasteShortcut(
  event: Pick<KeyboardEvent, "key" | "ctrlKey" | "metaKey" | "shiftKey" | "altKey" | "repeat"> & {
    getModifierState?: (key: string) => boolean;
  },
  asSuper = false,
): boolean {
  if (event.repeat || event.altKey || event.getModifierState?.("AltGraph")) return false;
  const key = event.key.toLowerCase();
  if (key === "insert") return event.shiftKey && !event.ctrlKey && !event.metaKey;
  if (key !== "v") return false;
  if (event.ctrlKey === event.metaKey) return false;
  if (event.metaKey && asSuper) return false;
  return true;
}

/** A key as a Linux or Windows guest takes it from a Mac: ⌘ as Control. */
export function commandAsControl(input: InteractiveInputEvent): InteractiveInputEvent {
  if (input.kind !== "key") return input;
  return {
    ...input,
    key: input.key === "meta" ? "control" : input.key,
    modifiers: [...new Set(input.modifiers.map((m) => (m === "command" ? "control" : m)))],
  };
}

function safeContext(canvas: HTMLCanvasElement): CanvasRenderingContext2D | null {
  try {
    return canvas.getContext("2d", { alpha: false });
  } catch {
    return null;
  }
}

function closeReason(code: number): string {
  switch (code) {
    case 4404:
      return "the stream session was closed";
    case 4410:
      return "the window is gone";
    case 4429:
      return "too many viewers on this stream";
    default:
      return `closed (${code})`;
  }
}
