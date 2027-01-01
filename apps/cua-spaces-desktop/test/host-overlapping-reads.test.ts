// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Reads of this machine's host that overlap a change to it: a status read
// waits on the relay for seconds, so the poll's can answer after Stop sharing
// or Remove with what it saw before. The host answers when the test says; no
// native layer here.
import { describe, expect, it } from "vitest";
import { BridgeRegistry } from "../src/bridge/host";
import { hostSetupMethods } from "../src/bridge/host-setup";
import { machinesMethods } from "../src/bridge/machines";
import { HostModel } from "../src/model/host";
import type { Native } from "../src/native/load";
import type { HostLike, HostStatus } from "../src/native/generated/index";
import { unconfiguredHost } from "./fixtures";

const AppHostActionId = { SetUp: 1, StopSharing: 2, ResumeSharing: 3, Remove: 4, SignIn: 5, HideDesktop: 6 };
const native = {
  AppHostActionId,
  appHostState: (status: HostStatus) => ({ ...status }),
  appHostSettingChange: (id: number) => (id === AppHostActionId.HideDesktop ? { shareDesktop: false } : undefined),
} as unknown as Native;

const shared = (change: Partial<HostStatus> = {}): HostStatus => ({
  ...unconfiguredHost(),
  configured: true,
  mode: "relay",
  machineId: "m-1",
  name: "studio",
  sharing: true,
  shareDesktop: true,
  ...change,
});

const flush = () => new Promise((r) => setTimeout(r, 0));

/** This machine, shared, over a host that answers each call when the test says. */
async function sharedMachine() {
  const held = (calls: { resolve(s: HostStatus): void; reject(e: Error): void }[]) => () =>
    new Promise<HostStatus>((resolve, reject) => calls.push({ resolve, reject }));
  const reads: { resolve(s: HostStatus): void; reject(e: Error): void }[] = [];
  const changes: typeof reads = [];
  const host = new HostModel(
    native,
    { status: held(reads), stopSharing: held(changes), configure: held(changes), remove: held(changes) } as unknown as HostLike,
    "darwin",
  );
  const registry = new BridgeRegistry();
  const ctx = { model: { native, host, servicesIn: true }, platform: "darwin" };
  registry.register(hostSetupMethods(ctx as unknown as Parameters<typeof hostSetupMethods>[0]));
  registry.register({ "host.status": machinesMethods(ctx as unknown as Parameters<typeof machinesMethods>[0])["host.status"]! });
  const call = (method: string, args: Record<string, unknown> = {}) => registry.dispatch({ id: "1", method, args });
  const first = host.refresh();
  reads[0]!.resolve(shared());
  await first;
  return { host, call, reads, changes };
}

describe("host reads that overlap a change", () => {
  it("keeps Stop sharing's answer when a read from before it answers last", async () => {
    const { host, call, reads, changes } = await sharedMachine();
    const poll = host.refresh();
    const stop = call("host.action", { action: "stop-sharing" });
    changes[0]!.resolve(shared({ sharing: false }));
    expect(await stop).toMatchObject({ ok: true, result: { sharing: false } });
    reads[1]!.resolve(shared());
    await poll;
    expect(await call("host.status")).toMatchObject({ ok: true, result: { sharing: false } });
  });

  it("drops a read asked while the change was still running", async () => {
    const { host, call, reads, changes } = await sharedMachine();
    const hide = call("host.action", { action: "hide-desktop" });
    const poll = host.refresh();
    changes[0]!.resolve(shared({ shareDesktop: false }));
    await hide;
    reads[1]!.resolve(shared());
    await poll;
    expect(await call("host.status")).toMatchObject({ result: { shareDesktop: false } });
  });

  it("does not bring a removed machine back", async () => {
    const { host, call, reads, changes } = await sharedMachine();
    const poll = host.refresh();
    const remove = call("host.action", { action: "remove" });
    changes[0]!.resolve(unconfiguredHost());
    await flush();
    // Remove reads the host again once it is done.
    reads[2]!.resolve(unconfiguredHost());
    await remove;
    reads[1]!.resolve(shared());
    await poll;
    expect(host.machineId).toBeNull();
    expect(await call("host.status")).toMatchObject({ result: { configured: false, machineId: null } });
  });

  it("keeps what a failed change left behind", async () => {
    const { host, call, reads, changes } = await sharedMachine();
    const poll = host.refresh();
    const stop = call("host.action", { action: "stop-sharing" });
    // The relay was out of reach, but this machine already refuses clients.
    changes[0]!.reject(new Error("relay unreachable"));
    await flush();
    reads[2]!.resolve(shared({ sharing: false }));
    expect(await stop).toMatchObject({ ok: false });
    reads[1]!.resolve(shared());
    await poll;
    expect(await call("host.status")).toMatchObject({ result: { sharing: false } });
  });

  it("keeps the newer of two reads, and says nothing changed for the older", async () => {
    const { host, reads } = await sharedMachine();
    let told = 0;
    host.onChange = () => (told += 1);
    const older = host.refresh();
    const newer = host.refresh();
    reads[2]!.resolve(shared({ sharing: false }));
    await newer;
    reads[1]!.resolve(shared());
    await older;
    expect(host.state?.sharing).toBe(false);
    expect(told).toBe(1);
  });

  it("still follows a read asked after the change, and an older one when the newer failed", async () => {
    const { host, call, reads, changes } = await sharedMachine();
    const stop = call("host.action", { action: "stop-sharing" });
    changes[0]!.resolve(shared({ sharing: false }));
    await stop;
    // Started again from a terminal.
    const older = host.refresh();
    const newer = host.refresh();
    reads[2]!.reject(new Error("daemon restarting"));
    await newer;
    reads[1]!.resolve(shared());
    await older;
    expect(host.state?.sharing).toBe(true);
  });
});
