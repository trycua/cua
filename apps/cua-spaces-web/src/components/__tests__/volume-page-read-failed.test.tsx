// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The Volume page when who has access could not be read: it says so and
// offers to read again, and never says that nobody has access.

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { BridgeProvider } from "@/bridge";
import type { DataAdapter } from "@/bridge/adapter";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import type { VolumeOverview } from "@/bridge/contracts/volume";
import { unavailableCore } from "@/bridge/core";
import { tauriVolumeOps } from "@/bridge/ops/volume";
import { Route } from "@/routes/volume/index";

afterEach(cleanup);

const grant = { id: "g1", principal: "agent:writer", prefix: "public/", mode: "rw" };
const request = { id: "q1", principal: "agent:ada", prefix: "public/", mode: "r", reason: "read" };
const read: VolumeOverview = { os: "linux", home: null, requests: [], grants: [], mount: null, sync: null };
const q = (sel: string) => document.querySelector(sel);

/** The page over a host whose first overview is `first` and every later one `then`. */
async function open(first: () => Promise<VolumeOverview>, then: VolumeOverview) {
  let reads = 0;
  const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  const adapter = Object.assign(Object.create(demo) as DataAdapter, {
    call: ((op: string, args: never) =>
      op === "volume.overview" ? (++reads === 1 ? first() : Promise.resolve(then)) : demo.call(op as never, args)) as DataAdapter["call"],
  });
  const VolumePage = Route.options.component!;
  // The route component is loaded on demand: wait for it.
  await act(async () => {
    render(
      <BridgeProvider adapter={adapter} core={unavailableCore("test: no core")}>
        <VolumePage />
      </BridgeProvider>,
    );
  });
}

describe("the Volume page", () => {
  it("does not say agents have only their own folders when the grants could not be read", async () => {
    await open(async () => ({ ...read, grantsError: "cua: connection refused" }), { ...read, grants: [grant] });
    await waitFor(() => expect(q('[data-drive-section="grants"]')).toBeTruthy());
    expect(q("[data-drive-grants-empty]")).toBeNull();
    expect(q('[data-drive-section="grants"] [role="alert"]')?.textContent).toContain("Couldn't load who has access.Connection refused");

    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(q('[data-drive-line="g1"]')).toBeTruthy());
    expect(q("[data-drive-list-error]")).toBeNull();
  });

  it("does not hide that the access requests could not be read", async () => {
    await open(async () => ({ ...read, requestsError: "timed out" }), { ...read, requests: [request] });
    await waitFor(() => expect(q('[data-drive-section="requests"] [role="alert"]')).toBeTruthy());
    // The grants were read: there are none.
    expect(q("[data-drive-grants-empty]")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(q('[data-drive-line="q1"]')).toBeTruthy());
    expect(q("[data-drive-list-error]")).toBeNull();
  });

  it("says why instead of staying blank when nothing could be read", async () => {
    await open(() => Promise.reject(new Error("Cua Volume needs the cua daemon")), { ...read, grants: [grant] });
    await waitFor(() => expect(q("[data-drive-read-error]")).toBeTruthy());
    expect(q("[data-drive-read-error]")!.textContent).toContain("Cua Volume needs the cua daemon");

    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(q('[data-drive-line="g1"]')).toBeTruthy());
    expect(q("[data-drive-read-error]")).toBeNull();
    expect(q("[data-drive-error]")).toBeNull();
  });

  it("says agents have only their own folders once the grants were read and there are none", async () => {
    await open(async () => read, read);
    await waitFor(() => expect(q("[data-drive-grants-empty]")).toBeTruthy());
    expect(q("[data-drive-list-error]")).toBeNull();
  });
});

describe("the Tauri host's volume.overview", () => {
  const overview = (refused: string[]) => {
    const invoke = <T,>(cmd: string, args?: Record<string, unknown>) => {
      const tool = String(args?.tool);
      if (cmd === "agents_tool" && refused.includes(tool)) return Promise.reject(`${tool} timed out`);
      return Promise.resolve((tool === "volume_grants" ? { grants: [grant] } : tool === "volume_requests" ? { requests: [request] } : null) as T);
    };
    return tauriVolumeOps(invoke, {} as never)["volume.overview"]({});
  };

  it("says why the grants or the requests could not be read", async () => {
    expect(await overview(["volume_grants"])).toMatchObject({ grants: [], grantsError: "volume_grants timed out", requests: [request] });
    expect(await overview(["volume_requests"])).toMatchObject({ requests: [], requestsError: "volume_requests timed out", grants: [grant] });
    const both = await overview([]);
    expect(both).toMatchObject({ requests: [request], grants: [grant] });
    expect([both.requestsError, both.grantsError]).toEqual([undefined, undefined]);
  });
});
