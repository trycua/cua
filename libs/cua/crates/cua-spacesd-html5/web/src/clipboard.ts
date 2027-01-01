// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Clipboard sync over `ComputerService.GetClipboard` / `SetClipboard` (text
 * and PNG images), gated by `clipboardGate.ts`. By default (`view`) it moves
 * data only while this tab is focused and shown:
 *
 * Host to guest: Ctrl/Cmd+V in the viewer. The browser's `paste` event
 * carries the host clipboard without any permission prompt; it is set on the
 * guest once, before the keys are sent, so the guest pastes the host's content.
 *
 * Guest to host: right after Ctrl/Cmd+C or X the guest clipboard is read once
 * and written with the async Clipboard API. A change the guest makes on its
 * own is offered, not copied (`onPrompt`). Where the engine refuses a write
 * without a user gesture, the viewer offers a one-click "Copy" instead.
 *
 * Mode `on` is the old behaviour: the clipboard follows both ways, polled every
 * second, and the host clipboard is pushed when the tab regains focus.
 */

import type { Api } from "./api";
import { decideClipboard, offersAlways, type ClipboardDirection, type ClipboardMode, type ClipboardOrigin } from "./clipboardGate";

/** What is on a clipboard, in the flavors the viewer syncs. */
export interface ClipContent {
  text?: string;
  png?: Uint8Array;
}

export function sameContent(a: ClipContent | null, b: ClipContent | null): boolean {
  if (!a || !b) return a === b;
  if ((a.text ?? "") !== (b.text ?? "")) return false;
  const pa = a.png;
  const pb = b.png;
  if (!pa || !pb) return !pa && !pb;
  if (pa.byteLength !== pb.byteLength) return false;
  for (let i = 0; i < pa.byteLength; i++) if (pa[i] !== pb[i]) return false;
  return true;
}

export function isEmpty(content: ClipContent): boolean {
  return !content.text && !content.png;
}

const POLL_MS = 1000;
const MAX_TEXT_BYTES = 1024 * 1024;
const MAX_IMAGE_BYTES = 16 * 1024 * 1024;

/** A transfer waiting for the user's click. */
export interface ClipboardOffer {
  direction: ClipboardDirection;
  content: ClipContent;
  /** "Always while I'm viewing" is on offer. */
  offersAlways: boolean;
  answer(choice: "not-now" | "once" | "always"): Promise<boolean>;
}

export interface ClipboardSyncOptions {
  api: Api;
  /** Default `view`. */
  mode?: ClipboardMode;
  /** Whether the user is looking at the page (tests inject it). */
  isViewing?: () => boolean;
  /** Ask the user; `onOfferCleared` follows when the offer is no longer valid. */
  onPrompt?: (offer: ClipboardOffer) => void;
  onOfferCleared?: () => void;
  /** Clipboard write refused without a gesture: offer a button. */
  onNeedsGesture?: (write: () => Promise<void>) => void;
  onSynced?: (direction: "to-guest" | "to-host", content: ClipContent) => void;
  onError?: (message: string) => void;
}

export class ClipboardSync {
  private generation: bigint | null = null;
  private lastGuest: ClipContent | null = null;
  private lastPushed: ClipContent | null = null;
  private writeSeq = 0;
  private timer: number | null = null;
  private stopped = true;
  private readonly off: Array<() => void> = [];
  private busy = false;
  private always = false;
  private needsBaseline = false;
  private copyUntil = 0;
  private offered = false;
  /** Counts `stop` calls: what began before one moves nothing after it. */
  private stops = 0;

  constructor(private readonly options: ClipboardSyncOptions) {}

  private get mode(): ClipboardMode {
    return this.options.mode ?? "view";
  }

  private viewing(): boolean {
    if (this.options.isViewing) return this.options.isViewing();
    return typeof document === "undefined" || (document.hasFocus() && document.visibilityState === "visible");
  }

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    if (this.mode === "on") {
      const onFocus = () => void this.pushHostIfReadable();
      window.addEventListener("focus", onFocus);
      this.off.push(() => window.removeEventListener("focus", onFocus));
    } else if (this.mode !== "off") {
      const onView = () => this.viewChanged();
      for (const type of ["blur", "focus"]) window.addEventListener(type, onView);
      document.addEventListener("visibilitychange", onView);
      this.off.push(() => {
        for (const type of ["blur", "focus"]) window.removeEventListener(type, onView);
        document.removeEventListener("visibilitychange", onView);
      });
      this.needsBaseline = true;
    }
    this.schedule(0);
  }

  /** Leaving the tab ends "always while viewing" and any open offer. */
  private viewChanged(): void {
    if (this.viewing()) return;
    this.always = false;
    this.needsBaseline = true;
    this.copyUntil = 0;
    this.clearOffer();
  }

  private clearOffer(): void {
    if (!this.offered) return;
    this.offered = false;
    this.options.onOfferCleared?.();
  }

  private decide(direction: ClipboardDirection, origin: ClipboardOrigin) {
    return decideClipboard({ mode: this.mode, viewing: this.viewing(), direction, origin, always: this.always });
  }

  private offer(direction: ClipboardDirection, content: ClipContent): void {
    if (this.offered || !this.options.onPrompt) return;
    this.offered = true;
    const stops = this.stops;
    this.options.onPrompt({
      direction,
      content,
      offersAlways: offersAlways(this.mode),
      answer: async (choice) => {
        if (stops !== this.stops) return false;
        this.clearOffer();
        // The answer counts only for a tab the user is still looking at.
        if (choice === "not-now" || (this.mode !== "on" && !this.viewing()) || this.mode === "off") return false;
        if (choice === "always" && offersAlways(this.mode)) this.always = true;
        try {
          if (direction === "to-guest") return await this.setGuest(content);
          return await this.writeHost(content);
        } catch (error) {
          this.options.onError?.(`clipboard: ${String((error as Error)?.message ?? error)}`);
          return false;
        }
      },
    });
  }

  stop(): void {
    this.stopped = true;
    this.stops++;
    this.always = false;
    this.copyUntil = 0;
    this.clearOffer();
    if (this.timer !== null) window.clearTimeout(this.timer);
    this.timer = null;
    for (const off of this.off.splice(0)) off();
  }

  /** The user copied in the guest: look for what it put on the clipboard. */
  soon(): void {
    if (this.stopped || this.decide("to-host", "copy") === "deny") return;
    this.copyUntil = Date.now() + 1500;
    for (const delay of [150, 400, 900]) window.setTimeout(() => void this.poll(), delay);
  }

  /**
   * `paste` in the viewer: set the guest clipboard from the event.
   * Returns `false` only when an accepted host-to-guest write failed, or the
   * content is too large to send, so the caller can skip emitting a paste
   * shortcut for stale guest content.
   */
  async fromPasteEvent(event: ClipboardEvent): Promise<boolean> {
    const data = event.clipboardData;
    if (!data) return true;
    const content: ClipContent = {};
    const text = data.getData("text/plain");
    if (text) content.text = text;
    let tooLarge = false;
    for (const item of Array.from(data.items ?? [])) {
      if (item.kind === "file" && item.type === "image/png") {
        const file = item.getAsFile();
        if (file && file.size <= MAX_IMAGE_BYTES) content.png = new Uint8Array(await file.arrayBuffer());
        else if (file) tooLarge = true;
      }
    }
    if (tooLarge) this.options.onError?.("clipboard image over 16 MiB was not sent");
    // Without the image the guest would paste what it had before.
    if (isEmpty(content)) return !tooLarge;
    switch (this.decide("to-guest", "paste")) {
      case "allow":
        return await this.setGuest(content);
      case "prompt":
        this.offer("to-guest", content);
        return true;
      case "deny":
        return true;
    }
  }

  /** Put `content` on the guest clipboard before releasing a paste. */
  async setGuest(content: ClipContent): Promise<boolean> {
    // A guest copy can change the clipboard between polls. Cached content
    // cannot prove this write is a no-op, especially for an explicit paste.
    const payload: ClipContent = {};
    if (content.text) {
      if (new TextEncoder().encode(content.text).byteLength > MAX_TEXT_BYTES) {
        this.options.onError?.("clipboard text over 1 MiB was not sent");
      } else {
        payload.text = content.text;
      }
    }
    if (content.png) payload.png = content.png;
    if (isEmpty(payload)) return false;
    const seq = ++this.writeSeq;
    let generation: bigint;
    try {
      const response = await this.options.api.computer.setClipboard({
        content: { text: payload.text, imagePng: payload.png, filePaths: [] },
      });
      generation = response.generation;
    } catch (error) {
      this.options.onError?.(`clipboard: ${String((error as Error)?.message ?? error)}`);
      return false;
    }
    if (seq === this.writeSeq) {
      this.generation = generation;
      this.lastGuest = payload;
      this.lastPushed = payload;
      this.needsBaseline = false;
      this.options.onSynced?.("to-guest", payload);
    }
    return true;
  }

  /** Push the host clipboard when the page may read it without a prompt. */
  async pushHostIfReadable(): Promise<void> {
    if (this.stopped || this.mode !== "on" || !navigator.clipboard?.read) return;
    try {
      const status = await navigator.permissions.query({ name: "clipboard-read" as PermissionName });
      if (status.state !== "granted") return;
    } catch {
      return; // no permissions API for the clipboard (Firefox, Safari)
    }
    try {
      const content = await readHost();
      if (content && !isEmpty(content) && !sameContent(content, this.lastPushed)) await this.setGuest(content);
    } catch {
      // focus raced the read; the next focus retries
    }
  }

  private schedule(delay: number): void {
    if (this.stopped) return;
    if (this.timer !== null) window.clearTimeout(this.timer);
    this.timer = window.setTimeout(() => {
      this.timer = null;
      void this.poll().finally(() => this.schedule(POLL_MS));
    }, delay);
  }

  private async poll(): Promise<void> {
    if (this.stopped || this.busy || this.mode === "off") return;
    if (typeof document !== "undefined" && document.visibilityState === "hidden" && this.mode === "on") return;
    // A tab nobody is looking at asks the guest nothing.
    if (this.mode !== "on" && !this.viewing()) {
      this.viewChanged();
      return;
    }
    this.busy = true;
    const startSeq = this.writeSeq;
    const stops = this.stops;
    try {
      const response = await this.options.api.computer.getClipboard({});
      if (this.writeSeq !== startSeq || this.stops !== stops) return;
      const generation = response.generation;
      if (this.generation !== null && generation === this.generation) {
        if (this.copyUntil === 0) this.needsBaseline = false;
        return;
      }
      const first = this.generation === null || (this.needsBaseline && Date.now() >= this.copyUntil);
      this.generation = generation;
      this.needsBaseline = false;
      const content: ClipContent = {};
      if (response.content?.text) content.text = response.content.text;
      if (response.content?.imagePng?.byteLength) content.png = response.content.imagePng;
      if (first) {
        // What was already there when the viewer opened is not a copy.
        this.lastGuest = content;
        return;
      }
      if (isEmpty(content) || sameContent(content, this.lastGuest)) return;
      this.lastGuest = content;
      const origin: ClipboardOrigin = this.mode === "on" || Date.now() < this.copyUntil ? "copy" : "guest";
      if (origin === "copy") this.copyUntil = 0;
      switch (this.decide("to-host", origin)) {
        case "allow":
          await this.writeHost(content);
          break;
        case "prompt":
          this.offer("to-host", content);
          break;
        case "deny":
          break;
      }
    } catch (error) {
      this.options.onError?.(`clipboard: ${String((error as Error)?.message ?? error)}`);
    } finally {
      this.busy = false;
    }
  }

  private async writeHost(content: ClipContent): Promise<boolean> {
    const write = async () => {
      await writeHost(content);
      this.lastPushed = content;
      this.options.onSynced?.("to-host", content);
    };
    try {
      // Some engines neither resolve nor reject a write without a user
      // gesture: give up after a moment and offer the one-click copy.
      await Promise.race([
        write(),
        new Promise<never>((_, reject) => window.setTimeout(() => reject(new Error("clipboard write needs a gesture")), 1500)),
      ]);
      return true;
    } catch {
      this.options.onNeedsGesture?.(write);
      return false;
    }
  }
}

/** Reads the host clipboard through the async Clipboard API. */
export async function readHost(): Promise<ClipContent | null> {
  const content: ClipContent = {};
  if (navigator.clipboard.read) {
    const items = await navigator.clipboard.read();
    for (const item of items) {
      if (item.types.includes("image/png") && !content.png) {
        const blob = await item.getType("image/png");
        if (blob.size <= MAX_IMAGE_BYTES) content.png = new Uint8Array(await blob.arrayBuffer());
      }
      if (item.types.includes("text/plain") && content.text === undefined) {
        content.text = await (await item.getType("text/plain")).text();
      }
    }
    return content;
  }
  content.text = await navigator.clipboard.readText();
  return content;
}

/** Writes to the host clipboard (text and, where supported, PNG). */
export async function writeHost(content: ClipContent): Promise<void> {
  if (content.png && typeof ClipboardItem !== "undefined" && navigator.clipboard.write) {
    const parts: Record<string, Blob> = {
      "image/png": new Blob([content.png.slice()], { type: "image/png" }),
    };
    if (content.text) parts["text/plain"] = new Blob([content.text], { type: "text/plain" });
    await navigator.clipboard.write([new ClipboardItem(parts)]);
    return;
  }
  await navigator.clipboard.writeText(content.text ?? "");
}
