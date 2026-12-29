// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it, vi } from "vitest";

import { MAX_CLIPBOARD_TEXT_BYTES, pasteSendsClipboard, readLocalClipboard, syncClipboardOnPaste } from "./clipboard";

describe("viewer paste clipboard sync", () => {
  it("reads and sends clipboard text when policy is viewing or empty", async () => {
    const clipboardSetting = vi.fn(async () => "viewing");
    const setClipboard = vi.fn(async () => true);
    const readText = vi.fn(async () => "hello");

    await expect(syncClipboardOnPaste({ clipboardSetting, setClipboard }, "local:a", readText)).resolves.toBe(true);
    expect(clipboardSetting).toHaveBeenCalledWith("local:a");
    expect(readText).toHaveBeenCalledTimes(1);
    expect(setClipboard).toHaveBeenCalledWith("local:a", "hello");
    expect(pasteSendsClipboard("")).toBe(true);
    expect(pasteSendsClipboard(" VIEWING ")).toBe(true);
  });

  it("does not read or send the clipboard when policy is off, ask, or unknown", async () => {
    const readText = vi.fn(async () => "secret");
    const setClipboard = vi.fn(async () => true);
    for (const policy of ["off", "ask", "OFF", "other"]) {
      const clipboardSetting = vi.fn(async () => policy);
      await expect(syncClipboardOnPaste({ clipboardSetting, setClipboard }, "local:a", readText)).resolves.toBe(false);
    }
    expect(readText).not.toHaveBeenCalled();
    expect(setClipboard).not.toHaveBeenCalled();
  });

  it("fails safely when clipboard is empty, denied, oversized, unavailable, or SetClipboard fails", async () => {
    const clipboardSetting = vi.fn(async () => "viewing");
    const setClipboard = vi.fn(async () => true);

    await expect(syncClipboardOnPaste({ clipboardSetting, setClipboard }, "local:a", async () => "")).resolves.toBe(
      false,
    );
    await expect(syncClipboardOnPaste({ clipboardSetting, setClipboard }, "local:a", async () => null)).resolves.toBe(
      false,
    );
    await expect(
      syncClipboardOnPaste({ clipboardSetting, setClipboard }, "local:a", async () => {
        throw new Error("NotAllowedError");
      }),
    ).resolves.toBe(false);
    await expect(
      syncClipboardOnPaste({ clipboardSetting, setClipboard }, "local:a", async () =>
        "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
      ),
    ).resolves.toBe(false);
    expect(setClipboard).not.toHaveBeenCalled();

    await expect(
      syncClipboardOnPaste(
        {
          clipboardSetting,
          setClipboard: async () => {
            throw new Error("unavailable");
          },
        },
        "local:a",
        async () => "hello",
      ),
    ).resolves.toBe(false);
    await expect(syncClipboardOnPaste({}, "local:a", async () => "hello")).resolves.toBe(false);

    const prev = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    try {
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: {
          readText: async () => {
            throw new Error("denied");
          },
        },
      });
      await expect(readLocalClipboard()).resolves.toBeNull();
    } finally {
      if (prev) Object.defineProperty(navigator, "clipboard", prev);
      else Reflect.deleteProperty(navigator, "clipboard");
    }
  });
});
