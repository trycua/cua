// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { fireEvent, render, screen } from "@testing-library/react-native";

import StreamRoute from "../app/stream/[id]";
import { createDemoBackend } from "../src/data/demo/backend";
import { BackendProvider } from "../src/state/backend";
import { ThemeProvider } from "../src/theme/theme";
import { installFixtureCore, uninstallCore } from "./helpers/core";

const mockRouter = { canGoBack: jest.fn(), back: jest.fn(), replace: jest.fn(), push: jest.fn() };
jest.mock("expo-router", () => ({ useRouter: () => mockRouter, useLocalSearchParams: () => ({ id: "relay:sample-checkout-api" }) }));
jest.mock("../src/features/auth/Gated", () => ({ Gated: ({ children }: { children: unknown }) => children }));
jest.mock("react-native-gesture-handler", () => ({
  ...jest.requireActual("react-native-gesture-handler"),
  GestureDetector: ({ children }: { children: unknown }) => children,
}));

beforeAll(installFixtureCore);
afterAll(uninstallCore);
beforeEach(() => jest.clearAllMocks());

const close = async () => {
  await render(
    <ThemeProvider force="light">
      <BackendProvider backend={createDemoBackend()}>
        <StreamRoute />
      </BackendProvider>
    </ThemeProvider>,
  );
  await fireEvent.press(await screen.findByLabelText("Close the live desktop"));
};

describe("closing a live desktop", () => {
  it("goes home when a link opened it, with no screen behind it", async () => {
    mockRouter.canGoBack.mockReturnValue(false);
    await close();
    expect(mockRouter.replace).toHaveBeenCalledWith("/");
    expect(mockRouter.back).not.toHaveBeenCalled();
  });

  it("goes back to the screen it was opened from", async () => {
    mockRouter.canGoBack.mockReturnValue(true);
    await close();
    expect(mockRouter.back).toHaveBeenCalledTimes(1);
    expect(mockRouter.replace).not.toHaveBeenCalled();
  });
});
