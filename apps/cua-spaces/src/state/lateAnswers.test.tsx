// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Lists that arrive after a newer one was shown: reads overlap (a timer, and one after each change), and what shows is
// always the newest, never what was true before a delete, a revoke or a sign-out.

import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { useDevices } from "../components/Devices";
import type { DevicesInput } from "../model/devices";
import type { SpaceRow } from "../model/spaces";
import type { Space } from "../model/types";
import { createFakeDevicesBridge } from "../native/devices";
import { fakeSpacesBridge } from "../test/fakeSpacesBridge";
import { useSpacesSync } from "./cloud";
import type { PortalAction } from "./portal";

const NOW = 1_800_000_000_000;
const now = () => NOW;

/** A read the test answers, in the order it chooses. */
function asks<T>() {
  const waiting: { resolve: (v: T) => void; reject: (e: Error) => void }[] = [];
  return { waiting, ask: () => new Promise<T>((resolve, reject) => waiting.push({ resolve, reject })) };
}

const row = (id: string): SpaceRow => ({
  id: `local:${id}`,
  name: id,
  provider: "local",
  spacesdVersion: "0.4.0",
  features: [],
  os: "linux",
  reachable: true,
});

describe("the list of Spaces", () => {
  const setup = async () => {
    let shown: Space[] = [];
    const dispatch = (a: PortalAction) => {
      if (a.type === "sync-spaces") shown = a.spaces;
    };
    const list = asks<SpaceRow[]>();
    const bridge = fakeSpacesBridge({ isNative: true, listSpaces: list.ask, deleteSpace: async () => "Deleted" });
    const { result } = renderHook(() => useSpacesSync(bridge, dispatch, now));
    await act(async () => list.waiting[0]!.resolve([row("a"), row("b")]));
    return {
      list,
      result,
      names: () => shown.map((s) => s.name),
      space: (n: string) => shown.find((s) => s.name === n)!,
    };
  };

  it("does not bring a deleted Space back from a list read before the delete", async () => {
    const { list, result, names, space } = await setup();
    expect(names()).toEqual(["a", "b"]);
    await act(async () => void result.current.refresh());
    await act(async () => void result.current.deleteSpace(space("a")));
    await act(async () => list.waiting[2]!.resolve([row("b")]));
    await act(async () => list.waiting[1]!.resolve([row("a"), row("b")]));
    expect(names()).toEqual(["b"]);
  });

  it("does not show an old failure over a newer list", async () => {
    const { list, result } = await setup();
    await act(async () => {
      result.current.refresh().catch(() => {});
      result.current.refresh().catch(() => {});
    });
    await act(async () => list.waiting[2]!.resolve([row("b")]));
    await act(async () => list.waiting[1]!.reject(new Error("timed out")));
    expect(result.current.rosterError).toBeNull();
  });
});

describe("the account's devices", () => {
  const devices = (...ids: string[]): DevicesInput => ({
    devices: ids.map((id) => ({ id, name: id, state: "enrolled", platform: "macos" })),
    audit: [],
  });
  const pending: DevicesInput = {
    devices: [
      { id: "dev_m", name: "MacBook Pro", state: "enrolled", current: true, enrolledUntil: NOW / 1000 + 86_400 },
      { id: "dev_p", name: "Work laptop", state: "pending" },
    ],
    audit: [],
    localDeviceId: "dev_m",
  };
  const setup = (account: string | null) => {
    const read = asks<DevicesInput>();
    const bridge = { ...createFakeDevicesBridge(), snapshot: read.ask };
    const hook = renderHook(({ account }) => useDevices(bridge, account, now), { initialProps: { account } });
    return { read, ...hook, ids: () => hook.result.current.input?.devices.map((d) => d.id) ?? null };
  };

  it("does not list a revoked device again from a read made before it was revoked", async () => {
    const { read, result, ids } = setup("ada@example.com");
    await act(async () => read.waiting[0]!.resolve(devices("dev_a", "dev_b")));
    await act(async () => {
      void result.current.refresh();
      void result.current.refresh();
    });
    await act(async () => read.waiting[2]!.resolve(devices("dev_a")));
    await act(async () => read.waiting[1]!.resolve(devices("dev_a", "dev_b")));
    expect(ids()).toEqual(["dev_a"]);
  });

  it("an answer after sign-out shows nothing and asks nothing", async () => {
    const { read, result, rerender, ids } = setup("ada@example.com");
    rerender({ account: null });
    await act(async () => read.waiting[0]!.resolve(pending));
    expect(ids()).toBeNull();
    expect(result.current.approving).toBeNull();
  });

  it("another account starts from its own devices, with no request of the last one open", async () => {
    const { read, result, rerender, ids } = setup("ada@example.com");
    await act(async () => read.waiting[0]!.resolve(pending));
    expect(result.current.approving?.deviceId).toBe("dev_p");
    rerender({ account: "sam@example.com" });
    expect(ids()).toBeNull();
    expect(result.current.approving).toBeNull();
    await act(async () => read.waiting[1]!.resolve(devices("dev_s")));
    expect(ids()).toEqual(["dev_s"]);
  });
});
