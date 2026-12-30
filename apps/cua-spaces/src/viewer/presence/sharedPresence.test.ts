// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it, vi } from "vitest";

import type { PresenceBridge } from "../../native/presence";
import { acquirePresence } from "./sharedPresence";

const ME = { participantId: "me", principalId: "user:me", displayName: "Me", color: "#3cb44b", kind: "human" };

describe("acquirePresence", () => {
  it("leaves a session whose events it cannot subscribe to", async () => {
    const leave = vi.fn(async () => {});
    const bridge: PresenceBridge = {
      join: async () => ({ handle: "h1", me: ME, members: [], delayMs: 100, datagrams: false }),
      onEvent: async () => {
        throw new Error("no events");
      },
      publish: async () => {},
      leave,
    };
    const { session, release } = acquirePresence(bridge, "relay:aurora");
    expect(await session).toBeNull();
    // Without it the others in the Space keep seeing somebody who is not there.
    expect(leave.mock.calls).toEqual([["h1"]]);
    release();
    await session;
    expect(leave).toHaveBeenCalledTimes(1);
  });
});
