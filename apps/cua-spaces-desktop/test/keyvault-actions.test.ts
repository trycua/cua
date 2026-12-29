// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Keyvault actions that run beside each other: each answers the page with its
// own result, never another's. The broker answers when the test says; no
// native layer here.
import { describe, expect, it } from "vitest";
import { keyvaultMethods } from "../src/bridge/keyvault";
import { KeyvaultModel, unavailableOverview } from "../src/model/keyvault";
import type { Native } from "../src/native/load";
import type { KvOutcome, KeyvaultClientLike, KvCommand } from "../src/native/generated/index";

const command = (tag: string) =>
  class {
    tag = tag;
    constructor(public inner: unknown) {}
  };
const native = {
  KvSelection: { Category: class {} },
  KvCategory: { All: 0 },
  KvMethod: { TouchId: 0, Passphrase: 1 },
  KvFormMode: { Setup: 0, Unlock: 1 },
  KvOutcome_Tags: { RecoveryKey: "RecoveryKey", Granted: "Granted", Revoked: "Revoked" },
  KvCommand: { Setup: command("Setup"), RevokeGrant: command("RevokeGrant"), SetDisabled: command("SetDisabled") },
  kvLockCommand: (ids: string[]) => ({ tag: "Lock", ids }),
  kvPage: () => ({ form: { mode: 0, method: 0 } }),
  kvSidebar: () => null,
  kvList: () => null,
  kvSharingLabel: () => undefined,
} as unknown as Native;

function keyvault() {
  const asked: { tag: string; answer(outcome: unknown): void; refuse(why: string): void }[] = [];
  const client = {
    overview: async () => unavailableOverview(),
    execute: (c: KvCommand) =>
      new Promise<KvOutcome>((resolve, reject) =>
        asked.push({ tag: c.tag, answer: (outcome) => resolve(outcome as KvOutcome), refuse: (why) => reject(new Error(why)) }),
      ),
  } as unknown as KeyvaultClientLike;
  const model = { native, keyvault: new KeyvaultModel(native, client) };
  const methods = keyvaultMethods({ model, ui: {}, platform: "darwin" } as unknown as Parameters<typeof keyvaultMethods>[0]);
  const call = async (method: string, args: Record<string, unknown> = {}) => methods[method]!(args, { window: null } as never);
  return { asked, call };
}

const flush = () => new Promise((r) => setTimeout(r, 0));

describe("Keyvault actions that overlap", () => {
  it("says a failed lock failed, though another action succeeded after it started", async () => {
    const { asked, call } = keyvault();
    const lock = call("keyvault.lock", { ids: ["a"] });
    const other = call("keyvault.setDisabled", { disabled: false });
    asked[0]!.refuse("the vault is busy");
    // Another action starts before the lock's answer is read.
    const third = call("keyvault.setDisabled", { disabled: false });
    await expect(lock).rejects.toThrow("the vault is busy");
    asked[1]!.answer({ tag: "Done" });
    asked[2]!.answer({ tag: "Done" });
    await Promise.all([other, third]);
  });

  it("does not fail an action that worked with another's error", async () => {
    const { asked, call } = keyvault();
    const lock = call("keyvault.lock", { ids: ["a"] });
    const revoke = call("keyvault.revokeGrant", { id: "g" });
    asked[1]!.refuse("no such grant");
    asked[0]!.answer({ tag: "Done" });
    await expect(revoke).rejects.toThrow("no such grant");
    await expect(lock).resolves.toMatchObject({ availability: "not_running" });
  });

  it("stays busy until the last one ends", async () => {
    const { asked, call } = keyvault();
    const first = call("keyvault.lock", { ids: ["a"] });
    const second = call("keyvault.lock", { ids: ["b"] });
    asked[0]!.answer({ tag: "Done" });
    expect(await first).toMatchObject({ busy: true });
    asked[1]!.answer({ tag: "Done" });
    expect(await second).toMatchObject({ busy: false });
  });
});

describe("setting up the Keyvault beside another action", () => {
  it("answers the recovery key, which is shown only this once", async () => {
    const { asked, call } = keyvault();
    const setup = call("keyvault.setup");
    await flush();
    const lock = call("keyvault.lock", { ids: ["a"] });
    asked[1]!.refuse("the vault is locked");
    asked[0]!.answer({ tag: "RecoveryKey", inner: { key: "ABCDE-FGHJK" } });
    await expect(lock).rejects.toThrow("the vault is locked");
    expect(await setup).toEqual({ recoveryKey: "ABCDE-FGHJK" });
  });

  it("says it did not run, never that the vault was set up without a key", async () => {
    const { asked, call } = keyvault();
    const lock = call("keyvault.lock", { ids: ["a"] });
    await expect(call("keyvault.setup")).rejects.toThrow("Another Keyvault change is still running");
    expect(asked.map((a) => a.tag)).toEqual(["Lock"]);
    asked[0]!.answer({ tag: "Done" });
    await lock;
  });
});
