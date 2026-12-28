// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { beforeEach, describe, expect, it, vi } from "vitest";

import type { TranscriptItem } from "@/bridge";
import type { DataAdapter } from "@/bridge/adapter";
import { unavailableCore } from "@/bridge/core";
import type { HostEvent } from "@/bridge/protocol";
import { BridgeStore } from "@/bridge/store";

import { accountKey, accountOf, accountWatch, resetAccountStorage, setStorageAccount, SIGNED_OUT, signOutStorage } from "./account-storage";
import { pinAgent, useAddressing } from "./addressing";
import { allowListAll, allowMachine, grantsFor } from "./agent-home/grants";
import { homeSpaceId, rememberHome } from "./agent-home/home-space";
import { addAskTask, askTask, askTasks, setThisMacConfirmed, thisMacConfirmed, updateAskTask } from "./ask-first";
import { hideDesktop, readHidden, resetHiddenDesktops } from "./hidden-desktops";

const ADA = "ada@example.com";
const BOB = "bob@example.com";
const NOTHING = { listAll: false, machines: [] };

beforeEach(() => {
  localStorage.clear();
  resetHiddenDesktops();
});

const transcript = [{ steps: [], text: "Ada's private words" }] as unknown as TranscriptItem[];

/** What a person leaves behind: approvals, a task with its conversation, and the rest. */
function work(): string {
  allowListAll("claude-code");
  allowMachine("claude-code", "m-studio");
  setThisMacConfirmed(true);
  rememberHome("claude-code", "local:home-a");
  pinAgent("local:a", "claude");
  const t = addAskTask({ prompt: "Read my mail", agent: "claude-code", os: "linux" });
  updateAskTask(t.id, { ending: "thrown", transcript });
  return t.id;
}

function expectNothing(): void {
  expect(grantsFor("claude-code")).toEqual(NOTHING);
  expect(thisMacConfirmed()).toBe(false);
  expect(homeSpaceId("claude-code")).toBeNull();
  expect(useAddressing.getState().bySpace).toEqual({});
  expect(askTasks()).toEqual([]);
}

const stored = () => JSON.stringify(Object.fromEntries(Object.entries(localStorage)));

describe("what is kept for the account signed in", () => {
  it("is not another account's after a switch, and is back when the person returns", () => {
    setStorageAccount(ADA);
    const id = work();
    setStorageAccount(BOB);
    expectNothing();
    allowMachine("claude-code", "m-bob");
    setStorageAccount(ADA);
    expect(grantsFor("claude-code")).toEqual({ listAll: true, machines: ["m-studio"] });
    expect(askTask(id)?.transcript).toEqual(transcript);
    // Read again from storage, as after a relaunch.
    resetAccountStorage();
    expectNothing();
    setStorageAccount(ADA);
    expect(askTask(id)?.transcript).toEqual(transcript);
  });

  it("leaves this device on sign-out, whatever wrote it, and only that account's", () => {
    setStorageAccount(BOB);
    addAskTask({ prompt: "Bob's", agent: "claude-code", os: "linux" });
    setStorageAccount(ADA);
    work();
    hideDesktop(ADA, "relay:studio");
    localStorage.setItem(accountKey("cua.thread.wakeNotes", ADA), JSON.stringify({ a: [{ text: "Ada's private words" }] }));
    localStorage.setItem("cua-spaces:theme", "dark");
    signOutStorage();
    expectNothing();
    expect(readHidden(ADA).size).toBe(0);
    expect(stored()).not.toMatch(/ada|private|studio/i);
    expect(localStorage.getItem("cua-spaces:theme")).toBe("dark");
    setStorageAccount(BOB);
    expect(askTasks().map((t) => t.prompt)).toEqual(["Bob's"]);
  });

  it("a second word of the same sign-out changes nothing kept since", () => {
    setStorageAccount(ADA);
    signOutStorage();
    addAskTask({ prompt: "Signed out", agent: "claude-code", os: "linux" });
    signOutStorage();
    expect(askTasks()).toHaveLength(1);
  });

  it("a sign-out before the session was read forgets what could be the account's", () => {
    localStorage.setItem("cua.askFirst.tasks", JSON.stringify([{ id: "old", prompt: "Old", createdMs: 1 }]));
    addAskTask({ prompt: "Early", agent: "claude-code", os: "linux" });
    signOutStorage();
    expectNothing();
    expect(stored()).not.toMatch(/Old|Early/);
  });

  it("work done signed out goes to the account that signs in, approvals do not", () => {
    setStorageAccount(ADA);
    addAskTask({ prompt: "Ada's", agent: "claude-code", os: "linux" }, 1);
    setStorageAccount(SIGNED_OUT);
    expectNothing();
    const id = work();
    setStorageAccount(ADA);
    expect(askTasks().map((t) => t.prompt)).toEqual(["Read my mail", "Ada's"]);
    expect(askTask(id)).toBeDefined();
    expect(grantsFor("claude-code")).toEqual(NOTHING);
    expect(thisMacConfirmed()).toBe(false);
    setStorageAccount(SIGNED_OUT);
    expectNothing();
  });

  it("what is written before the session is read joins the account's own", () => {
    setStorageAccount(ADA);
    addAskTask({ prompt: "Kept", agent: "claude-code", os: "linux" }, 1);
    resetAccountStorage();
    addAskTask({ prompt: "Early", agent: "claude-code", os: "linux" }, 2);
    expect(askTasks().map((t) => t.prompt)).toEqual(["Early"]);
    setStorageAccount(ADA);
    expect(askTasks().map((t) => t.prompt)).toEqual(["Early", "Kept"]);
  });

  it("another window's change is read, and its sign-out too", () => {
    setStorageAccount(ADA);
    allowListAll("claude-code");
    const key = accountKey("cua.agentHome.grants", ADA);
    localStorage.removeItem(key);
    window.dispatchEvent(new StorageEvent("storage", { key }));
    expect(grantsFor("claude-code")).toEqual(NOTHING);
  });

  it("work in flight knows its account was left, not that someone signed in", () => {
    setStorageAccount(SIGNED_OUT);
    const left = accountWatch();
    setStorageAccount(ADA);
    expect(left()).toBe(false);
    setStorageAccount(BOB);
    expect(left()).toBe(true);
  });

  it("reads the account from the session", () => {
    expect(accountOf({ configured: true, authMode: "user", identity: ADA })).toBe(ADA);
    expect(accountOf({ configured: true, authMode: "static-token" })).toBe("static-token");
    expect(accountOf({ configured: true, authMode: "none", identity: ADA })).toBe(SIGNED_OUT);
    expect(accountOf({ configured: false, authMode: "user", identity: ADA })).toBe(SIGNED_OUT);
  });
});

describe("entries from before they were kept per account", () => {
  beforeEach(() => {
    localStorage.setItem("cua.askFirst.tasks", JSON.stringify([{ id: "old", prompt: "Old", createdMs: 1 }]));
    localStorage.setItem("cua.agentHome.grants", JSON.stringify({ "claude-code": { listAll: true, machines: [] } }));
    localStorage.setItem("cua.askFirst.thisMacOk", "1");
  });

  it("go to the account in use, once; approvals are asked again", () => {
    setStorageAccount(ADA);
    expect(askTasks().map((t) => t.id)).toEqual(["old"]);
    expect(grantsFor("claude-code")).toEqual(NOTHING);
    expect(thisMacConfirmed()).toBe(false);
    expect(localStorage.getItem("cua.askFirst.tasks")).toBeNull();
    setStorageAccount(BOB);
    expectNothing();
  });

  it("found while signed out, are never the next account's", () => {
    setStorageAccount(SIGNED_OUT);
    expect(askTasks().map((t) => t.id)).toEqual(["old"]);
    setStorageAccount(BOB);
    expectNothing();
  });
});

describe("the bridge store", () => {
  /** A host whose session the test sets. */
  function host(identity: string | null) {
    const session = { identity, reads: [] as (() => void)[], hold: false };
    const listeners = new Set<(e: HostEvent) => void>();
    const snapshot = () => ({
      account: { configured: Boolean(session.identity), authMode: session.identity ? "user" : "none", identity: session.identity ?? undefined },
      onboarding: { completed: true },
      daemon: null,
    });
    const call = vi.fn(async (op: string) => {
      if (op === "session.signOut") session.identity = null;
      if (op !== "session.get") return null;
      const answer = snapshot();
      if (session.hold) await new Promise<void>((r) => session.reads.push(r));
      return answer;
    });
    const adapter = {
      mode: "demo",
      call,
      subscribe: (l: (e: HostEvent) => void) => {
        listeners.add(l);
        return () => listeners.delete(l);
      },
    } as unknown as DataAdapter;
    return { session, call, emit: (e: HostEvent) => listeners.forEach((l) => l(e)), store: new BridgeStore(adapter, unavailableCore("not in this test")) };
  }

  it("wipes the account's approvals, tasks and transcripts on sign-out, so the next one starts clean", async () => {
    const { store, session } = host(ADA);
    await store.refresh("session");
    work();
    expect(stored()).toContain("private words");
    await store.signOut();
    expectNothing();
    expect(stored()).not.toMatch(/ada|private/i);
    session.identity = BOB;
    await store.refresh("session");
    expectNothing();
    store.dispose();
  });

  it("keeps everything when the sign-out fails", async () => {
    const { store, call } = host(ADA);
    await store.refresh("session");
    const id = work();
    call.mockRejectedValueOnce(new Error("offline"));
    await expect(store.signOut()).rejects.toThrow("offline");
    expect(askTask(id)).toBeDefined();
    store.dispose();
  });

  it("follows an account switched by the host, and a sign-out from elsewhere", async () => {
    const { store, session, emit } = host(ADA);
    await store.refresh("session");
    work();
    session.identity = BOB;
    await store.refresh("session");
    expectNothing();
    session.identity = ADA;
    await store.refresh("session");
    expect(askTasks()).toHaveLength(1);
    session.identity = null;
    emit({ type: "session.signedOut" });
    expectNothing();
    expect(stored()).not.toMatch(/ada|private/i);
    store.dispose();
  });

  it("a session read from before the sign-out does not bring the account back", async () => {
    const { store, session } = host(ADA);
    await store.refresh("session");
    work();
    session.hold = true;
    const late = store.refresh("session");
    await Promise.resolve();
    session.hold = false;
    const out = store.signOut();
    await vi.waitFor(() => expect(askTasks()).toEqual([]));
    for (const answer of session.reads) answer();
    await Promise.all([late, out]);
    addAskTask({ prompt: "After", agent: "claude-code", os: "linux" });
    expect(localStorage.getItem(accountKey("cua.askFirst.tasks", ADA))).toBeNull();
    expect(localStorage.getItem(accountKey("cua.askFirst.tasks", SIGNED_OUT))).toContain("After");
    store.dispose();
  });
});
