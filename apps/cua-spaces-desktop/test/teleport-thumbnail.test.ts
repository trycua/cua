// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// `teleport.thumbnail` rejects a bad generation (`epoch`) with `bad_args`
// instead of throwing a raw `RangeError` (for `Infinity`, which reached
// `BigInt(Math.floor(epoch))`) or silently coercing it (`NaN`, negatives, and
// non-numbers became `0n`; fractions truncated), matching `spaces.openStream`
// (`bridge/stream.ts`). No native layer here.
import { describe, expect, it } from "vitest";
import { teleportMethods } from "../src/bridge/teleport";
import { TeleportCache } from "../src/model/teleport";

function methods() {
  const calls: { windowId: string; epoch: bigint }[] = [];
  const sdk = { windowThumbnail: async () => undefined };
  const space = {
    windows: async () => [],
    windowThumbnail: async (windowId: string, epoch: bigint) => {
      calls.push({ windowId, epoch });
      return undefined;
    },
  };
  const model = {
    native: {},
    backend: { teleportContext: async () => ({ teleport: sdk, space }) },
  };
  const m = teleportMethods({
    model,
    ui: {},
    events: { emit() {} },
    platform: "darwin",
    teleportCache: new TeleportCache(),
  } as unknown as Parameters<typeof teleportMethods>[0]);
  return { thumbnail: m["teleport.thumbnail"]!, calls };
}

describe("teleport.thumbnail's guest-window epoch", () => {
  it("passes a valid epoch to the SDK", async () => {
    const t = methods();
    await t.thumbnail({ spaceId: "s", thumbnail: { kind: "guest-window", windowId: "w-1", epoch: 7 } }, {} as never);
    expect(t.calls).toEqual([{ windowId: "w-1", epoch: 7n }]);
  });

  it("defaults to 0 when none is given", async () => {
    const t = methods();
    await t.thumbnail({ spaceId: "s", thumbnail: { kind: "guest-window", windowId: "w-2" } }, {} as never);
    expect(t.calls).toEqual([{ windowId: "w-2", epoch: 0n }]);
  });

  it("refuses Infinity, NaN, a non-integer or a negative instead of crashing the bridge", async () => {
    const t = methods();
    for (const epoch of [Infinity, -Infinity, NaN, 1.5, -1, "7"]) {
      await expect(
        t.thumbnail({ spaceId: "s", thumbnail: { kind: "guest-window", windowId: "w-1", epoch } }, {} as never),
        String(epoch),
      ).rejects.toMatchObject({ code: "bad_args" });
    }
    expect(t.calls).toEqual([]);
  });
});
