// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it, vi } from "vitest";
import { validate } from "../../cua-spaces-web/src/bridge/contracts/schema";
import { OP_SHAPES, SHAPE_DEFS } from "../../cua-spaces-web/src/bridge/contracts/shapes";
import type { BridgeContext } from "../src/bridge/context";
import { MAX_CLIPBOARD_TEXT_BYTES, pasteSendsClipboard, streamMethods } from "../src/bridge/stream";
import { LiveSpacesBackend } from "../src/model/backend";

function makePaste(
  opts: {
    setting?: () => Promise<string>;
    read?: () => Promise<string | null> | string | null;
    set?: (id: string, text: string) => Promise<void>;
    noSystem?: boolean;
    noBackend?: boolean;
  } = {},
) {
  const ctx = {
    supervisor: null,
    env: {},
    model: opts.noBackend
      ? {}
      : {
          backend: {
            clipboardSetting: opts.setting ?? (async () => "viewing"),
            setClipboard: opts.set ?? (async () => {}),
          },
        },
    system: opts.noSystem ? undefined : { readClipboard: opts.read ?? (() => "hello") },
  } as unknown as BridgeContext;
  const handler = streamMethods(ctx)["spaces.pasteClipboard"]!;
  return (args: Record<string, unknown>) => Promise.resolve(handler(args, {} as never));
}

describe("spaces.pasteClipboard", () => {
  it("sends the local clipboard when the Space setting is viewing or empty", async () => {
    const sent: Array<[string, string]> = [];
    let current = "viewing";
    const paste = makePaste({
      setting: async () => current,
      read: () => "copied from Windows",
      set: async (id, text) => void sent.push([id, text]),
    });

    const r1 = await paste({ spaceId: "direct:10.0.0.5:3211" });
    expect(r1).toEqual({ sent: true });
    expect(validate(OP_SHAPES["spaces.pasteClipboard"], r1, SHAPE_DEFS)).toEqual([]);

    current = "";
    const r2 = await paste({ spaceId: "direct:10.0.0.5:3211" });
    expect(r2).toEqual({ sent: true });
    expect(sent).toEqual([
      ["direct:10.0.0.5:3211", "copied from Windows"],
      ["direct:10.0.0.5:3211", "copied from Windows"],
    ]);
  });

  it("never reads or sends the clipboard when the policy is off, ask, or unknown, and honors updates live", async () => {
    let policy = "off";
    const read = vi.fn(() => "secret");
    const set = vi.fn(async () => {});
    const paste = makePaste({ setting: async () => policy, read, set });

    for (const denied of ["off", "ask", "OFF", "unknown"]) {
      policy = denied;
      await expect(paste({ spaceId: "local:a" })).resolves.toEqual({ sent: false });
    }
    expect(read).not.toHaveBeenCalled();
    expect(set).not.toHaveBeenCalled();
    expect(pasteSendsClipboard("viewing")).toBe(true);
    expect(pasteSendsClipboard(" VIEWING ")).toBe(true);
    expect(pasteSendsClipboard("")).toBe(true);
    expect(pasteSendsClipboard("off")).toBe(false);
    expect(pasteSendsClipboard("ask")).toBe(false);

    policy = "viewing";
    await expect(paste({ spaceId: "local:a" })).resolves.toEqual({ sent: true });
    expect(read).toHaveBeenCalledTimes(1);
    expect(set).toHaveBeenCalledWith("local:a", "secret");
  });

  it("fails safely on empty, null, throwing, oversized, or unavailable clipboard and SetClipboard errors", async () => {
    const set = vi.fn(async () => {});
    await expect(makePaste({ read: () => "", set })({ spaceId: "local:a" })).resolves.toEqual({ sent: false });
    await expect(makePaste({ read: () => null, set })({ spaceId: "local:a" })).resolves.toEqual({ sent: false });
    await expect(
      makePaste({
        read: () => {
          throw new Error("no clipboard");
        },
        set,
      })({ spaceId: "local:a" }),
    ).resolves.toEqual({ sent: false });
    await expect(
      makePaste({
        read: async () => {
          throw new Error("permission denied");
        },
        set,
      })({ spaceId: "local:a" }),
    ).resolves.toEqual({ sent: false });
    await expect(makePaste({ read: () => "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1), set })({ spaceId: "local:a" })).resolves.toEqual({ sent: false });
    await expect(
      makePaste({
        setting: async () => {
          throw new Error("offline");
        },
        set,
      })({ spaceId: "local:a" }),
    ).resolves.toEqual({ sent: false });
    expect(set).not.toHaveBeenCalled();

    await expect(
      makePaste({
        set: async () => {
          throw new Error("rpc failed");
        },
      })({ spaceId: "local:a" }),
    ).resolves.toEqual({ sent: false });
    await expect(makePaste({ noSystem: true })({ spaceId: "local:a" })).resolves.toEqual({ sent: false });
    await expect(makePaste({ noBackend: true })({ spaceId: "local:a" })).resolves.toEqual({ sent: false });
    await expect(makePaste()({ spaceId: "" })).rejects.toMatchObject({ code: "bad_args" });
    await expect(makePaste()({})).rejects.toMatchObject({ code: "bad_args" });
  });

  it("repairs the Space clipboard if an older write finishes after a newer one (unless policy was turned off)", async () => {
    const pending: Array<{ text: string; resolve: () => void }> = [];
    const sent: string[] = [];
    let clip = "first";
    let policy = "viewing";
    const paste = makePaste({
      setting: async () => policy,
      read: () => clip,
      set: (_id, text) => {
        sent.push(text);
        if (pending.length < 2) {
          return new Promise<void>((resolve) => pending.push({ text, resolve }));
        }
        return Promise.resolve();
      },
    });

    const p1 = paste({ spaceId: "local:a" });
    await Promise.resolve();
    await Promise.resolve();
    clip = "second";
    const p2 = paste({ spaceId: "local:a" });
    await Promise.resolve();
    await Promise.resolve();

    // Second finishes before first.
    pending[1]!.resolve();
    await p2;
    // First lands late -> triggers repair with "second".
    pending[0]!.resolve();
    await p1;
    await Promise.resolve();
    await Promise.resolve();
    expect(sent).toEqual(["first", "second", "second"]);

    // Policy turned off before a late landing skips repair.
    const late: Array<() => void> = [];
    const sent2: string[] = [];
    policy = "viewing";
    clip = "one";
    const paste2 = makePaste({
      setting: async () => policy,
      read: () => clip,
      set: (_id, text) => {
        sent2.push(text);
        if (late.length < 2) return new Promise<void>((r) => late.push(r));
        return Promise.resolve();
      },
    });
    const q1 = paste2({ spaceId: "local:b" });
    await Promise.resolve();
    await Promise.resolve();
    clip = "two";
    const q2 = paste2({ spaceId: "local:b" });
    await Promise.resolve();
    await Promise.resolve();
    late[1]!();
    await q2;
    policy = "off";
    late[0]!();
    await q1;
    await Promise.resolve();
    await Promise.resolve();
    expect(sent2).toEqual(["one", "two"]);

    // A newer third paste landing while a repair is awaiting the policy check supersedes the repair.
    let resolveRepairPolicy!: (value: string) => void;
    let holdNextPolicy = false;
    const p3Pending: Array<() => void> = [];
    const sent3: string[] = [];
    clip = "alpha";
    const paste3 = makePaste({
      setting: () => {
        if (holdNextPolicy) {
          holdNextPolicy = false;
          return new Promise<string>((r) => {
            resolveRepairPolicy = r;
          });
        }
        return Promise.resolve("viewing");
      },
      read: () => clip,
      set: (_id, value) => {
        sent3.push(value);
        if (p3Pending.length < 2) return new Promise<void>((r) => p3Pending.push(r));
        return Promise.resolve();
      },
    });
    const r1 = paste3({ spaceId: "local:c" });
    await Promise.resolve();
    await Promise.resolve();
    clip = "beta";
    const r2 = paste3({ spaceId: "local:c" });
    await Promise.resolve();
    await Promise.resolve();
    p3Pending[1]!();
    await r2;
    holdNextPolicy = true;
    p3Pending[0]!();
    await r1;
    // Third paste completes while repair for "beta" is still awaiting policy.
    clip = "gamma";
    await paste3({ spaceId: "local:c" });
    resolveRepairPolicy("viewing");
    await Promise.resolve();
    await Promise.resolve();
    expect(sent3).toEqual(["alpha", "beta", "gamma"]);
  });

  it("reads the clipboard setting from spaces.resolve and writes via space.spacesd().setClipboard", async () => {
    const resolve = vi.fn(async () => ({ clipboard: "ask" }));
    const setClipboard = vi.fn(async () => 1n);
    const space = vi.fn(async () => ({ spacesd: () => ({ setClipboard }) }));
    const backend = new LiveSpacesBackend({} as never, { spaces: () => ({ resolve, space }) } as never);
    await expect(backend.clipboardSetting("direct:host:3211")).resolves.toBe("ask");
    expect(resolve).toHaveBeenCalledWith("direct:host:3211");
    await backend.setClipboard("direct:host:3211", "hi");
    expect(space).toHaveBeenCalledWith("direct:host:3211");
    expect(setClipboard).toHaveBeenCalledWith("hi");
  });
});
