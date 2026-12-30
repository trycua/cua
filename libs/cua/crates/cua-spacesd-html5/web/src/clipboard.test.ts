// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it, vi } from "vitest";

import { ClipboardSync, isEmpty, sameContent, type ClipContent, type ClipboardOffer } from "./clipboard";
import type { Api } from "./api";
import type { InteractiveInputEvent } from "./core/mediaWire";
import { InputController } from "./input";
import { floatToS16le, resample } from "./mic";

describe("clipboard content", () => {
  it("compares text and image flavors", () => {
    expect(sameContent({ text: "a" }, { text: "a" })).toBe(true);
    expect(sameContent({ text: "a" }, { text: "b" })).toBe(false);
    expect(sameContent({ png: new Uint8Array([1, 2]) }, { png: new Uint8Array([1, 2]) })).toBe(true);
    expect(sameContent({ png: new Uint8Array([1, 2]) }, { png: new Uint8Array([1, 3]) })).toBe(false);
    expect(sameContent({ text: "a", png: new Uint8Array([1]) }, { text: "a" })).toBe(false);
    expect(sameContent(null, null)).toBe(true);
    expect(isEmpty({})).toBe(true);
  });
});

describe("mic PCM", () => {
  it("interleaves planes as s16le", () => {
    const bytes = floatToS16le([new Float32Array([1, -1]), new Float32Array([0, 0.5])]);
    const v = new DataView(bytes.buffer);
    expect([v.getInt16(0, true), v.getInt16(2, true), v.getInt16(4, true), v.getInt16(6, true)]).toEqual([32767, 0, -32768, 16383]);
  });
});

describe("mic resampling", () => {
  it("keeps length ratios and endpoints", () => {
    const x = new Float32Array([0, 1, 0, -1]);
    expect(resample(x, 48000, 48000)).toBe(x);
    const up = resample(x, 44100, 48000);
    expect(up.length).toBe(Math.round((4 * 48000) / 44100));
    expect(up[0]).toBe(0);
  });
});

describe("explicit clipboard paste", () => {
  it.each(["text", "image"] as const)("restores repeated %s before releasing the paste shortcut", async (flavor) => {
    const original: ClipContent = flavor === "text" ? { text: "A" } : { png: new Uint8Array([1, 2]) };
    let guest = original;
    let generation = 0n;
    let finishWrite: (() => void) | undefined;
    const setClipboard = vi.fn(async ({ content }: { content: { text?: string; imagePng?: Uint8Array } }) => {
      if (generation > 0n) await new Promise<void>((resolve) => { finishWrite = resolve; });
      guest = flavor === "text" ? { text: content.text } : { png: content.imagePng };
      return { generation: ++generation };
    });
    const getClipboard = vi.fn();
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard } } as unknown as Api,
      mode: "view",
      isViewing: () => true,
    });
    await sync.setGuest(original);
    // A guest copy happens before the viewer's next clipboard poll.
    guest = flavor === "text" ? { text: "B" } : { png: new Uint8Array([9]) };
    const pasted: typeof original[] = [];
    const surface = document.createElement("div");
    const input = new InputController({
      surface,
      screen: () => surface,
      keyOptions: () => ({ metaAsControl: false }),
      onPaste: (event) => sync.fromPasteEvent(event),
      emit: (event) => {
        if (event.kind === "key" && event.key === "v" && event.state === "down") pasted.push(guest);
      },
    });
    try {
      input.textarea.dispatchEvent(new KeyboardEvent("keydown", {
        key: "v", code: "KeyV", ctrlKey: true, cancelable: true,
      }));
      const paste = new Event("paste", { cancelable: true });
      Object.defineProperty(paste, "clipboardData", { value: {
        getData: () => original.text ?? "",
        items: original.png ? [{
          kind: "file", type: "image/png",
          getAsFile: () => ({ size: original.png!.byteLength, arrayBuffer: async () => original.png!.buffer }),
        }] : [],
      } });
      input.textarea.dispatchEvent(paste);
      await vi.waitFor(() => expect(setClipboard).toHaveBeenCalledTimes(2));
      expect(pasted).toEqual([]);
      finishWrite!();
      await vi.waitFor(() => expect(pasted).toEqual([original]));
      expect(getClipboard).not.toHaveBeenCalled();
    } finally {
      input.dispose();
    }
  });
});

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makePasteEvent(text = "", png?: Uint8Array): ClipboardEvent {
  const paste = new Event("paste", { cancelable: true });
  Object.defineProperty(paste, "clipboardData", {
    value: {
      getData: () => text,
      items: png
        ? [{
            kind: "file",
            type: "image/png",
            getAsFile: () => ({ size: png.byteLength, arrayBuffer: async () => png.slice().buffer }),
          }]
        : [],
    },
  });
  return paste as ClipboardEvent;
}

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 6; i++) await Promise.resolve();
}

describe("clipboard sync hardening", () => {
  it("drops an in-flight poll that finishes after setGuest (including generation reset)", async () => {
    vi.useFakeTimers();
    const stalePoll = deferred<{ generation: bigint; content: { text?: string } }>();
    const getClipboard = vi.fn()
      .mockReturnValueOnce(stalePoll.promise)
      .mockResolvedValueOnce({ generation: 1n, content: { text: "A" } })
      .mockResolvedValueOnce({ generation: 2n, content: { text: "old" } });
    const setClipboard = vi.fn().mockResolvedValue({ generation: 1n });
    const offers: ClipboardOffer[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard } } as unknown as Api,
      mode: "view",
      isViewing: () => true,
      onPrompt: (offer) => offers.push(offer),
    });
    try {
      sync.start();
      await vi.advanceTimersByTimeAsync(0);
      expect(getClipboard).toHaveBeenCalledTimes(1);

      // Even if a daemon restart resets generation from 99n to 1n, the stale poll must be dropped.
      await expect(sync.setGuest({ text: "A" })).resolves.toBe(true);
      stalePoll.resolve({ generation: 99n, content: { text: "old" } });
      await flushMicrotasks();
      expect(offers).toEqual([]);

      // Next poll sees generation 1n ("A"): matches current state, no spurious offer.
      await vi.advanceTimersByTimeAsync(1000);
      expect(getClipboard).toHaveBeenCalledTimes(2);
      expect(offers).toEqual([]);

      // Next poll sees generation 2n ("old"): lastGuest stayed "A" (not "old"), so it prompts.
      await vi.advanceTimersByTimeAsync(1000);
      expect(getClipboard).toHaveBeenCalledTimes(3);
      expect(offers).toHaveLength(1);
      expect(offers[0]?.content).toEqual({ text: "old" });
    } finally {
      sync.stop();
      vi.useRealTimers();
    }
  });

  it("ignores out-of-order concurrent setGuest responses so state cannot rewind", async () => {
    vi.useFakeTimers();
    const first = deferred<{ generation: bigint }>();
    const second = deferred<{ generation: bigint }>();
    const setClipboard = vi.fn()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);
    const getClipboard = vi.fn()
      .mockResolvedValueOnce({ generation: 2n, content: { text: "marker" } })
      .mockResolvedValueOnce({ generation: 3n, content: { text: "A" } });
    const synced: ClipContent[] = [];
    const offers: ClipboardOffer[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard } } as unknown as Api,
      mode: "view",
      isViewing: () => true,
      onSynced: (_dir, content) => synced.push(content),
      onPrompt: (offer) => offers.push(offer),
    });
    try {
      sync.start();
      const p1 = sync.setGuest({ text: "A" });
      const p2 = sync.setGuest({ text: "B" });

      second.resolve({ generation: 2n });
      await expect(p2).resolves.toBe(true);
      first.resolve({ generation: 1n });
      await expect(p1).resolves.toBe(true);

      expect(synced).toEqual([{ text: "B" }]);

      // Same generation 2n is skipped even with a different payload (proves generation stayed 2n).
      await vi.advanceTimersByTimeAsync(0);
      expect(offers).toEqual([]);

      // Because lastGuest stayed "B" (not rewound to "A"), a later guest copy of "A" is noticed.
      await vi.advanceTimersByTimeAsync(1000);
      expect(offers).toHaveLength(1);
      expect(offers[0]?.content).toEqual({ text: "A" });
    } finally {
      sync.stop();
      vi.useRealTimers();
    }
  });

  it("clears needsBaseline on setGuest so a later initial poll does not overwrite it as baseline", async () => {
    vi.useFakeTimers();
    const getClipboard = vi.fn()
      .mockResolvedValueOnce({ generation: 2n, content: { text: "guest-copy" } });
    const setClipboard = vi.fn().mockResolvedValue({ generation: 1n });
    const offers: ClipboardOffer[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard } } as unknown as Api,
      mode: "view",
      isViewing: () => true,
      onPrompt: (offer) => offers.push(offer),
    });
    try {
      // start() sets needsBaseline = true and schedules the initial poll on a 0ms timer.
      sync.start();
      await expect(sync.setGuest({ text: "host-paste" })).resolves.toBe(true);

      // The first poll now runs after setGuest: because needsBaseline was cleared,
      // "guest-copy" is treated as a real change rather than silently baselined.
      await vi.advanceTimersByTimeAsync(0);
      expect(getClipboard).toHaveBeenCalledTimes(1);
      expect(offers).toHaveLength(1);
      expect(offers[0]?.content).toEqual({ text: "guest-copy" });
    } finally {
      sync.stop();
      vi.useRealTimers();
    }
  });

  it("does not mutate the caller's content when text exceeds 1 MiB", async () => {
    const oversized = "x".repeat(1024 * 1024 + 1);
    const setClipboard = vi.fn().mockResolvedValue({ generation: 1n });
    const errors: string[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard: vi.fn() } } as unknown as Api,
      onError: (msg) => errors.push(msg),
    });

    const textOnly: ClipContent = { text: oversized };
    await expect(sync.setGuest(textOnly)).resolves.toBe(false);
    expect(textOnly.text).toBe(oversized);
    expect(setClipboard).not.toHaveBeenCalled();

    const png = new Uint8Array([1, 2, 3]);
    const mixed: ClipContent = { text: oversized, png };
    await expect(sync.setGuest(mixed)).resolves.toBe(true);
    expect(mixed.text).toBe(oversized);
    expect(mixed.png).toBe(png);
    expect(setClipboard).toHaveBeenCalledTimes(1);
    expect(setClipboard).toHaveBeenCalledWith({
      content: { text: undefined, imagePng: png, filePaths: [] },
    });
    expect(errors).toEqual([
      "clipboard text over 1 MiB was not sent",
      "clipboard text over 1 MiB was not sent",
    ]);
  });

  it("handles setClipboard rejection cleanly and suppresses stale Ctrl+V without wedging keys", async () => {
    const unhandled: unknown[] = [];
    const onWindowUnhandled = (event: PromiseRejectionEvent) => unhandled.push(event.reason);
    const onNodeUnhandled = (reason: unknown) => unhandled.push(reason);
    const nodeProcess = (globalThis as unknown as {
      process?: {
        on(event: string, listener: (reason: unknown) => void): void;
        off(event: string, listener: (reason: unknown) => void): void;
      };
    }).process;
    window.addEventListener("unhandledrejection", onWindowUnhandled);
    nodeProcess?.on("unhandledRejection", onNodeUnhandled);

    const setClipboard = vi.fn()
      .mockResolvedValueOnce({ generation: 1n })
      .mockRejectedValueOnce(new Error("rpc unavailable"))
      .mockResolvedValueOnce({ generation: 2n });
    const getClipboard = vi.fn()
      .mockResolvedValueOnce({ generation: 1n, content: { text: "marker" } })
      .mockResolvedValueOnce({ generation: 2n, content: { text: "B" } });
    const errors: string[] = [];
    const offers: ClipboardOffer[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard } } as unknown as Api,
      mode: "view",
      isViewing: () => true,
      onError: (msg) => errors.push(msg),
      onPrompt: (offer) => offers.push(offer),
    });

    const events: InteractiveInputEvent[] = [];
    const surface = document.createElement("div");
    const input = new InputController({
      surface,
      screen: () => surface,
      keyOptions: () => ({ metaAsControl: false }),
      onPaste: (event) => sync.fromPasteEvent(event),
      emit: (event) => events.push(event),
    });
    const key = (type: string, init: KeyboardEventInit) =>
      input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    try {
      await expect(sync.setGuest({ text: "A" })).resolves.toBe(true);

      // Failed paste: Ctrl goes down, V is held and cancelled on rejection, Ctrl releases cleanly.
      key("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true });
      key("keydown", { key: "v", code: "KeyV", ctrlKey: true });
      input.textarea.dispatchEvent(makePasteEvent("B"));
      await vi.waitFor(() => expect(errors).toEqual(["clipboard: rpc unavailable"]));
      await flushMicrotasks();
      key("keyup", { key: "v", code: "KeyV", ctrlKey: true });
      key("keyup", { key: "Control", code: "ControlLeft" });

      expect(events.map((e) => (e.kind === "key" ? `${e.key}:${e.state}` : e.kind))).toEqual([
        "control:down",
        "control:up",
      ]);

      // Previous generation (1n) and lastGuest ("A") were preserved.
      vi.useFakeTimers();
      sync.start();
      await vi.advanceTimersByTimeAsync(0);
      expect(offers).toEqual([]);
      await vi.advanceTimersByTimeAsync(1000);
      expect(offers).toHaveLength(1);
      expect(offers[0]?.content).toEqual({ text: "B" });
      vi.useRealTimers();
      sync.stop();

      // A subsequent paste recovers cleanly and sends Ctrl+V.
      events.length = 0;
      key("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true });
      key("keydown", { key: "v", code: "KeyV", ctrlKey: true });
      input.textarea.dispatchEvent(makePasteEvent("C"));
      await vi.waitFor(() =>
        expect(events.map((e) => (e.kind === "key" ? `${e.key}:${e.state}` : e.kind))).toEqual([
          "control:down",
          "v:down",
          "v:up",
        ]),
      );
      key("keyup", { key: "Control", code: "ControlLeft" });
      expect(events.at(-1)).toMatchObject({ kind: "key", key: "control", state: "up" });
      expect(unhandled).toEqual([]);
    } finally {
      vi.useRealTimers();
      sync.stop();
      input.dispose();
      window.removeEventListener("unhandledrejection", onWindowUnhandled);
      nodeProcess?.off("unhandledRejection", onNodeUnhandled);
    }
  });

  it("suppresses stale Ctrl+V when onPaste throws or blur interrupts an in-flight paste", async () => {
    const events: InteractiveInputEvent[] = [];
    const surface = document.createElement("div");
    let gate = deferred<boolean>();
    let mode: "reject" | "throw" | "gate" = "reject";
    const input = new InputController({
      surface,
      screen: () => surface,
      keyOptions: () => ({ metaAsControl: false }),
      onPaste: () => {
        if (mode === "reject") return Promise.reject(new Error("boom"));
        if (mode === "throw") throw new Error("sync boom");
        return gate.promise;
      },
      emit: (event) => events.push(event),
    });
    const key = (type: string, init: KeyboardEventInit) =>
      input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    try {
      key("keydown", { key: "v", code: "KeyV", ctrlKey: true });
      input.textarea.dispatchEvent(makePasteEvent("A"));
      await flushMicrotasks();
      expect(events).toEqual([]);

      mode = "throw";
      key("keydown", { key: "v", code: "KeyV", ctrlKey: true });
      input.textarea.dispatchEvent(makePasteEvent("A"));
      await flushMicrotasks();
      expect(events).toEqual([]);

      // Focus loss while onPaste is pending releases held modifier and cancels the paste shortcut.
      mode = "gate";
      gate = deferred<boolean>();
      key("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true });
      key("keydown", { key: "v", code: "KeyV", ctrlKey: true });
      input.textarea.dispatchEvent(makePasteEvent("A"));
      input.textarea.dispatchEvent(new FocusEvent("blur"));
      gate.resolve(true);
      await flushMicrotasks();
      expect(events.map((e) => (e.kind === "key" ? `${e.key}:${e.state}` : e.kind))).toEqual([
        "control:down",
        "control:up",
      ]);
    } finally {
      input.dispose();
    }
  });

  it("reports offer().answer() setClipboard rejections via onError without rejecting", async () => {
    const setClipboard = vi.fn().mockRejectedValue(new Error("denied"));
    const errors: string[] = [];
    const offers: ClipboardOffer[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard: vi.fn() } } as unknown as Api,
      mode: "ask",
      isViewing: () => true,
      onPrompt: (offer) => offers.push(offer),
      onError: (msg) => errors.push(msg),
    });
    await sync.fromPasteEvent(makePasteEvent("secret"));
    expect(offers).toHaveLength(1);
    await expect(offers[0]!.answer("once")).resolves.toBe(false);
    expect(errors).toEqual(["clipboard: denied"]);
  });

  it("moves nothing after stop: not an answer on its way, nor an open offer", async () => {
    vi.useFakeTimers();
    const origClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    try {
      const late = deferred<{ generation: bigint; content: { text?: string } }>();
      const getClipboard = vi.fn()
        .mockResolvedValueOnce({ generation: 1n, content: { text: "before" } })
        .mockReturnValueOnce(late.promise);
      const following = new ClipboardSync({ api: { computer: { getClipboard } } as unknown as Api, mode: "on" });
      following.start();
      await vi.advanceTimersByTimeAsync(1000);
      expect(getClipboard).toHaveBeenCalledTimes(2);
      following.stop();
      late.resolve({ generation: 2n, content: { text: "guest" } });
      await flushMicrotasks();
      expect(writeText).not.toHaveBeenCalled();

      const setClipboard = vi.fn().mockResolvedValue({ generation: 1n });
      const offers: ClipboardOffer[] = [];
      const onOfferCleared = vi.fn();
      const asking = new ClipboardSync({
        api: { computer: { setClipboard, getClipboard: vi.fn() } } as unknown as Api,
        mode: "ask",
        isViewing: () => true,
        onPrompt: (offer) => offers.push(offer),
        onOfferCleared,
      });
      await asking.fromPasteEvent(makePasteEvent("secret"));
      asking.stop();
      expect(onOfferCleared).toHaveBeenCalledTimes(1);
      await expect(offers[0]!.answer("once")).resolves.toBe(false);
      expect(setClipboard).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
      if (origClipboard) Object.defineProperty(navigator, "clipboard", origClipboard);
      else delete (navigator as { clipboard?: unknown }).clipboard;
    }
  });

  it("does not paste stale guest content for an image that is too large to send", async () => {
    const setClipboard = vi.fn().mockResolvedValue({ generation: 1n });
    const errors: string[] = [];
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard: vi.fn() } } as unknown as Api,
      mode: "on",
      onError: (message) => errors.push(message),
    });
    const large = new Uint8Array(16 * 1024 * 1024 + 1);
    await expect(sync.fromPasteEvent(makePasteEvent("", large))).resolves.toBe(false);
    expect(setClipboard).not.toHaveBeenCalled();
    // Its text still goes.
    await expect(sync.fromPasteEvent(makePasteEvent("caption", large))).resolves.toBe(true);
    expect(setClipboard).toHaveBeenCalledTimes(1);
    expect(errors).toEqual(Array(2).fill("clipboard image over 16 MiB was not sent"));
  });

  it("enforces clipboard=off, isViewing=false, and clipboard=ask gating in fromPasteEvent", async () => {
    const setClipboard = vi.fn().mockResolvedValue({ generation: 1n });
    const prompts: ClipboardOffer[] = [];
    const api = { computer: { setClipboard, getClipboard: vi.fn() } } as unknown as Api;

    const off = new ClipboardSync({ api, mode: "off", isViewing: () => true, onPrompt: (o) => prompts.push(o) });
    await expect(off.fromPasteEvent(makePasteEvent("A"))).resolves.toBe(true);
    expect(setClipboard).not.toHaveBeenCalled();
    expect(prompts).toEqual([]);

    const hidden = new ClipboardSync({ api, mode: "view", isViewing: () => false, onPrompt: (o) => prompts.push(o) });
    await expect(hidden.fromPasteEvent(makePasteEvent("A"))).resolves.toBe(true);
    expect(setClipboard).not.toHaveBeenCalled();
    expect(prompts).toEqual([]);

    const ask = new ClipboardSync({ api, mode: "ask", isViewing: () => true, onPrompt: (o) => prompts.push(o) });
    await expect(ask.fromPasteEvent(makePasteEvent("A"))).resolves.toBe(true);
    expect(setClipboard).not.toHaveBeenCalled();
    expect(prompts).toHaveLength(1);
    expect(prompts[0]?.direction).toBe("to-guest");
    expect(prompts[0]?.content).toEqual({ text: "A" });
    await expect(prompts[0]!.answer("once")).resolves.toBe(true);
    expect(setClipboard).toHaveBeenCalledTimes(1);
  });

  it("deduplicates unchanged host content in pushHostIfReadable (mode=on) and retries after failure", async () => {
    const origClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    const origPermissions = Object.getOwnPropertyDescriptor(navigator, "permissions");
    let hostText = "A";
    Object.defineProperty(navigator, "permissions", {
      configurable: true,
      value: { query: vi.fn().mockResolvedValue({ state: "granted" }) },
    });
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        read: vi.fn(async () => [{
          types: ["text/plain"],
          getType: async () => ({ text: async () => hostText }),
        }]),
      },
    });
    const setClipboard = vi.fn()
      .mockRejectedValueOnce(new Error("transient"))
      .mockResolvedValue({ generation: 1n });
    const getClipboard = vi.fn().mockResolvedValue({ generation: 1n, content: { text: "A" } });
    const sync = new ClipboardSync({
      api: { computer: { setClipboard, getClipboard } } as unknown as Api,
      mode: "on",
      onError: () => {},
    });
    try {
      sync.start();
      // First push fails: lastPushed must not be updated, so the next push retries.
      await sync.pushHostIfReadable();
      expect(setClipboard).toHaveBeenCalledTimes(1);

      await sync.pushHostIfReadable();
      expect(setClipboard).toHaveBeenCalledTimes(2);

      // Unchanged host content is deduplicated via lastPushed.
      await sync.pushHostIfReadable();
      expect(setClipboard).toHaveBeenCalledTimes(2);

      // Changed host content is pushed.
      hostText = "B";
      await sync.pushHostIfReadable();
      expect(setClipboard).toHaveBeenCalledTimes(3);
    } finally {
      sync.stop();
      if (origClipboard) Object.defineProperty(navigator, "clipboard", origClipboard);
      else delete (navigator as { clipboard?: unknown }).clipboard;
      if (origPermissions) Object.defineProperty(navigator, "permissions", origPermissions);
      else delete (navigator as { permissions?: unknown }).permissions;
    }
  });
});
