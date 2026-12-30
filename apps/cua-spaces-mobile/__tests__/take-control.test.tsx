// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, render, waitFor } from "@testing-library/react-native";
import * as LocalAuthentication from "expo-local-authentication";

import { useLock, VIEWER_FRESH_MS } from "../src/auth/lock";
import { createDemoBackend } from "../src/data/demo/backend";
import type { Backend } from "../src/data/types";
import { Workspace } from "../src/features/Workspace";
import { BackendProvider } from "../src/state/backend";
import { usePrefs } from "../src/state/prefs";
import { ThemeProvider } from "../src/theme/theme";
import { installFixtureCore, uninstallCore } from "./helpers/core";

// The tablet layout, with the panes around the desktop left out: this is about who may take it.
const mockPane: { controlled: boolean; onToggleControl(on: boolean): Promise<void> | void } = { controlled: false, onToggleControl() {} };
jest.mock("expo-router", () => ({ useRouter: () => ({ push: jest.fn() }) }));
jest.mock("../src/layout/layout", () => ({ useLayout: () => "triple" }));
jest.mock("../src/features/home/HomeScreen", () => ({ HomeScreen: () => null }));
jest.mock("../src/features/thread/ThreadScreen", () => ({ ThreadScreen: () => null }));
jest.mock("../src/features/stream/StreamView", () => ({ StreamView: (p: typeof mockPane) => (Object.assign(mockPane, p), null) }));

beforeAll(installFixtureCore);
afterAll(uninstallCore);

const authenticate = LocalAuthentication.authenticateAsync as jest.Mock;
beforeEach(() => {
  authenticate.mockReset().mockResolvedValue({ success: true });
  usePrefs.setState({ requireUnlock: true });
  useLock.setState({ unlockedAt: Date.now(), leftAt: null });
});

const tablet = async (takeControl: jest.Mock = jest.fn(async () => {})) => {
  const demo = createDemoBackend();
  const backend = { ...demo, capabilities: { ...demo.capabilities, sample: false }, takeControl } as Backend;
  const ui = (selected: string) => (
    <ThemeProvider force="light">
      <BackendProvider backend={backend}>
        <Workspace selected={selected} onSelect={() => {}} />
      </BackendProvider>
    </ThemeProvider>
  );
  const r = await render(ui("space-a"));
  return { takeControl, select: (id: string) => r.rerender(ui(id)) };
};
const press = (on: boolean) => act(async () => void (await mockPane.onToggleControl(on)));

describe("taking control of a desktop beside its thread (iPad)", () => {
  it("asks for an unlock when the last one is older than five minutes, and stays off when it is refused", async () => {
    const { takeControl } = await tablet();
    useLock.setState({ unlockedAt: Date.now() - VIEWER_FRESH_MS - 1_000 });
    authenticate.mockResolvedValue({ success: false });
    await press(true);
    expect(authenticate).toHaveBeenCalledTimes(1);
    expect(takeControl).not.toHaveBeenCalled();
    expect(mockPane.controlled).toBe(false);
  });

  it("is of that one Space: the next one selected is not under control", async () => {
    const { takeControl, select } = await tablet();
    await press(true);
    expect(mockPane.controlled).toBe(true);
    await select("space-b");
    await waitFor(() => expect(mockPane.controlled).toBe(false));
    expect(takeControl.mock.calls).toEqual([["space-a", true]]);
    await select("space-a");
    expect(mockPane.controlled).toBe(false);
  });

  it("a late failure does not undo a newer press", async () => {
    let fail!: (e: Error) => void;
    const answers = [new Promise<void>((_, no) => (fail = no)), Promise.resolve(), Promise.resolve()];
    const { takeControl } = await tablet(jest.fn(() => answers.shift()));
    await act(async () => void mockPane.onToggleControl(true));
    await press(false);
    await press(true);
    await act(async () => fail(new Error("no")));
    expect(takeControl).toHaveBeenCalledTimes(3);
    expect(mockPane.controlled).toBe(true);
  });
});
