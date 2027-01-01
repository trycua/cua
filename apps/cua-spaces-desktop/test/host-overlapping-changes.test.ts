// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Changes to this machine's host asked for while another one runs (the page
// was reloaded, so it no longer knows): each answer says what happened to its
// own request. The host answers when the test says; no native layer here.
import { describe, expect, it } from "vitest";
import { BridgeRegistry } from "../src/bridge/host";
import { hostSetupMethods } from "../src/bridge/host-setup";
import { HostModel } from "../src/model/host";
import type { Native } from "../src/native/load";
import type { HostLike, HostStatus } from "../src/native/generated/index";
import { unconfiguredHost } from "./fixtures";

const AppHostActionId = { SetUp: 1, StopSharing: 2, ResumeSharing: 3, Remove: 4, SignIn: 5 };
const native = {
  AppHostActionId,
  appHostState: (status: HostStatus) => ({ ...status }),
  appHostSettingChange: () => undefined,
} as unknown as Native;

function thisMachine() {
  const asked: { call: string; answer(): void; refuse(why: string): void }[] = [];
  const ask = (call: string) =>
    new Promise<HostStatus>((resolve, reject) => asked.push({ call, answer: () => resolve(unconfiguredHost()), refuse: (why) => reject(new Error(why)) }));
  const host = {
    status: async () => unconfiguredHost(),
    stopSharing: () => ask("stop"),
    remove: () => ask("remove"),
    configure: (change: { maxSpaces?: number }) => ask(`configure:${change.maxSpaces}`),
  } as unknown as HostLike;
  const model = { native, host: new HostModel(native, host, "darwin") };
  const registry = new BridgeRegistry();
  registry.register(hostSetupMethods({ model, platform: "darwin" } as unknown as Parameters<typeof hostSetupMethods>[0]));
  const call = (method: string, args: Record<string, unknown>) => registry.dispatch({ id: "1", method, args });
  return { asked, call, host: model.host };
}

const stillRunning = {
  ok: false,
  error: {
    code: "failed",
    kind: "busy",
    title: "Another change is still running",
    message: "Cua Spaces is still making another change to this Mac. Try again when it finishes.",
    actionLabel: "Retry",
  },
};

describe("host changes that overlap", () => {
  it("says a button did not run, and runs it once the first change ends", async () => {
    const { asked, call } = thisMachine();
    const limits = call("host.limits", { maxSpaces: 2 });
    expect(await call("host.action", { action: "stop-sharing" })).toMatchObject(stillRunning);
    expect(asked.map((a) => a.call)).toEqual(["configure:2"]);
    asked[0]!.answer();
    expect(await limits).toMatchObject({ ok: true });

    const again = call("host.action", { action: "stop-sharing" });
    asked[1]!.answer();
    expect(await again).toMatchObject({ ok: true });
    expect(asked.map((a) => a.call)).toEqual(["configure:2", "stop"]);
  });

  it("says the limits were not changed", async () => {
    const { asked, call } = thisMachine();
    const stop = call("host.action", { action: "stop-sharing" });
    expect(await call("host.limits", { maxSpaces: 2 })).toMatchObject(stillRunning);
    expect(asked.map((a) => a.call)).toEqual(["stop"]);
    asked[0]!.answer();
    expect(await stop).toMatchObject({ ok: true });
  });

  it("says a sign-in did not start, and refuses a button while one waits for the browser", async () => {
    const { asked, call, host } = thisMachine();
    const signIns: ((done: boolean) => void)[] = [];
    host.accountToken = async () => null;
    host.signIn = () => new Promise((resolve) => signIns.push(resolve));
    const stop = call("host.action", { action: "stop-sharing" });
    expect(await call("host.action", { action: "sign-in" })).toMatchObject(stillRunning);
    expect(signIns).toHaveLength(0);
    asked[0]!.answer();
    await stop;

    const signIn = call("host.action", { action: "sign-in" });
    expect(await call("host.action", { action: "remove" })).toMatchObject(stillRunning);
    expect(asked.map((a) => a.call)).toEqual(["stop"]);
    expect(signIns).toHaveLength(1);
    signIns[0]!(false);
    expect(await signIn).toMatchObject({ ok: true });
  });

  it("leaves the running change its own answer", async () => {
    const { asked, call } = thisMachine();
    const worked = call("host.action", { action: "stop-sharing" });
    await call("host.action", { action: "remove" });
    asked[0]!.answer();
    expect(await worked).toMatchObject({ ok: true });

    const failed = call("host.action", { action: "stop-sharing" });
    await call("host.limits", { maxSpaces: 2 });
    asked[1]!.refuse("launchctl bootout failed");
    expect(await failed).toMatchObject({ ok: false, error: { kind: "service", details: "launchctl bootout failed" } });
  });
});
