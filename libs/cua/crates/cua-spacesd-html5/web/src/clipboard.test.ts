// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it, vi } from "vitest";

import { ClipboardSync, isEmpty, sameContent, type ClipContent } from "./clipboard";
import type { Api } from "./api";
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
