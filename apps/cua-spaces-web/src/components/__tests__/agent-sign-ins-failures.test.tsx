// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Removing or renaming a saved sign-in that the host refuses is never silent:
// the page says it failed, and why, while the sign-in stays listed.

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { AgentGroup } from "@/bridge";
import type { DataAdapter } from "@/bridge/adapter";

const seen = vi.hoisted(() => ({ toasts: [] as { title: string; description: string }[] }));

/** Two saved Claude Code sign-ins: the first saved (no slot), and another beside it. */
const group = {
  app: "claude-code",
  accounts: [
    { env: "CLAUDE_CODE_OAUTH_TOKEN", slot: null, line: "Personal", selected: true, provider: "anthropic" },
    { env: "CLAUDE_CODE_OAUTH_TOKEN", slot: "work", line: "Work", selected: false, provider: "anthropic" },
  ],
} as unknown as AgentGroup;

vi.mock("@/components/ui/toast", () => ({
  toastError: (title: string) => (e: unknown) => void seen.toasts.push({ title, description: e instanceof Error ? e.message : String(e) }),
}));
vi.mock("@/bridge", async (original) => ({
  ...(await original<typeof import("@/bridge")>()),
  agentsView: () => ({ groups: [group] }),
}));

import { BridgeProvider } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { unavailableCore } from "@/bridge/core";
import { AgentSignIns } from "@/components/settings/connections/agent-sign-ins";
import type { Connectors } from "@/hooks/use-connectors";

afterEach(() => {
  cleanup();
  seen.toasts.length = 0;
});

const REFUSED = "the keychain is locked";
const core = unavailableCore("test: no core");
const connectors = { input: {}, useCredential: async () => {} } as unknown as Pick<Connectors, "input" | "useCredential">;

/** The page over a demo host that refuses (or takes) each remove and rename. */
async function mount(refuses: boolean) {
  const base = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  const calls: { op: string; args: unknown }[] = [];
  const adapter = Object.assign(Object.create(base) as DataAdapter, {
    call: ((op: string, args: unknown) => {
      if (op === "agentKeys.remove" || op === "agentKeys.rename") {
        calls.push({ op, args });
        return refuses ? Promise.reject(new Error(REFUSED)) : Promise.resolve({ keys: [], providers: [], available: true, unavailable: null });
      }
      return (base.call as (o: string, a: unknown) => Promise<unknown>).call(base, op, args);
    }) as DataAdapter["call"],
  });
  render(
    <BridgeProvider adapter={adapter} core={core}>
      <AgentSignIns agent="claude-code" c={connectors} />
    </BridgeProvider>,
  );
  await waitFor(() => expect(row("work")).not.toBeNull());
  return calls;
}

const row = (id: string) => document.querySelector<HTMLElement>(`[data-manage-account="${id}"]`);
const settle = () => act(() => new Promise((r) => setTimeout(r, 10)));

async function remove(id: string) {
  fireEvent.click(row(id)!.querySelector("[data-manage-remove]")!);
  fireEvent.click(row(id)!.querySelector("[data-manage-confirm-remove]")!);
  await settle();
}

async function rename(id: string, name: string) {
  fireEvent.click(row(id)!.querySelector("[data-manage-rename]")!);
  const input = row(id)!.querySelector("input")!;
  fireEvent.change(input, { target: { value: name } });
  fireEvent.keyDown(input, { key: "Enter" });
  await settle();
}

describe("a saved sign-in the host could not change", () => {
  it.each([
    ["work", { env: "CLAUDE_CODE_OAUTH_TOKEN", slot: "work" }],
    ["CLAUDE_CODE_OAUTH_TOKEN", { env: "CLAUDE_CODE_OAUTH_TOKEN", keepOthers: true }],
  ])("says %s could not be removed, and why", async (id, args) => {
    const calls = await mount(true);
    await remove(id);
    expect(calls).toEqual([{ op: "agentKeys.remove", args }]);
    expect(seen.toasts).toEqual([{ title: "Couldn't remove the sign-in", description: REFUSED }]);
    expect(row(id)).not.toBeNull();
  });

  it("says it could not be renamed, and why", async () => {
    const calls = await mount(true);
    await rename("work", "Client");
    expect(calls).toEqual([{ op: "agentKeys.rename", args: { env: "CLAUDE_CODE_OAUTH_TOKEN", slot: "work", label: "Client" } }]);
    expect(seen.toasts).toEqual([{ title: "Couldn't rename the sign-in", description: REFUSED }]);
  });

  it("says nothing when the change worked", async () => {
    const calls = await mount(false);
    await rename("work", "Client");
    await remove("work");
    expect(calls.map((c) => c.op)).toEqual(["agentKeys.rename", "agentKeys.remove"]);
    expect(seen.toasts).toEqual([]);
  });
});
