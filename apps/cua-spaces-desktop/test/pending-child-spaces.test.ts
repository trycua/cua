// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Child Spaces, their budgets and kept services through the backend the app
// runs with: the bridge only ever sees `PendingSpacesBackend`, which hands
// each call to the live one once the launch made it.
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { BridgeContext } from "../src/bridge/context";
import type { Handlers } from "../src/bridge/host";
import { spacesMethods } from "../src/bridge/spaces";
import type { LiveSpacesBackend, SpacesBackend } from "../src/model/backend";
import { LiveGate, PendingSpacesBackend, type LiveServices } from "../src/model/pending";

const TREE = [{ id: "local:aurora", parent: null, depth: 0, children: true, home: null }];
const BUDGET = { root: "local:aurora", maxSpaces: 2, usdPerHour: 1 };
const SERVICES = [{ name: "web", command: "serve", state: "running", restarts: 0, lastEnd: "", probeError: "" }];

const live = () => ({
  spaceTree: vi.fn(async () => TREE),
  setChildren: vi.fn(async () => {}),
  treeBudget: vi.fn(async () => BUDGET),
  setTreeBudget: vi.fn(async () => BUDGET),
  services: vi.fn(async () => SERVICES),
  controlService: vi.fn(async () => {}),
});

const servicesWith = (backend: unknown): LiveServices => ({
  backend: backend as SpacesBackend | null,
  live: backend as LiveSpacesBackend | null,
  cua: null,
  account: null,
  host: null,
  agentSetup: null,
  devices: null,
  startError: null,
  daemonError: null,
});

describe("child Spaces, budgets and services in the running app", () => {
  let gate: LiveGate<LiveServices>;
  let backend: PendingSpacesBackend;
  let bridge: Handlers;
  const call = async (method: string, args: Record<string, unknown> = {}) => bridge[method]!(args, {});

  beforeEach(() => {
    gate = new LiveGate<LiveServices>();
    backend = new PendingSpacesBackend(gate);
    bridge = spacesMethods({ model: { backend, native: {} } } as unknown as BridgeContext);
  });

  it("reads the tree and the services the live backend has", async () => {
    gate.resolve(servicesWith(live()));
    expect(await call("spaces.tree")).toEqual(TREE);
    expect(await call("services.list", { spaceId: "local:aurora" })).toEqual(SERVICES);
  });

  it("saves a budget, which limits what the Spaces under it may spend", async () => {
    const b = live();
    gate.resolve(servicesWith(b));
    expect(await call("budget.get", { spaceId: "local:aurora" })).toEqual(BUDGET);
    await call("budget.set", { spaceId: "local:aurora", limits: { maxSpaces: 2, usdPerHour: 1 } });
    expect(b.setTreeBudget).toHaveBeenCalledWith("local:aurora", { maxSpaces: 2, maxVcpus: null, maxMemoryMb: null, usdPerHour: 1, usdTotal: null });
  });

  it("stops a Space making child Spaces, and stops a service", async () => {
    const b = live();
    gate.resolve(servicesWith(b));
    await call("children.set", { spaceId: "local:aurora", enabled: false });
    expect(b.setChildren).toHaveBeenCalledWith("local:aurora", false);
    await call("services.control", { spaceId: "local:aurora", name: "web", action: "stop" });
    expect(b.controlService).toHaveBeenCalledWith("local:aurora", "web", "stop");
  });

  it("waits for the launch, and goes to the new backend after a reconnect", async () => {
    const waiting = call("services.list", { spaceId: "local:aurora" });
    gate.resolve(servicesWith(live()));
    expect(await waiting).toEqual(SERVICES);
    const next = live();
    backend.replace(next as unknown as SpacesBackend);
    await call("children.set", { spaceId: "local:aurora", enabled: false });
    expect(next.setChildren).toHaveBeenCalledWith("local:aurora", false);
  });

  it("says why when Cua did not start, never that no service runs", async () => {
    gate.resolve(servicesWith(null));
    await expect(call("services.list", { spaceId: "local:aurora" })).rejects.toThrow("did not start");
    await expect(call("budget.set", { spaceId: "local:aurora", limits: {} })).rejects.toThrow("did not start");
  });
});
