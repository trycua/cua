// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// A link the host could not open says so, wherever it is.

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

const openExternal = vi.hoisted(() => vi.fn((_url: string): Promise<void> => Promise.reject(new Error("no browser"))));
vi.mock("@/bridge", async (original) => ({
  ...(await original<object>()),
  useSession: () => ({ openExternal }),
  useBridge: () => ({ core: { tryCall: () => null } }),
}));

import type { DriveCard, SettingsRow } from "@/bridge";
import { CoreSettingsRow } from "@/components/settings/core-section";
import { NoticesDialog } from "@/components/settings/notices-dialog";
import { ToastProvider, toastManager } from "@/components/ui/toast";
import { DriveCardView } from "@/components/volume/drive-card";

afterEach(() => {
  act(() => toastManager.close());
  cleanup();
  vi.unstubAllGlobals();
  delete document.documentElement.dataset.host;
  openExternal.mockClear();
});

async function says(page: ReactNode, link: string) {
  render(<ToastProvider>{page}</ToastProvider>);
  fireEvent.click(await screen.findByText(link));
  expect(openExternal).toHaveBeenCalledTimes(1);
  expect(await screen.findByText("Couldn't open the page")).toBeTruthy();
  expect(screen.getByText("no browser")).toBeTruthy();
}

const note = { id: "n", kind: "note", label: "About this", linkLabel: "Learn more", linkUrl: "https://cua.ai/docs" };
const card = { storageRows: [], storageOptions: [], label: "Mount", imageLabel: "Files", enabled: true, checked: true };

describe("a link the host could not open", () => {
  it("in the acknowledgements", async () => {
    document.documentElement.dataset.host = "macos";
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("[the project](https://example.com/project)", { status: 200 })),
    );
    await says(<NoticesDialog open onOpenChange={() => {}} />, "the project");
  });

  it("in a settings note", () => says(<CoreSettingsRow row={note as unknown as SettingsRow} />, "Learn more"));

  it("in the volume's storage rows", () =>
    says(<DriveCardView card={{ ...card, storageRows: [note] } as unknown as DriveCard} act={{} as never} fixedMs="still" />, "Learn more"));

  it("in the volume's system settings button", () =>
    says(
      <DriveCardView
        card={{ ...card, settingsUrl: "x-apple.systempreferences:", settingsLabel: "Open System Settings" } as unknown as DriveCard}
        act={{} as never}
        fixedMs="still"
      />,
      "Open System Settings",
    ));
});
