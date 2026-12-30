// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// "Copied" is said only for text that is on the clipboard. A browser refuses
// one on a page without focus or permission, and a page on plain http has none.

import { createMemoryHistory, createRootRoute, createRouter, RouterProvider } from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { BridgeProvider, type DataAdapter } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { noCore } from "@/bridge/__tests__/testCore";
import { RunAgentDialog } from "@/components/agents/run-agent-dialog";
import { FailureDetails } from "@/components/space-thread/failure-note";
import { ReadyScreen } from "@/components/first-run-new/first-run-new";
import { PromptBox } from "@/components/ui/prompt-box";
import { toast, ToastProvider } from "@/components/ui/toast";
import { readyView } from "@/lib/first-run-new";

const clipboard = (writeText: (() => Promise<void>) | null) =>
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: writeText ? { writeText } : undefined });
const refused = () => Promise.reject(new DOMException("Write permission denied.", "NotAllowedError"));

afterEach(() => {
  cleanup();
  Reflect.deleteProperty(navigator, "clipboard");
});

const press = (el: Element) =>
  act(async () => {
    fireEvent.click(el);
    await new Promise((r) => setTimeout(r, 0));
  });

describe.each([
  ["the browser refuses", refused],
  ["the page has no clipboard", null],
])("Copy when %s", (_, write) => {
  it("does not say Copied for a failed agent's error", async () => {
    clipboard(write);
    render(<FailureDetails message="401 token expired" />);
    fireEvent.click(document.querySelector("[data-failure-details]")!);
    const button = document.querySelector("[data-failure-copy]")!;
    await press(button);
    expect(button.textContent).not.toContain("Copied");
  });

  it("does not say Copied on an error's toast", async () => {
    clipboard(write);
    render(<ToastProvider>{null}</ToastProvider>);
    act(() => void toast("Couldn't start", { description: `no route ${_}`, type: "error" }));
    await screen.findByText(`no route ${_}`);
    const buttons = [...document.querySelectorAll("[data-toast-copy]")];
    for (const b of buttons) await press(b);
    expect(buttons.map((b) => b.textContent?.trim())).not.toContain("Copied");
  });

  it("does not say or report Copied for the first run's command", async () => {
    clipboard(write);
    const onCopied = vi.fn();
    render(
      <ReadyScreen view={readyView({ os: "macos", agent: "claude-code", computers: ["this"] })} agent="claude-code" onDone={() => {}} onCopied={onCopied} />,
    );
    await press(screen.getByRole("button", { name: "Copy" }));
    expect(screen.queryByRole("button", { name: "Copied" })).toBeNull();
    expect(onCopied).not.toHaveBeenCalled();
  });

  it("keeps the request open instead of leaving for Agents without it", async () => {
    clipboard(write);
    const demo = createDemoAdapter({ latencyMs: 0 });
    const adapter = {
      ...demo,
      call: async (op: string, args: never) =>
        op === "agents.setup"
          ? [{ agent: "codex", name: "Codex", installed: true, configured: true, detail: "", skillsInstalled: 1, skillsTotal: 1, mcpConfig: "", skillsDir: "" }]
          : demo.call(op as never, args),
    } as unknown as DataAdapter;
    const onOpenChange = vi.fn();
    const space = { id: "local:test", name: "Test", os: "linux", status: "running", detail: "", lastUsedAt: 0, scene: "blank" } as const;
    const routeTree = createRootRoute({ component: () => <RunAgentDialog open onOpenChange={onOpenChange} space={space} /> });
    const router = createRouter({ routeTree, history: createMemoryHistory({ initialEntries: ["/"] }) });
    render(
      <BridgeProvider adapter={adapter} core={noCore}>
        <RouterProvider router={router} />
      </BridgeProvider>,
    );
    await press(await screen.findByRole("button", { name: "Copy and see Agents" }));
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(router.state.location.pathname).toBe("/");
    expect(document.activeElement).toBe(document.querySelector("[data-run-agent-prompt]"));
  });

  it("selects a prompt to copy by hand instead, and counts that copy", async () => {
    clipboard(write);
    const onCopy = vi.fn();
    render(<PromptBox aria-label="Prompt" value="join code 1234" onCopy={onCopy} />);
    await press(document.querySelector("[data-prompt-copy]")!);
    expect(document.querySelector("[data-prompt-copy='copied']")).toBeNull();
    expect(onCopy).not.toHaveBeenCalled();
    const box = screen.getByLabelText<HTMLTextAreaElement>("Prompt");
    expect(document.activeElement).toBe(box);
    expect(box.value.slice(box.selectionStart, box.selectionEnd)).toBe("join code 1234");
    fireEvent.copy(box);
    expect(onCopy).toHaveBeenCalledTimes(1);
    expect(document.querySelector("[data-prompt-copy='copied']")).not.toBeNull();
  });
});

it("says Copied once the text is there", async () => {
  const write = vi.fn(async () => {});
  clipboard(write);
  render(<PromptBox aria-label="Prompt" value="join code 1234" />);
  await press(document.querySelector("[data-prompt-copy]")!);
  expect(write).toHaveBeenCalledWith("join code 1234");
  expect(document.querySelector("[data-prompt-copy='copied']")).not.toBeNull();
});
