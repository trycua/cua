// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What the page may name: this machine's buttons and the paths Show in
// Finder reveals. No native layer here.
import * as path from "node:path";
import { describe, expect, it, vi } from "vitest";
import type { BridgeContext } from "../src/bridge/context";
import { hostSetupMethods } from "../src/bridge/host-setup";
import { homePath } from "../src/bridge/volume";

const home = path.resolve("/home/ada");
vi.mock("../src/bridge/host-parts", () => ({ hostParts: () => ({ storage: { answers: { home } } }) }));

describe("host.action", () => {
  it.each(["constructor", "toString", "__proto__", "hasOwnProperty", "nope"])("refuses %s, which is no button", async (action) => {
    const run = vi.fn(async () => {});
    const ctx = { model: { host: { host: {}, run }, native: { AppHostActionId: {} } }, platform: "darwin" } as unknown as BridgeContext;
    await expect(async () => hostSetupMethods(ctx)["host.action"]!({ action }, {})).rejects.toMatchObject({ code: "bad_args" });
    expect(run).not.toHaveBeenCalled();
  });
});

describe("a path in the home folder", () => {
  const ctx = {} as BridgeContext;

  it("may start with two dots", () => {
    expect(homePath(ctx, path.join(home, "..notes"))).toBe(path.join(home, "..notes"));
  });

  it("is never outside it", () => {
    for (const p of [path.dirname(home), path.join(home, "../bob"), `${home}2`]) expect(() => homePath(ctx, p)).toThrow("in your home folder");
  });
});
