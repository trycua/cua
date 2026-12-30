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
import type { SpaceCreateConfig } from "../native/spacesBridge";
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

describe("the account's Spaces after a sign-out", () => {
  const relayRow = (id: string): SpaceRow => ({ ...row(id), id: `relay:${id}`, provider: "relay" });
  const setup = async () => {
    let shown: Space[] = [];
    const dispatch = (a: PortalAction) => {
      if (a.type === "sync-spaces") shown = a.spaces;
    };
    const list = asks<SpaceRow[]>();
    const creates = asks<SpaceRow>();
    let signedIn: (who?: string) => void = () => {};
    let signedOut: () => void = () => {};
    let who: string | undefined = "ada@example.com";
    const bridge = fakeSpacesBridge({
      isNative: true,
      listSpaces: list.ask,
      createSpace: creates.ask,
      status: async () => ({ configured: who !== undefined, authMode: who ? "user" : "none", identity: who }),
      onSignedIn: async (h) => ((signedIn = h), () => {}),
      onSignedOut: async (h) => ((signedOut = h), () => {}),
    });
    const { result } = renderHook(() => useSpacesSync(bridge, dispatch, now));
    await act(async () => list.waiting[0]!.resolve([row("mine"), relayRow("ada-box")]));
    const create = (on: "local" | "aws", name: string) =>
      act(async () => void result.current.createSpace({ on, name } as SpaceCreateConfig).catch(() => {}));
    return {
      list,
      creates,
      create,
      refresh: () => act(async () => void result.current.refresh()),
      names: () => shown.map((s) => s.name).sort(),
      signOut: () => act(async () => ((who = undefined), signedOut())),
      signIn: (as: string) => act(async () => ((who = as), signedIn(as))),
    };
  };

  it("go at once, though the registry cannot be read, and this computer's stay", async () => {
    const { list, create, creates, names, signOut } = await setup();
    await create("aws", "ada-new");
    await create("aws", "ada-failed");
    await create("local", "mine-new");
    await act(async () => creates.waiting[1]!.reject(new Error("no quota")));
    expect(names()).toEqual(["ada-box", "ada-failed", "ada-new", "mine", "mine-new"]);
    await signOut();
    expect(names()).toEqual(["mine", "mine-new"]);
    expect(list.waiting).toHaveLength(2);
    await act(async () => list.waiting[1]!.reject(new Error("offline")));
    expect(names()).toEqual(["mine", "mine-new"]);
    // Ada's create ends after Ada left.
    await act(async () => creates.waiting[0]!.reject(new Error("no quota")));
    expect(names()).toEqual(["mine", "mine-new"]);
  });

  it("do not come back from a list read before it", async () => {
    const { list, names, refresh, signOut } = await setup();
    await refresh();
    await signOut();
    await act(async () => list.waiting[1]!.resolve([row("mine"), relayRow("ada-box")]));
    expect(names()).toEqual(["mine"]);
  });

  it("are not shown to another account that signs in", async () => {
    const { names, signIn } = await setup();
    await signIn("ada@example.com");
    expect(names()).toEqual(["ada-box", "mine"]);
    await signIn("sam@example.com");
    expect(names()).toEqual(["mine"]);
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
