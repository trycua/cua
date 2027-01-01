// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// A Home task whose computer refuses: a delete that fails leaves the task as
// it was, and a reply that fails stays in the box to send again.

import { createMemoryHistory, createRootRoute, createRouter, RouterProvider } from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { BridgeProvider, type DataAdapter, type HostStatus } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { testCore } from "@/bridge/__tests__/testCore";
import { AskFirstTask } from "@/components/ask-first/task-view";
import { ToastProvider } from "@/components/ui/toast";
import { addAskTask, addImportedTask, askTask, resetAskTasks, setThisMacConfirmed, type AskTask } from "@/lib/ask-first";

import { stubBrowserApis } from "./app-harness";

stubBrowserApis();
beforeEach(() => {
  localStorage.clear();
  resetAskTasks();
});
afterEach(cleanup);

/** Answers an op itself; undefined leaves it to the demo host. */
type Answer = (args: Record<string, unknown>) => Promise<unknown> | undefined;

/** The task's page on the demo host, with `answers` in place of the host's own. Returns the ops called. */
async function openTask(task: AskTask, answers: Record<string, Answer>) {
  const demo = createDemoAdapter({ latencyMs: 1, stepMs: 4 });
  const calls: { op: string; args: Record<string, unknown> }[] = [];
  const adapter: DataAdapter = {
    ...demo,
    subscribe: (l) => demo.subscribe(l),
    call: (async (op: string, args: Record<string, unknown>) => {
      calls.push({ op, args });
      return (await answers[op]?.(args)) ?? demo.call(op as never, args as never);
    }) as DataAdapter["call"],
  };
  const router = createRouter({
    routeTree: createRootRoute({ component: () => <AskFirstTask taskId={task.id} /> }),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  await router.load();
  render(
    <BridgeProvider adapter={adapter} core={await testCore()}>
      <ToastProvider>
        <RouterProvider router={router as never} />
      </ToastProvider>
    </BridgeProvider>,
  );
  return { count: (op: string) => calls.filter((c) => c.op === op).length, calls };
}

/** A promise settled by the test. */
function held() {
  let resolve!: (v: unknown) => void;
  let reject!: (e: Error) => void;
  const promise = new Promise<unknown>((res, rej) => ((resolve = res), (reject = rej)));
  return { promise, resolve, reject };
}

const SPACE = "relay:linux-box/ubuntu-build";
const finishedTask = () => addAskTask({ prompt: "Bisect the flaky test", agent: "demo-agent", os: "linux", spaceId: SPACE, runId: "run-atlas-12" });
const CHAT = { agent: "demo-agent", id: "0b1e5c2a-1111-4222-8333-944445555666", title: "Kettle timer", cwd: "/Users/demo/code/kettle", lastActiveMs: 1 };
const SENT = { delivered: true, run_id: "run-atlas-12", status: "running", phase: "", reason: "" };

const state = () => document.querySelector<HTMLElement>("[data-task-state]")?.dataset.taskState;
const box = () => screen.getByRole("textbox") as HTMLTextAreaElement;
const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;
const type = (value: string) => fireEvent.change(box(), { target: { value } });
const click = (name: string) => act(async () => void fireEvent.click(button(name)));
const settle = (f: () => void) => act(async () => f());

async function throwAway() {
  await waitFor(() => expect(state()).toBe("done"));
  await click("Throw it away");
  // The dialog's own button, over the card's.
  await act(async () => void fireEvent.click(screen.getByRole("alertdialog").querySelector("button:last-of-type")!));
}

describe("throwing a task's computer away", () => {
  it("leaves the task as it was when the delete fails, says so, and can be tried again", async () => {
    const task = finishedTask();
    let refuse = true;
    const first = held();
    const page = await openTask(task, { "spaces.delete": () => (refuse ? first.promise : undefined) });
    await throwAway();
    await waitFor(() => expect(page.count("spaces.delete")).toBe(1));
    // While it is being deleted: not thrown away yet, and not asked for twice.
    expect(askTask(task.id)!.ending).toBeNull();
    expect(button("Throw it away").disabled).toBe(true);
    expect(button("Keep it").disabled).toBe(true);
    expect(box().disabled).toBe(true);

    await settle(() => first.reject(new Error("the host is offline")));
    await screen.findByText("Couldn't throw the computer away");
    expect(screen.getByText("the host is offline")).toBeTruthy();
    expect(askTask(task.id)).toMatchObject({ ending: null, endedMs: null, transcript: null, lastStatus: null });
    expect(state()).toBe("done");
    expect(box().disabled).toBe(false);

    refuse = false;
    await throwAway();
    await waitFor(() => expect(state()).toBe("thrown"));
    expect(page.count("spaces.delete")).toBe(2);
  });

  it("keeps the conversation with the task once the computer is gone", async () => {
    const task = finishedTask();
    await openTask(task, {});
    await throwAway();
    await waitFor(() => expect(askTask(task.id)!.ending).toBe("thrown"));
    expect(askTask(task.id)!.transcript!.length).toBeGreaterThan(0);
    expect(askTask(task.id)!.lastStatus).toBe("idle");
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});

describe("a reply to a task", () => {
  it("stays in the box when it can't be sent, and reaches the Space's thread only once it was", async () => {
    let refuse = true;
    const first = held();
    const page = await openTask(finishedTask(), { "agents.message": () => (refuse ? first.promise : Promise.resolve(SENT)) });
    await waitFor(() => expect(state()).toBe("done"));
    type("Try the older kernel too");
    await act(async () => void fireEvent.keyDown(box(), { key: "Enter" }));
    // A second Enter while it is being sent sends nothing more.
    await act(async () => void fireEvent.keyDown(box(), { key: "Enter" }));
    expect(button("Send").disabled).toBe(true);
    expect(state()).toBe("working");

    await settle(() => first.reject(new Error("connection lost")));
    await screen.findByText("connection lost");
    expect(page.count("agents.message")).toBe(1);
    expect(box().value).toBe("Try the older kernel too");
    expect(state()).toBe("done");
    expect(page.count("thread.post")).toBe(0);

    refuse = false;
    await click("Send");
    await waitFor(() => expect(box().value).toBe(""));
    expect(page.calls.filter((c) => c.op === "agents.message").map((c) => c.args.text)).toEqual(["Try the older kernel too", "Try the older kernel too"]);
    expect(page.count("thread.post")).toBe(1);
  });

  it("takes only what was sent out of the box", async () => {
    const sending = held();
    await openTask(finishedTask(), { "agents.message": () => sending.promise });
    await waitFor(() => expect(state()).toBe("done"));
    type("First");
    await click("Send");
    type("First\nand then this");
    await settle(() => sending.resolve(SENT));
    await waitFor(() => expect(box().value).toBe("and then this"));
  });
});

describe("a continued chat", () => {
  const SHARED: Partial<HostStatus> = { configured: true, sharing: true, shareDesktop: true, mode: "relay", machineId: "this-mac-1" };
  const hostStatus = (status: Partial<HostStatus>) => () => Promise.resolve(status);

  it.each([
    ["with its earlier messages", () => Promise.resolve({ messages: [{ key: "1", role: "person", text: "Why does it fail?", tsMs: 1 }], earlierOmitted: 0 })],
    ["whose earlier messages can't be read", () => Promise.reject(new Error("no such chat"))],
  ])("%s keeps the first message when it can't start, and Try again sends what the box says", async (_chat, history) => {
    setThisMacConfirmed(true);
    const task = addImportedTask(CHAT);
    let refuse = true;
    const page = await openTask(task, {
      "agents.threadHistory": history,
      "host.status": hostStatus(SHARED),
      "agents.start": () => (refuse ? Promise.reject(new Error("connection lost")) : Promise.resolve({ run_id: "run-new", agent: "demo-agent" })),
    });
    type("Pin it to UTC");
    await click("Send");
    await waitFor(() => expect(askTask(task.id)!.error).toBe("connection lost"));
    expect(box().value).toBe("Pin it to UTC");

    refuse = false;
    type("Pin it to UTC, please");
    await act(async () => void fireEvent.click(await screen.findByRole("button", { name: "Try again" })));
    await waitFor(() => expect(askTask(task.id)!.runId).toBe("run-new"));
    expect(page.calls.filter((c) => c.op === "agents.start").map((c) => c.args.prompt)).toEqual(["Pin it to UTC", "Pin it to UTC, please"]);
    expect(box().value).toBe("");
  });

  it("remembers the message with the task when this computer isn't shared", async () => {
    const task = addImportedTask(CHAT);
    await openTask(task, { "host.status": hostStatus({ ...SHARED, sharing: false }) });
    type("Pin it to UTC");
    await click("Send");
    await waitFor(() => expect(askTask(task.id)!.error).toContain("isn't shared"));
    expect(askTask(task.id)!.prompt).toBe("Pin it to UTC");
  });

  it("keeps a follow-up that can't be sent", async () => {
    const task = addAskTask({
      prompt: "Pin it to UTC",
      agent: "demo-agent",
      os: "macos",
      onHost: true,
      spaceId: SPACE,
      runId: "run-atlas-12",
      imported: { sessionId: CHAT.id, title: CHAT.title, cwd: CHAT.cwd, lastActiveMs: 1 },
    });
    await openTask(task, { "agents.message": () => Promise.reject(new Error("connection lost")) });
    type("And the docs");
    await click("Send");
    await screen.findByText("connection lost");
    expect(box().value).toBe("And the docs");
  });
});
