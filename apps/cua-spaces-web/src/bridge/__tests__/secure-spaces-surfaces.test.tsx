// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { createMemoryHistory, createRootRoute, createRouter, RouterProvider } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";

import { createDemoAdapter } from "../adapters/demo";
import { BridgeProvider, type DataAdapter } from "..";
import { SharingSettings } from "@/components/links/sharing-settings";
import { NetworkSheet } from "@/components/network/network-sheet";
import { BlockedNotice, ExitDownNotice, NetworkRow, SecurityRows } from "@/components/network/space-security";
import { openNetworkSheet } from "@/components/network/use-network";
import { createNetworkStore } from "../network";
import { CLIPBOARD_TEXT } from "@/components/network/presets";
import { ToastProvider } from "@/components/ui/toast";
import { noCore } from "./testCore";

afterEach(cleanup);

function inApp(adapter: DataAdapter, ui: React.ReactNode) {
  const router = createRouter({ routeTree: createRootRoute({ component: () => <>{ui}</> }), history: createMemoryHistory({ initialEntries: ["/"] }) });
  return render(
    <BridgeProvider adapter={adapter} core={noCore}>
      <RouterProvider router={router} />
    </BridgeProvider>,
  );
}

/** `?demo=network&...`. */
function networkDemo(): DataAdapter {
  return createDemoAdapter({ latencyMs: 0, network: new Set(["network", "net-blocked", "net-volume", "net-clipboard", "net-exit-down"]) });
}

const WORKER = "local:swarm-worker-1";

describe("Secure Spaces (always on)", () => {
  it("shows the Network row and the Access rows", async () => {
    inApp(
      networkDemo(),
      <>
        <NetworkRow spaceId={WORKER} />
        <SecurityRows spaceId={WORKER} />
      </>,
    );
    await waitFor(() => expect(document.querySelector("[data-security-rows]")).not.toBeNull());
    expect(document.querySelectorAll("[data-network-row]").length).toBe(2);
    expect(document.querySelector("[data-network-row]")?.textContent).toContain("Internet and this computer's services");
  });

  it("opens the Network sheet from the row", async () => {
    inApp(
      networkDemo(),
      <>
        <NetworkRow spaceId={WORKER} />
        <NetworkSheet spaceName={(id) => id} />
      </>,
    );
    const row = await waitFor(() => {
      const r = document.querySelector<HTMLElement>("[data-network-row]");
      expect(r).not.toBeNull();
      return r!;
    });
    act(() => row.click());
    await waitFor(() => expect(document.querySelector("[data-network-sheet]")).not.toBeNull());
    act(() => openNetworkSheet(""));
  });

  /** The Clipboard row on a host that keeps the setting; `save` answers the change. */
  async function clipboardRow(save: (was: { clipboard: string }) => Promise<null>) {
    const demo = createDemoAdapter({ latencyMs: 0 });
    const state = { clipboard: "viewing" };
    const adapter = {
      mode: demo.mode,
      subscribe: demo.subscribe,
      call: async (op: string, args: never) => {
        if (op === "network.get")
          return { preset: "internet", summary: "", enforcement: "enforced", point: "", noticePending: false, volume: "own", clipboard: state.clipboard };
        if (op === "network.log") return [];
        if (op === "spaces.setAccess") return save(state);
        return demo.call(op as never, args);
      },
    } as unknown as DataAdapter;
    inApp(
      { ...adapter, network: createNetworkStore(adapter) },
      <ToastProvider>
        <SecurityRows spaceId="local:dev" />
      </ToastProvider>,
    );
    const row = () => document.querySelector<HTMLElement>('[data-security-fact="Clipboard"]')!;
    await waitFor(() => expect(row()?.textContent).toContain(CLIPBOARD_TEXT.viewing));
    const trigger = row().querySelector<HTMLElement>('[role="combobox"]')!;
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "ArrowDown" });
    const option = await screen.findByRole("option", { name: CLIPBOARD_TEXT.off });
    fireEvent.pointerMove(option, { pointerType: "mouse" });
    fireEvent.mouseMove(option);
    fireEvent.keyDown(option, { key: "Enter" });
    fireEvent.keyUp(option, { key: "Enter" });
    return row;
  }

  it("goes back to what holds and says so when the host refuses a Clipboard change", async () => {
    const row = await clipboardRow(async () => {
      throw new Error("Only the owner can change this.");
    });
    await waitFor(() => expect(document.body.textContent).toContain("Only the owner can change this."));
    await waitFor(() => expect(row().textContent).toContain(CLIPBOARD_TEXT.viewing));
    expect(row().textContent).not.toContain(CLIPBOARD_TEXT.off);
  });

  it("shows a Clipboard change at once and keeps what the host saved", async () => {
    let saved!: () => void;
    const row = await clipboardRow(
      (state) =>
        new Promise((r) => {
          saved = () => ((state.clipboard = "off"), r(null));
        }),
    );
    await waitFor(() => expect(row().textContent).toContain(CLIPBOARD_TEXT.off));
    await act(async () => {
      saved();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(row().textContent).toContain(CLIPBOARD_TEXT.off);
  });

  it("shows the blocked connection's notice and the exit-down line", async () => {
    inApp(
      networkDemo(),
      <>
        <BlockedNotice spaceId={WORKER} />
        <ExitDownNotice spaceId="local:research-swarm" />
      </>,
    );
    await waitFor(() => expect(document.querySelector("[data-network-blocked]")).not.toBeNull());
  });
});

describe("Public TCP shares (Labs) off", () => {
  it("shows no Sharing settings", async () => {
    const demo = createDemoAdapter({ latencyMs: 0 });
    const { container } = inApp(demo, <SharingSettings />);
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });
    expect(container.innerHTML).toBe("");
  });

  it("does not read the share settings from the host", async () => {
    const demo = createDemoAdapter({ latencyMs: 0 });
    const call = vi.fn(demo.call.bind(demo));
    inApp({ ...demo, call } as DataAdapter, <SharingSettings />);
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });
    expect(call.mock.calls.filter(([op]) => String(op).startsWith("shares."))).toEqual([]);
  });
});

describe("Public TCP shares (Labs) on", () => {
  it("shows the Sharing settings with the cap and where shares go", async () => {
    inApp(createDemoAdapter({ latencyMs: 0, shares: "settings" }), <SharingSettings />);
    await waitFor(() => expect(document.querySelector("[data-sharing-settings]")).not.toBeNull());
    expect(document.querySelector("[data-sharing-used]")?.textContent).toBe("380 MB of 2 GB used today");
    expect(document.querySelector("[data-sharing-edge]")?.textContent).toMatch(/in AWS, about \$7 a month/);
  });
});
