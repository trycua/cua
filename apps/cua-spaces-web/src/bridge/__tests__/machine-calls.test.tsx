// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import type { HostStatus } from "../contracts/host";
import type { SpaceRow } from "../contracts/spaces";
import type { CoreClient } from "../core";
import { isThisMachine } from "../derive";
import { BridgeProvider, useAgents, useSpaceDetail, useSpaces, type AgentsHook, type SpacesHook } from "../index";
import { noCore, testCore, wasmBuilt } from "./testCore";

afterEach(cleanup);

/** One of your machines through the relay, as the SwiftUI host lists it once
 * it connected: `features` are what it reported supported. */
const machine = (id: string, name: string, features: string[]): SpaceRow => ({
  id: `relay:${id}`,
  name,
  provider: "relay",
  spacesdVersion: "0.4.1",
  features,
  os: "macos",
  reachable: true,
});

const SPARE = machine("spare01", "Spare Mac", ["host_spaces", "files"]);
const DESK = machine("desk01", "Desk Mac", ["desktop_stream", "window_stream", "host_spaces", "files"]);

/** The demo host with two more machines listed, and every call it gets
 * recorded. */
function withMachines(calls: [string, unknown][], more: SpaceRow[] = [], host: Partial<HostStatus> | null = null) {
  const base = createDemoAdapter({ latencyMs: 0, stepMs: 2 });
  const adapter = Object.assign(Object.create(base) as DataAdapter, {
    call: (async (op: string, args: unknown) => {
      calls.push([op, args]);
      const result = await (base.call as (o: string, a: unknown) => Promise<unknown>).call(base, op, args);
      if (op === "spaces.list") return [...(result as SpaceRow[]), SPARE, DESK, ...more];
      if (op === "host.status") return host;
      if (op === "agents.runs") return [];
      return result;
    }) as DataAdapter["call"],
  });
  return adapter;
}

const asked = (calls: [string, unknown][], op: string) => calls.filter(([o]) => o === op).map(([, a]) => (a as { spaceId: string }).spaceId);

function mountAgents(core: CoreClient, calls: [string, unknown][], adapter = withMachines(calls)) {
  const got: { agents?: AgentsHook } = {};
  function Probe() {
    got.agents = useAgents();
    return null;
  }
  render(
    <BridgeProvider adapter={adapter} core={core}>
      <Probe />
    </BridgeProvider>,
  );
  return got;
}

describe.skipIf(!wasmBuilt)("a machine that does not share its desktop (wasm core)", () => {
  it("is not asked for agent runs, which start a process on it; one that shares is", async () => {
    const calls: [string, unknown][] = [];
    const got = mountAgents(await testCore(), calls);
    await waitFor(() => expect(got.agents?.data).toBeDefined());
    const runs = asked(calls, "agents.runs");
    expect(runs).toContain("relay:desk01");
    expect(runs).toContain("local:design-review");
    expect(runs).not.toContain("relay:spare01");
  });

  it("is not watched for usage and windows, which its desktop would have to answer", async () => {
    const calls: [string, unknown][] = [];
    const core = await testCore();
    const got: { spaces?: SpacesHook } = {};
    function Probe({ id }: { id: string | null }) {
      got.spaces = useSpaces();
      const space = got.spaces.data?.find((s) => s.id === id);
      useSpaceDetail(space, null);
      return null;
    }
    const ui = (id: string | null) => (
      <BridgeProvider adapter={withMachines(calls)} core={core}>
        <Probe id={id} />
      </BridgeProvider>
    );
    const view = render(ui(null));
    await waitFor(() => expect(got.spaces?.data?.some((s) => s.id === "relay:spare01")).toBe(true));
    for (const id of ["relay:spare01", "relay:desk01"]) view.rerender(ui(id));
    await waitFor(() => expect(asked(calls, "spaces.windows")).toContain("relay:desk01"));
    expect(asked(calls, "spaces.usage")).toContain("relay:desk01");
    expect([...asked(calls, "spaces.windows"), ...asked(calls, "spaces.usage")]).not.toContain("relay:spare01");
  });

  it("is asked as before when the core cannot say", async () => {
    const calls: [string, unknown][] = [];
    const got = mountAgents(noCore, calls);
    await waitFor(() => expect(got.agents?.data).toBeDefined());
    expect(asked(calls, "agents.runs")).toContain("relay:spare01");
  });
});

/** A machine added by its address. */
const direct = (address: string): SpaceRow => ({ ...DESK, id: `direct:${address}`, name: address, provider: "direct" });

describe("this machine, added to its own list", () => {
  it("is not asked for agent runs, whichever way it was added; other machines are", async () => {
    const calls: [string, unknown][] = [];
    const host = { configured: true, machineId: "own01", directUrl: "http://192.0.2.5:3211" };
    const more = [machine("own01", "This Mac", DESK.features), direct("192.0.2.5:3211"), direct("192.0.2.9:3211")];
    const got = mountAgents(noCore, calls, withMachines(calls, more, host));
    await waitFor(() => expect(got.agents?.data).toBeDefined());
    const runs = asked(calls, "agents.runs");
    expect(runs).toEqual(expect.arrayContaining(["relay:desk01", "direct:192.0.2.9:3211", "local:design-review"]));
    expect(runs).not.toContain("relay:own01");
    expect(runs).not.toContain("direct:192.0.2.5:3211");
  });

  it("is told by its id or address, never by a name or a port", () => {
    const host = { machineId: "own01", directUrl: "http://192.0.2.5:3211" };
    const is = (id: string) => isThisMachine({ id }, host);
    expect(is("relay:own01")).toBe(true);
    expect(is("direct:192.0.2.5:3211")).toBe(true);
    for (const other of ["relay:own01/dev", "relay:own012", "direct:own01", "direct:192.0.2.5:3212", "direct:127.0.0.1:3211", "local:dev"]) {
      expect(is(other), other).toBe(false);
    }
    expect(isThisMachine({ id: "direct:[2001:DB8::1]:80" }, { directUrl: "http://[2001:db8::1]:80" })).toBe(true);
    const at = (directUrl: string, address: string) => isThisMachine({ id: `direct:${address}` }, { directUrl });
    expect(at("https://192.0.2.5", "192.0.2.5:443")).toBe(true);
    expect(at("https://192.0.2.5", "192.0.2.5:80")).toBe(false);
    expect(at("http://192.0.2.5", "192.0.2.5:80")).toBe(true);
    expect(at("http://192.0.2.5", "192.0.2.5:443")).toBe(false);
    expect(at("https://192.0.2.5:3211/", "192.0.2.5:3211")).toBe(true);
    expect(at("ws://192.0.2.5:3211", "192.0.2.5:3211")).toBe(false);
    expect(at(" https://192.0.2.5", "192.0.2.5:443")).toBe(true);
    expect(at("https://[2001:db8::1]/", "[2001:db8::1]:443")).toBe(true);
    // An id without a port is never given the directUrl's: the core reads it as 3211.
    for (const url of ["http://studio.example", "https://studio.example", "http://studio.example:3211"]) {
      for (const address of ["studio.example", "studio.example:"]) expect(at(url, address), `${url} ${address}`).toBe(false);
    }
    for (const url of ["http://[2001:db8::1]", "https://[2001:db8::1]"]) {
      for (const address of ["[2001:db8::1]", "[2001:db8::1]:", "2001:db8::1"]) expect(at(url, address), `${url} ${address}`).toBe(false);
    }
    // The demo's added machines have a name for an address.
    expect(at("http://studio-local", "studio-local")).toBe(false);
    for (const more of ["/", "/extra", "\\extra", "?q", "#h", " "]) {
      expect(at("http://192.0.2.5:3211", `192.0.2.5:3211${more}`), more).toBe(false);
    }
    expect(at("http://192.0.2.5:3211", "user@192.0.2.5:3211")).toBe(false);
    for (const unknown of [null, {}, { machineId: "", directUrl: "nope" }]) {
      expect(isThisMachine({ id: "relay:" }, unknown)).toBe(false);
      expect(isThisMachine({ id: "direct:nope" }, unknown)).toBe(false);
    }
  });
});
