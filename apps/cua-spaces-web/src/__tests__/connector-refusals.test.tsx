// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The host answers a change to an app's settings that it could not make with a
// failed part, not an error. The page says so: most of all when Cua was to be
// taken out and is still there.

import { act, cleanup, fireEvent, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { BridgeProvider, useConnections, type DataAdapter } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { unavailableCore, type CoreClient } from "@/bridge/core";
import { wasmBuilt } from "@/bridge/__tests__/testCore";
import { connectedAppsState, resetConnectedAppsState } from "@/hooks/use-connected-apps";
import { connectFailureLine, resetConnectState, useConnectors, type ConnectOutcome } from "@/hooks/use-connectors";
import { removalFailure } from "@/lib/connected-apps";
import { mountApp, stubBrowserApis } from "./app-harness";

stubBrowserApis();
beforeEach(() => {
  localStorage.clear();
  resetConnectedAppsState();
  resetConnectState();
});
afterEach(cleanup);

const STILL_IN = "Cua is still in Claude Code. Cua can't change its settings because they are read-only or belong to another user.";
const DENIED = "Permission denied (os error 13)";
const outcome = (change: string, detail = "") => ({ agents: ["claude-code"], target: "mcp", item: "cua", change, detail });
const kept = { outcomes: [outcome("failed", DENIED)], removed_sign_ins: [] };

type Answers = Record<string, (args: never) => unknown>;
const answering = (answers: Answers) => ({
  failsCreates: false,
  listsGhost: false,
  intercept: (op: string, args: unknown) => answers[op]?.(args as never),
});
const q = (s: string) => document.querySelector<HTMLElement>(s);
const found = (s: string) =>
  waitFor(() => {
    const el = q(s);
    expect(el).not.toBeNull();
    return el!;
  });
const click = (el: Element) =>
  act(async () => {
    fireEvent.click(el);
  });
const shows = (text: string) => waitFor(() => expect(q("[data-connector-detail=claude-code] header")!.textContent).toContain(text));

describe("removalFailure", () => {
  it("is null when everything is out, left alone on purpose, or the host says nothing of it", () => {
    expect(removalFailure("Codex", { removed_sign_ins: [] })).toBeNull();
    expect(removalFailure("Codex", { outcomes: [outcome("removed"), outcome("skipped", "kept for cursor")], removed_sign_ins: [] })).toBeNull();
  });

  it("says Cua is still there, and why, when any part stayed", () => {
    const say = (detail: string) => removalFailure("Codex", { outcomes: [outcome("removed"), outcome("failed", detail)], removed_sign_ins: [] });
    expect(say(DENIED)).toContain("read-only");
    expect(say("config.toml is not valid TOML.")).toBe("Cua is still in Codex. Cua said: config.toml is not valid TOML.");
    expect(say("")).toBe("Cua is still in Codex. Its settings couldn't be changed.");
  });
});

describe.skipIf(!wasmBuilt)("an app's page", () => {
  it("says Cua is still in the app when Remove could not take it out", async () => {
    await mountApp("/settings/connections/claude-code", answering({ "agents.disconnect": () => kept }));
    await click(await found("[data-connector-remove]"));
    await shows(STILL_IN);
    // The person's choice holds all the same: Cua does not add itself again.
    expect(connectedAppsState().off).toContain("claude-code");
  });

  it("says nothing of it when Remove worked", async () => {
    await mountApp("/settings/connections/claude-code", answering({ "agents.disconnect": () => ({ outcomes: [outcome("removed")], removed_sign_ins: [] }) }));
    await click(await found("[data-connector-remove]"));
    await waitFor(() => expect(connectedAppsState().off).toContain("claude-code"));
    expect(connectFailureLine("claude-code")).toBe("");
  });

  it("says Cua's tools are still in the app when their switch could not turn them off", async () => {
    await mountApp("/settings/connections/claude-code", answering({ "agents.disconnect": () => kept }));
    await click(await found("[data-connector-toggle=mcp]"));
    await shows(STILL_IN);
  });

  it("says why a switch could not add its part", async () => {
    const parts = [{ part: "skills", status: "failed", where: null, line: "Couldn't add the cua skill: disk is full" }];
    await mountApp(
      "/settings/connections/claude-code",
      // Only the tools count for `tools_ok`: skills that failed say so in their own part.
      answering({ "agents.connect": () => [{ agent: "claude-code", tools_ok: true, tools_line: null, sign_in: null, parts }] }),
    );
    const toggle = await found("[data-connector-toggle=skills]");
    if (toggle.getAttribute("aria-checked") === "true") {
      await click(toggle);
      await waitFor(() => expect(q("[data-connector-toggle=skills]")!.getAttribute("aria-checked")).toBe("false"));
    }
    await click(q("[data-connector-toggle=skills]")!);
    await shows("Couldn't set up Claude Code. Cua said: Couldn't add the cua skill: disk is full.");
  });
});

describe("the hooks", () => {
  const wrapper = (answers: Answers, core: CoreClient = unavailableCore("test: no core")) => {
    const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
    const adapter = Object.assign(Object.create(demo) as DataAdapter, {
      call: (async (op: string, args: never) => (answers[op] ? answers[op](args) : demo.call(op as never, args))) as DataAdapter["call"],
    });
    return ({ children }: { children?: React.ReactNode }) => (
      <BridgeProvider adapter={adapter} core={core} storeOptions={{ tickMs: 60_000 }}>
        {children}
      </BridgeProvider>
    );
  };

  it("Disconnect on the Agents page notes that Cua is still in the app", async () => {
    const { result } = renderHook(() => useConnections(), { wrapper: wrapper({ "agents.disconnect": () => kept }) });
    await waitFor(() => expect(result.current.report).not.toBeNull());
    await act(() => result.current.act("claude-code", "disconnect"));
    expect(result.current.notes["claude-code"]).toBe(STILL_IN);
  });

  it("a Connect with a device code fails before the sign-in when Cua's tools could not be added", async () => {
    const plan = { appToken: false, tools: true, device: true, provider: null, tokenProvider: "openai" };
    const core = Object.assign(unavailableCore("test: no core"), {
      tryCall: (op: string) => (op === "connectors.connectPlan" ? plan : undefined),
    }) as CoreClient;
    let signIns = 0;
    const { result } = renderHook(() => useConnectors(), {
      wrapper: wrapper(
        {
          "agents.connect": () => [{ agent: "codex", tools_ok: false, tools_line: "Couldn't add Cua to ~/.codex/config.toml", sign_in: null }],
          "agents.setupDriver": () => [],
          "agents.signInStart": () => (signIns++, { id: "1", url: "https://example.com", code: "AAAA" }),
        },
        core,
      ),
    });
    await waitFor(() => expect(result.current.apps.rows).not.toBeNull());
    let ended: ConnectOutcome | undefined;
    await act(async () => {
      ended = await result.current.connectApp("codex");
    });
    expect(ended).toBe("failed");
    expect(signIns).toBe(0);
    expect(connectFailureLine("codex")).toBe("Couldn't add Cua to ~/.codex/config.toml");
  });
});
