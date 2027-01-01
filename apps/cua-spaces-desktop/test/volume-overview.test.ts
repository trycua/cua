// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// `volume.overview` when the daemon can't say who has access to the volume:
// the answer carries why, so the page never reads the empty list as "nobody".
import { describe, expect, it, vi } from "vitest";

import type { BridgeContext } from "../src/bridge/context";
import { volumeMethods } from "../src/bridge/volume";

const daemon = vi.hoisted(() => ({ tool: (_name: string): Promise<unknown> => Promise.resolve(null) }));
vi.mock("../src/bridge/host-parts", () => ({
  hostParts: () => ({ system: null, storage: { answers: { home: "/home/ada" } } }),
  daemonTool: () => (name: string) => daemon.tool(name),
}));

const grant = { id: "g1", principal: "agent:writer", prefix: "public/", mode: "rw", revoked: false };
const request = { id: "q1", principal: "agent:ada", prefix: "public/", mode: "r", reason: "read" };
const ANSWERS: Record<string, unknown> = {
  volume_requests: { requests: [request] },
  volume_grants: { grants: [grant] },
  volume_mount_status: { state: "off", method: "fuse" },
  volume_sync_status: { device_id: "d1", device_name: "box", feed: "off" },
};

function overview(refused: string[]): Promise<Record<string, unknown>> {
  daemon.tool = (name) => (refused.includes(name) ? Promise.reject(new Error(`${name} timed out`)) : Promise.resolve(ANSWERS[name]));
  const handler = volumeMethods({ platform: "linux" } as BridgeContext)["volume.overview"]!;
  return Promise.resolve(handler({}, {} as Parameters<typeof handler>[1])) as Promise<Record<string, unknown>>;
}

describe("volume.overview", () => {
  it("says why the grants could not be read, and still answers the rest", async () => {
    const o = await overview(["volume_grants"]);
    expect(o).toMatchObject({ os: "linux", home: "/home/ada", grants: [], grantsError: "volume_grants timed out", requests: [request] });
    expect(o.requestsError).toBeUndefined();
    expect(o.mount).toEqual(ANSWERS.volume_mount_status);
  });

  it("says why the requests could not be read, and still answers the rest", async () => {
    const o = await overview(["volume_requests"]);
    expect(o).toMatchObject({ requests: [], requestsError: "volume_requests timed out", grants: [grant] });
    expect(o.grantsError).toBeUndefined();
  });

  it("has no error once both were read, with or without the mount and the sync", async () => {
    const o = await overview(["volume_mount_status", "volume_sync_status"]);
    expect(o).toMatchObject({ requests: [request], grants: [grant], mount: null, sync: null });
    expect(o.requestsError).toBeUndefined();
    expect(o.grantsError).toBeUndefined();
  });
});
