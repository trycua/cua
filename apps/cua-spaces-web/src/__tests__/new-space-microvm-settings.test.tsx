// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// New Space's Kind row has no line under it: a MicroVM this computer can't
// run is greyed out with no words there. Why it can't is told in Settings,
// Advanced, on the MicroVMs row (`runtimes::section`), from the same
// runtime doctor the tile follows.

import { cleanup, fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { wasmBuilt } from "@/bridge/__tests__/testCore";
import { resetNewSpaceSession } from "@/bridge/new-space";
import { mountApp, stubBrowserApis } from "./app-harness";

beforeEach(resetNewSpaceSession);
afterEach(cleanup);
stubBrowserApis();

describe.skipIf(!wasmBuilt)("MicroVM: greyed out in New Space, explained in Settings", () => {
  it("New Space greys MicroVM out with no line under Kind and no reason", { timeout: 20_000 }, async () => {
    await mountApp("/spaces", { failsCreates: false, listsGhost: false });
    fireEvent.click(await screen.findByRole("button", { name: /New Space/ }));
    const dialog = await waitFor(
      () => {
        const d = document.querySelector<HTMLElement>("[data-new-space]");
        expect(d).not.toBeNull();
        return d!;
      },
      { timeout: 4000 },
    );
    fireEvent.click(await waitFor(() => dialog.querySelector<HTMLElement>("[data-advanced-toggle]")!));
    const tile = await waitFor(() => {
      const t = dialog.querySelector<HTMLButtonElement>("[data-tile='kind:microvm']");
      expect(t).not.toBeNull();
      return t!;
    });
    expect(tile.disabled).toBe(true);
    expect(tile.title).toBe("");
    expect(dialog.querySelector("[data-kind-help]")).toBeNull();
    expect(dialog.textContent).not.toMatch(/MicroVM needs|Needs macOS 26/);
  });
});
