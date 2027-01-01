// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { Viewer } from "./viewer";

class MockSocket {
  static OPEN = 1;
  static last: MockSocket;
  readyState = MockSocket.OPEN;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  constructor() {
    MockSocket.last = this;
  }
  send(): void {}
  close(): void {}
  server(type: string, payload: unknown): void {
    this.onmessage?.({ data: JSON.stringify({ type, payload }) });
  }
}

beforeEach(() => {
  vi.stubGlobal("WebSocket", MockSocket);
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

/** A viewer attached to a stream, with its microphone on. */
function recording() {
  const viewer = new Viewer(document.createElement("div"));
  const mic = { stop: vi.fn() };
  const inside = viewer as unknown as {
    support: object;
    presence: object;
    mic: object | null;
    state: { mic: boolean };
    attach(ticket: { wsUrl: string }): void;
  };
  inside.support = { audioWorklet: false };
  inside.presence = {};
  inside.attach({ wsUrl: "ws://h/media?ticket=t" });
  MockSocket.last.server("session_opened", { session_id: "m-1" });
  inside.mic = mic;
  inside.state.mic = true;
  return { inside, mic, socket: MockSocket.last };
}

describe("Viewer microphone", () => {
  it.each<[string, (socket: MockSocket) => void]>([
    ["the stream ends", (s) => s.onclose?.({ code: 4410 })],
    ["the desktop is gone", (s) => s.server("lifecycle", { event: { kind: "closed" } })],
    ["the sandbox refuses it", (s) => s.server("error", { code: "audio_uplink_denied" })],
  ])("stops recording when %s", (_name, end) => {
    const { inside, mic, socket } = recording();
    end(socket);
    expect(mic.stop).toHaveBeenCalledOnce();
    expect(inside.mic).toBeNull();
    expect(inside.state.mic).toBe(false);
  });

  it("keeps recording while the stream reconnects", () => {
    const { mic, socket } = recording();
    socket.onclose?.({ code: 1006 });
    expect(mic.stop).not.toHaveBeenCalled();
  });
});
