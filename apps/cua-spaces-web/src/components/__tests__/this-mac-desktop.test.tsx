// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const state = {
  flip: vi.fn(),
  run: vi.fn(async () => {}),
  busy: false,
  error: null as { message: string } | null,
};

vi.mock("@/bridge", () => ({
  useSession: () => ({ data: { identity: "ada@example.com" } }),
  useThisMachine: () => ({ run: state.run, busy: state.busy, error: state.error }),
}));

vi.mock("@/components/desktop-switch", () => ({
  useDesktopSwitch: () => ({
    toggle: {
      id: "desktop",
      label: "Let other computers control this desktop",
      help: "",
      on: true,
      editable: true,
      enabled: true,
      actions: ["hide-desktop"],
      setup: null,
    },
    busy: false,
    flip: state.flip,
  }),
}));

import { DesktopStage } from "@/components/space-detail/this-mac-desktop";

afterEach(() => {
  cleanup();
  state.flip.mockReset();
  state.run.mockReset();
  state.busy = false;
  state.error = null;
});

describe("DesktopStage", () => {
  it("shows Restart service instead of Share this desktop when the host service is stopped", () => {
    render(<DesktopStage shared={false} serviceStopped />);
    expect(document.querySelector('[data-this-mac-desktop="stopped"]')).not.toBeNull();
    expect(screen.getByText("Host service stopped")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Share this desktop" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Restart service" }));
    expect(state.run).toHaveBeenCalledWith("resume-sharing");
    expect(state.flip).not.toHaveBeenCalled();
  });

  it("shows inline error text when restarting the host service failed", () => {
    state.error = { message: "service did not stay running" };
    render(<DesktopStage shared={false} serviceStopped />);
    expect(screen.getByText("service did not stay running")).toBeTruthy();
  });

  it("keeps the desktop toggle prompt when the service is running and desktop sharing is off", () => {
    render(<DesktopStage shared={false} />);
    expect(document.querySelector('[data-this-mac-desktop="off"]')).not.toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Share this desktop" }));
    expect(state.flip).toHaveBeenCalledTimes(1);
    expect(state.run).not.toHaveBeenCalled();
  });
});
