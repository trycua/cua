// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { App } from "../App";
import { MainWindow } from "../components/desktop/MainWindow";
import { createFallbackBridge } from "./bridge";
import { createFakeHostBridge } from "./host";
import type { TelemetryBridge } from "./telemetry";
import { fakeSpacesBridge } from "../test/fakeSpacesBridge";
import { checkForUpdateSilently } from "./updater";

const shell = vi.hoisted(() => {
  const handlers = new Map<string, Set<(event: { payload: unknown }) => void>>();
  return {
    handlers,
    check: vi.fn(),
    relaunch: vi.fn(async () => {}),
    listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
      const set = handlers.get(name) ?? new Set();
      handlers.set(name, set.add(handler));
      return () => void set.delete(handler);
    },
    emit: async (name: string, payload?: unknown) => {
      for (const handler of [...(handlers.get(name) ?? [])]) handler({ payload });
    },
  };
});
vi.mock("@tauri-apps/plugin-updater", () => ({ check: shell.check }));
vi.mock("@tauri-apps/plugin-process", () => ({ relaunch: shell.relaunch }));
vi.mock("@tauri-apps/api/event", () => ({ listen: shell.listen, emit: shell.emit }));

function fakeUpdate() {
  return { version: "9.9.9", download: vi.fn(async () => {}), install: vi.fn(async () => {}) };
}

function recorder() {
  const actions: string[] = [];
  const telemetry = {
    recordSignals: (signals: { action?: string }[]) => signals.forEach((s) => actions.push(s.action ?? "")),
  } as unknown as TelemetryBridge;
  return { actions, telemetry };
}

function renderMain() {
  const host = createFakeHostBridge({ onboarding: { completed: true, mode: "client" } });
  render(<MainWindow bridge={fakeSpacesBridge()} host={host} now={() => 1_000} />);
}

beforeEach(() => {
  shell.handlers.clear();
  shell.check.mockReset();
  shell.relaunch.mockClear();
});

describe("the updater", () => {
  it("downloads in the background, then waits for the user to restart", async () => {
    const update = fakeUpdate();
    shell.check.mockResolvedValue(update);
    const { actions, telemetry } = recorder();
    renderMain();
    await act(() => checkForUpdateSilently(telemetry));
    expect(update.download).toHaveBeenCalledTimes(1);
    expect(await screen.findByText(/Cua Spaces 9\.9\.9 is ready/)).toBeInTheDocument();
    expect(update.install).not.toHaveBeenCalled();
    expect(shell.relaunch).not.toHaveBeenCalled();
    expect(actions).toEqual(["checked", "found"]);

    const restart = screen.getByRole("button", { name: "Restart to update" });
    fireEvent.click(restart);
    fireEvent.click(restart);
    await waitFor(() => expect(shell.relaunch).toHaveBeenCalledTimes(1));
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(update.install.mock.invocationCallOrder[0]!).toBeLessThan(shell.relaunch.mock.invocationCallOrder[0]!);
    expect(actions).toEqual(["checked", "found", "installed"]);
  });

  it("a window opened after the download still hears of it, and can put it off", async () => {
    const update = fakeUpdate();
    shell.check.mockResolvedValue(update);
    await checkForUpdateSilently(recorder().telemetry);
    renderMain();
    await screen.findByText(/Cua Spaces 9\.9\.9 is ready/);
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByText(/9\.9\.9/)).toBeNull();
    expect(update.install).not.toHaveBeenCalled();
  });

  it("the notch offers the restart too", async () => {
    const update = fakeUpdate();
    shell.check.mockResolvedValue(update);
    await checkForUpdateSilently(recorder().telemetry);
    render(<App bridge={createFallbackBridge("notched")} />);
    fireEvent.click(await screen.findByRole("button", { name: /\d+ Space/ }));
    const restart = await screen.findByRole("button", { name: "Restart to update" });
    expect(update.install).not.toHaveBeenCalled();
    fireEvent.click(restart);
    await waitFor(() => expect(shell.relaunch).toHaveBeenCalledTimes(1));
  });

  it("a failed install says so, keeps the app running and can be tried again", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const update = fakeUpdate();
    update.install.mockRejectedValueOnce(new Error("no space left"));
    shell.check.mockResolvedValue(update);
    const { actions, telemetry } = recorder();
    renderMain();
    await act(() => checkForUpdateSilently(telemetry));
    fireEvent.click(await screen.findByRole("button", { name: "Restart to update" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Cua Spaces 9.9.9 could not be installed.");
    expect(shell.relaunch).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Restart to update" }));
    await waitFor(() => expect(shell.relaunch).toHaveBeenCalledTimes(1));
    expect(actions).toEqual(["checked", "found", "failed", "installed"]);
    vi.restoreAllMocks();
  });

  it("offers nothing without an update, or when the download failed", async () => {
    renderMain();
    const none = recorder();
    shell.check.mockResolvedValue(null);
    await act(() => checkForUpdateSilently(none.telemetry));
    expect(none.actions).toEqual(["checked", "not_found"]);
    const failed = recorder();
    const update = fakeUpdate();
    update.download.mockRejectedValue(new Error("offline"));
    shell.check.mockResolvedValue(update);
    await act(() => checkForUpdateSilently(failed.telemetry));
    expect(failed.actions).toEqual(["checked", "found", "failed"]);
    expect(screen.queryByRole("button", { name: "Restart to update" })).toBeNull();
  });
});
