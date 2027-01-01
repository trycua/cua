// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { InteractiveInputEvent } from "./core/mediaWire";
import { chord, InputController, mapBeforeInput, mapKey, shortcutKey, type KeyLike } from "./input";

const key = (over: Partial<KeyLike>): KeyLike => ({
  key: "a",
  code: "KeyA",
  shiftKey: false,
  ctrlKey: false,
  altKey: false,
  metaKey: false,
  repeat: false,
  ...over,
});
const opts = { metaAsControl: false };

describe("keyboard mapping", () => {
  it("leaves printable text to the input event", () => {
    expect(mapKey(key({}), "down", opts)).toBeNull();
    expect(mapKey(key({ key: "é", code: "Digit2" }), "down", opts)).toBeNull();
  });

  it("sends named keys and modifiers", () => {
    expect(mapKey(key({ key: "Enter", code: "Enter" }), "down", opts)).toEqual({ kind: "key", key: "enter", state: "down", modifiers: [], repeat: false });
    expect(mapKey(key({ key: "ArrowLeft", code: "ArrowLeft", shiftKey: true }), "down", opts)).toMatchObject({ key: "arrowleft", modifiers: ["shift"] });
    expect(mapKey(key({ key: "F5", code: "F5" }), "up", opts)).toMatchObject({ key: "f5", state: "up" });
    expect(mapKey(key({ key: "Control", code: "ControlLeft", ctrlKey: true }), "down", opts)).toMatchObject({ key: "control", modifiers: [] });
  });

  it("takes shortcut letters from the physical key (any layout)", () => {
    // Ctrl+C on a Russian layout produces "с" (Cyrillic).
    expect(mapKey(key({ key: "с", code: "KeyC", ctrlKey: true }), "down", opts)).toMatchObject({ key: "c", modifiers: ["control"] });
    // AZERTY: the key labelled A is at code KeyQ; the shortcut follows the letter produced? No: physical.
    expect(shortcutKey(key({ key: "a", code: "KeyQ" }))).toBe("q");
    expect(shortcutKey(key({ key: "&", code: "Digit1" }))).toBe("1");
  });

  it("maps Cmd to Ctrl for non-Mac guests when asked", () => {
    const mac = { metaAsControl: true };
    expect(mapKey(key({ key: "v", code: "KeyV", metaKey: true }), "down", mac)).toMatchObject({ key: "v", modifiers: ["control"] });
    expect(mapKey(key({ key: "Meta", code: "MetaLeft", metaKey: true }), "down", mac)).toMatchObject({ key: "control" });
  });

  it("sends the right Cmd held alone as Super, the left as Ctrl", () => {
    const surface = document.createElement("div");
    const sent: InteractiveInputEvent[] = [];
    const input = new InputController({ surface, screen: () => surface, emit: (e) => sent.push(e), keyOptions: () => ({ metaAsControl: true }) });
    const press = (type: string, init: KeyboardEventInit) => input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    press("keydown", { key: "Meta", code: "MetaRight", metaKey: true });
    press("keydown", { key: "q", code: "KeyQ", metaKey: true });
    press("keyup", { key: "q", code: "KeyQ", metaKey: true });
    press("keyup", { key: "Meta", code: "MetaRight" });
    press("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    press("keydown", { key: "w", code: "KeyW", metaKey: true });
    press("keyup", { key: "w", code: "KeyW", metaKey: true });
    press("keyup", { key: "Meta", code: "MetaLeft" });
    input.dispose();
    expect(sent.map((e) => (e.kind === "key" ? `${[...e.modifiers, e.key].join("+")}:${e.state}` : e.kind))).toEqual([
      "meta:down",
      "command+q:down",
      "command+q:up",
      "meta:up",
      "control:down",
      "control+w:down",
      "control+w:up",
      "control:up",
    ]);
  });

  it("forgets the held Cmd keys when the viewer loses focus", () => {
    const surface = document.createElement("div");
    const sent: InteractiveInputEvent[] = [];
    const input = new InputController({ surface, screen: () => surface, emit: (e) => sent.push(e), keyOptions: () => ({ metaAsControl: true }) });
    const press = (type: string, init: KeyboardEventInit) => input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    press("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    input.textarea.dispatchEvent(new FocusEvent("blur"));
    sent.length = 0;
    press("keydown", { key: "Meta", code: "MetaRight", metaKey: true });
    press("keydown", { key: "Enter", code: "Enter", metaKey: true });
    expect(sent.map((e) => (e.kind === "key" ? `${[...e.modifiers, e.key].join("+")}:${e.state}` : e.kind))).toEqual([
      "meta:down",
      "command+enter:down",
    ]);
    input.dispose();
  });

  it("sends the right Cmd+V to the guest as Super+V, not as a paste", () => {
    const surface = document.createElement("div");
    const sent: InteractiveInputEvent[] = [];
    const pasted: ClipboardEvent[] = [];
    const input = new InputController({
      surface,
      screen: () => surface,
      emit: (e) => sent.push(e),
      keyOptions: () => ({ metaAsControl: true }),
      onPaste: (e) => void pasted.push(e),
    });
    const press = (type: string, init: KeyboardEventInit) => input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    press("keydown", { key: "Meta", code: "MetaRight", metaKey: true });
    expect(press("keydown", { key: "v", code: "KeyV", metaKey: true })).toBe(false);
    expect(sent.at(-1)).toMatchObject({ key: "v", state: "down", modifiers: ["command"] });
    input.dispose();
    expect(pasted).toEqual([]);
  });

  it("pastes with the right Cmd+V on a guest that keeps Cmd", () => {
    const surface = document.createElement("div");
    const sent: InteractiveInputEvent[] = [];
    const input = new InputController({
      surface,
      screen: () => surface,
      emit: (e) => sent.push(e),
      keyOptions: () => ({ metaAsControl: false }),
      onPaste: () => {},
    });
    const press = (type: string, init: KeyboardEventInit) => input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    press("keydown", { key: "Meta", code: "MetaRight", metaKey: true });
    expect(press("keydown", { key: "v", code: "KeyV", metaKey: true })).toBe(true);
    expect(sent.map((e) => (e.kind === "key" ? e.key : e.kind))).toEqual(["meta"]);
    input.dispose();
  });

  it("treats AltGr and IME composition as text", () => {
    const altGr = key({ key: "@", code: "KeyQ", ctrlKey: true, altKey: true, getModifierState: (m) => m === "AltGraph" });
    expect(mapKey(altGr, "down", opts)).toBeNull();
    expect(mapKey(key({ key: "Process", keyCode: 229 }), "down", opts)).toBeNull();
    expect(mapKey(key({ key: "Dead", code: "Quote" }), "down", opts)).toBeNull();
  });

  it("maps soft keyboard input", () => {
    expect(mapBeforeInput("insertText", "hé")).toEqual([{ kind: "text_commit", text: "hé" }]);
    expect(mapBeforeInput("insertLineBreak", null).map((e) => (e.kind === "key" ? `${e.key}:${e.state}` : ""))).toEqual(["enter:down", "enter:up"]);
    expect(mapBeforeInput("deleteContentBackward", null)[0]).toMatchObject({ key: "backspace" });
    expect(mapBeforeInput("formatBold", null)).toEqual([]);
  });

  it("builds chords that release in reverse", () => {
    const events = chord(["control", "alt", "delete"]).map((e) => (e.kind === "key" ? `${e.key}:${e.state}` : ""));
    expect(events).toEqual(["control:down", "alt:down", "delete:down", "delete:up", "alt:up", "control:up"]);
  });
});

describe("held keys and buttons", () => {
  function controller(wholeCommandChords = false) {
    const surface = document.createElement("div");
    const sent: string[] = [];
    const input = new InputController({
      surface,
      screen: () => surface,
      emit: (e) => {
        if (e.kind === "key") sent.push(`${e.key}:${e.state}`);
        else if (e.kind === "pointer" && e.phase !== "move") sent.push(`${e.button}:${e.phase}`);
      },
      keyOptions: () => ({ metaAsControl: true }),
      wholeCommandChords,
    });
    const press = (type: string, init: KeyboardEventInit) => input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    const mouse = (type: string, button: number, buttons: number) => {
      const event = new MouseEvent(type, { button, buttons, cancelable: true });
      Object.defineProperties(event, { pointerType: { value: "mouse" }, pointerId: { value: 1 } });
      surface.dispatchEvent(event);
    };
    return { input, sent, press, mouse };
  }

  it("releases a Cmd chord whose keyup never comes", () => {
    const { input, sent, press } = controller(true);
    press("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    press("keydown", { key: "s", code: "KeyS", metaKey: true });
    // Chromium on macOS fires no keyup for S here.
    press("keyup", { key: "Meta", code: "MetaLeft" });
    expect(sent).toEqual(["control:down", "s:down", "s:up", "control:up"]);
    input.dispose();
    expect(sent).toHaveLength(4);
  });

  it("releases a key pressed before Cmd and let go while it was held", () => {
    const { input, sent, press } = controller(true);
    press("keydown", { key: "ArrowDown", code: "ArrowDown" });
    press("keydown", { key: "Meta", code: "MetaLeft", metaKey: true });
    press("keyup", { key: "Meta", code: "MetaLeft" });
    expect(sent).toEqual(["arrowdown:down", "control:down", "arrowdown:up", "control:up"]);
    input.dispose();
  });

  it("follows a second button pressed and let go during a press", () => {
    const { input, sent, mouse } = controller();
    mouse("pointerdown", 0, 1);
    mouse("pointermove", 2, 3);
    mouse("pointermove", 0, 2); // the left one is let go first
    mouse("pointerup", 2, 0);
    expect(sent).toEqual(["left:down", "right:down", "left:up", "right:up"]);
    input.dispose();
    expect(sent).toHaveLength(4);
  });

  it("lets go of the buttons when the press is taken away or the viewer closes", () => {
    const { input, sent, mouse } = controller();
    mouse("pointerdown", 0, 1);
    mouse("pointercancel", 0, 0);
    expect(sent).toEqual(["left:down", "left:cancel"]);
    mouse("pointerdown", 2, 2);
    input.dispose();
    expect(sent).toEqual(["left:down", "left:cancel", "right:down", "right:cancel"]);
  });
});

describe("input made after a paste", () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  /** A controller whose guest takes each pasted clipboard when the test says so. */
  function controller() {
    const surface = document.createElement("div");
    const sent: string[] = [];
    const answers: Array<(ok: boolean) => void> = [];
    const input = new InputController({
      surface,
      screen: () => surface,
      emit: (e) => {
        if (e.kind === "key") sent.push(`${e.key}:${e.state}`);
        else if (e.kind === "text_commit") sent.push(e.text);
        else if (e.kind === "pointer" && e.phase !== "move") sent.push(`${e.button}:${e.phase}`);
      },
      keyOptions: () => ({ metaAsControl: false }),
      onPaste: () => new Promise<boolean>((resolve) => answers.push(resolve)),
    });
    const press = (type: string, init: KeyboardEventInit) => input.textarea.dispatchEvent(new KeyboardEvent(type, { cancelable: true, ...init }));
    const pasteEvent = (text: string) => {
      // As in a browser: the data can be read only while the event is dispatched.
      let readable = true;
      const event = new Event("paste", { cancelable: true });
      Object.defineProperty(event, "clipboardData", { value: { getData: () => (readable ? text : ""), items: [] } });
      input.textarea.dispatchEvent(event);
      readable = false;
    };
    const paste = () => {
      press("keydown", { key: "v", code: "KeyV", ctrlKey: true });
      pasteEvent("clip");
    };
    const type = (data: string) => input.textarea.dispatchEvent(new InputEvent("beforeinput", { inputType: "insertText", data, cancelable: true }));
    const enter = () => {
      press("keydown", { key: "Enter", code: "Enter" });
      press("keyup", { key: "Enter", code: "Enter" });
    };
    const click = () => {
      for (const [name, buttons] of [["pointerdown", 1], ["pointerup", 0]] as const) {
        const event = new MouseEvent(name, { button: 0, buttons, cancelable: true });
        Object.defineProperties(event, { pointerType: { value: "mouse" }, pointerId: { value: 1 } });
        surface.dispatchEvent(event);
      }
    };
    const answer = async (n: number, ok = true) => {
      answers[n]!(ok);
      await vi.advanceTimersByTimeAsync(0);
    };
    return { input, sent, press, paste, pasteEvent, type, enter, click, answer };
  }

  it("reaches the guest after the paste, in order", async () => {
    const c = controller();
    c.paste();
    c.type("a");
    c.enter();
    c.click();
    expect(c.sent).toEqual([]);
    await c.answer(0);
    expect(c.sent).toEqual(["v:down", "v:up", "a", "enter:down", "enter:up", "left:down", "left:up"]);
    c.input.dispose();
  });

  it("keeps its place between two pastes", async () => {
    const c = controller();
    c.paste();
    c.type("a");
    c.paste();
    c.type("b");
    await c.answer(1);
    expect(c.sent).toEqual([]);
    await c.answer(0);
    expect(c.sent).toEqual(["v:down", "v:up", "a", "v:down", "v:up", "b"]);
    c.input.dispose();
  });

  it("still goes when the paste fails, the guest does not answer or focus is lost", async () => {
    const failed = controller();
    failed.paste();
    failed.type("a");
    await failed.answer(0, false);
    expect(failed.sent).toEqual(["a"]);
    failed.input.dispose();

    const silent = controller();
    silent.paste();
    silent.type("a");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(silent.sent).toEqual(["a"]);
    await silent.answer(0); // late, but not lost
    expect(silent.sent).toEqual(["a", "v:down", "v:up"]);
    silent.input.dispose();

    const left = controller();
    left.paste();
    left.press("keydown", { key: "ArrowDown", code: "ArrowDown" });
    left.input.textarea.dispatchEvent(new FocusEvent("blur"));
    expect(left.sent).toEqual(["arrowdown:down", "arrowdown:up"]);
    await left.answer(0);
    expect(left.sent).toHaveLength(2);
    left.input.dispose();
  });

  it("types the text of a paste made without the shortcut", async () => {
    const c = controller();
    c.pasteEvent("from the menu");
    c.type("a");
    await c.answer(0);
    expect(c.sent).toEqual(["from the menu", "a"]);
    c.input.dispose();
  });
});
