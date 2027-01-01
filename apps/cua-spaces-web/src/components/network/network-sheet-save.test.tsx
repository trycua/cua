// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Save takes what the sheet shows, the text still in a field included: a port,
// a rule or a proxy left there must never save as more access than it says.

import { createMemoryHistory, createRootRoute, createRouter, RouterProvider } from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { BridgeProvider, type DataAdapter } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { noCore } from "@/bridge/__tests__/testCore";
import { createNetworkStore } from "@/bridge/network";

import { NetworkSheet } from "./network-sheet";
import { closeNetworkSheet, openNetworkSheet } from "./use-network";

afterEach(() => {
  act(() => closeNetworkSheet());
  cleanup();
});

const ID = "local:dev";

/** The sheet over the store the apps use, on a host that answers `wire`; `sent` is each `network.set` it got. */
async function open(wire: Record<string, unknown> = {}) {
  const sent: Record<string, unknown>[] = [];
  const call = async (op: string, args: Record<string, unknown>) => {
    if (op === "network.set") {
      sent.push(args);
      return { applied: "now" };
    }
    if (op === "network.log") return [];
    return { preset: "internet", localhostPorts: [], allow: [], deny: [], enforcement: "enforced", clipboard: "viewing", volume: "own", ...wire };
  };
  const demo = createDemoAdapter({ latencyMs: 0 });
  const network = createNetworkStore({ call } as unknown as DataAdapter);
  // The row that opens the sheet shows only once the Space's network was read.
  await waitFor(() => expect(network.get(ID)).not.toBeNull());
  const adapter: DataAdapter = { ...demo, network };
  const router = createRouter({
    routeTree: createRootRoute({ component: () => <NetworkSheet spaceName={(x) => x} /> }),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(
    <BridgeProvider adapter={adapter} core={noCore}>
      <RouterProvider router={router} />
    </BridgeProvider>,
  );
  act(() => openNetworkSheet(ID));
  await waitFor(() => expect(q("[data-network-sheet]")).not.toBeNull());
  return sent;
}

const q = <E extends HTMLElement = HTMLElement>(sel: string) => document.querySelector<E>(sel);
const click = (sel: string) => act(() => q(sel)!.click());
const type = (sel: string, value: string) => fireEvent.change(q(sel)!, { target: { value } });
const save = () => click("[data-network-save]");
const saveDisabled = () => q<HTMLButtonElement>("[data-network-save]")!.disabled;

const LOCALHOST = '[data-network-extra="localhost"] [role="checkbox"]';
const PORT = '[aria-label="Add a port"]';
const ENTRY = "[data-network-entry]";
const PROXY = "[data-network-proxy]";

/** Picks an "Exit through" choice. */
async function exitThrough(name: string) {
  const trigger = q('[aria-label="Exit through"]')!;
  trigger.focus();
  fireEvent.keyDown(trigger, { key: "ArrowDown" });
  const option = await screen.findByRole("option", { name });
  fireEvent.pointerMove(option, { pointerType: "mouse" });
  fireEvent.mouseMove(option);
  fireEvent.keyDown(option, { key: "Enter" });
  fireEvent.keyUp(option, { key: "Enter" });
  await waitFor(() => expect(screen.queryByRole("option", { name })).toBeNull());
}

describe("a port still in the field", () => {
  it("is the only one opened, never every port of this computer", async () => {
    const sent = await open();
    click(LOCALHOST);
    type(PORT, "3000");
    save();
    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({ network: "localhost:3000" });
  });

  it("joins the ports already listed, once", async () => {
    const sent = await open({ preset: "localhost", localhostPorts: [5432] });
    type(PORT, "3000");
    save();
    expect(sent[0]).toMatchObject({ network: "localhost:5432,3000" });
  });

  it("that is no port is not saved as every port", async () => {
    const sent = await open();
    click(LOCALHOST);
    type(PORT, "70000");
    fireEvent.keyDown(q(PORT)!, { key: "Enter" });
    expect(q<HTMLInputElement>(PORT)!.value).toBe("70000");
    expect(q("[data-network-port-hint]")).not.toBeNull();
    expect(saveDisabled()).toBe(true);
    save();
    expect(sent).toHaveLength(0);
  });

  it("does not hold Save up once this computer's services are off again", async () => {
    const sent = await open();
    click(LOCALHOST);
    type(PORT, "70000");
    click(LOCALHOST);
    save();
    expect(sent[0]).toMatchObject({ network: "internet" });
  });

  it("left empty still means every port, as the field says", async () => {
    const sent = await open();
    click(LOCALHOST);
    expect(q<HTMLInputElement>(PORT)!.placeholder).toBe("Every port");
    save();
    expect(sent[0]).toMatchObject({ network: "localhost:all" });
  });
});

describe("a rule still in Custom's field", () => {
  it("is saved in the list picked for it", async () => {
    const sent = await open({ preset: "custom", deny: ["ads.example.com"] });
    const block = [...document.querySelectorAll<HTMLElement>('[aria-label="List"] *')].find((e) => e.textContent === "Block")!;
    act(() => block.click());
    type(ENTRY, "Tracker.example.com");
    save();
    expect(sent[0]).toMatchObject({ network: "custom", allow: [], deny: ["ads.example.com", "tracker.example.com"] });
  });

  it("that can't be used is not dropped by Save", async () => {
    const sent = await open({ preset: "custom" });
    for (const entry of ["tracker", "169.254.169.254"]) {
      type(ENTRY, entry);
      expect(saveDisabled()).toBe(true);
    }
    save();
    expect(sent).toHaveLength(0);
  });
});

describe("a SOCKS5 proxy that isn't filled in", () => {
  it("is not saved as the Space's own network", async () => {
    const sent = await open();
    await exitThrough("SOCKS5 proxy");
    expect(saveDisabled()).toBe(true);
    type(PROXY, "socks5://proxy.example.com");
    expect(q("[data-network-proxy-hint]")).not.toBeNull();
    save();
    expect(sent).toHaveLength(0);
    type(PROXY, " socks5://proxy.example.com:1080 ");
    save();
    expect(sent[0]).toMatchObject({ network: "internet", via: "socks5://proxy.example.com:1080" });
  });

  it("does not save the last whole address once it was changed to an unfinished one", async () => {
    const sent = await open({ via: "socks5://old.example.com:1080" });
    type(PROXY, "socks5://new.example.com");
    save();
    expect(sent).toHaveLength(0);
  });

  it("keeps the typed address while another exit is tried", async () => {
    const sent = await open();
    await exitThrough("SOCKS5 proxy");
    type(PROXY, "socks5://proxy.example.com:1080");
    await exitThrough("This computer");
    expect(q(PROXY)).toBeNull();
    await exitThrough("SOCKS5 proxy");
    expect(q<HTMLInputElement>(PROXY)!.value).toBe("socks5://proxy.example.com:1080");
    await exitThrough("This computer");
    save();
    expect(sent[0]).toMatchObject({ via: "this-machine" });
  });

  it("keeps an address the host already has, whatever its form", async () => {
    const sent = await open({ via: "socks5://[::1]:1080" });
    save();
    expect(sent[0]).toMatchObject({ via: "socks5://[::1]:1080" });
  });
});
