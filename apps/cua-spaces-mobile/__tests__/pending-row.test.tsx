// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { fireEvent, render, screen } from "@testing-library/react-native";

import type { OutboxRow } from "../src/core/phone";
import { PendingRow } from "../src/features/thread/bubbles";
import { ThemeProvider } from "../src/theme/theme";

jest.mock("expo-router", () => ({ useRouter: () => ({ push: jest.fn() }) }));

const row: OutboxRow = {
  id: "m1",
  space: "relay:a",
  kind: "message",
  text: "ship it",
  state: "failed",
  label: "Not sent",
  canRetry: true,
  canDiscard: true,
  retryLabel: "Retry",
  discardLabel: "Delete",
  mode: "send",
};

type Node = { props: Record<string, unknown>; children: (Node | string)[] | null };
/** The labels a screen reader can stop on: what is inside an accessible element is part of it, not a stop of its own. */
function stops(n: Node | string | null): string[] {
  if (!n || typeof n === "string") return [];
  if (n.props.accessible === true) return [String(n.props.accessibilityLabel)];
  return (n.children ?? []).flatMap(stops);
}

describe("a message that was not sent", () => {
  it("lets a screen reader reach Retry and Delete beside the message", async () => {
    const onRetry = jest.fn();
    await render(
      <ThemeProvider force="light">
        <PendingRow row={row} onRetry={onRetry} onDiscard={() => {}} />
      </ThemeProvider>,
    );
    expect(stops(screen.toJSON() as unknown as Node)).toEqual(["ship it. Not sent", "Retry sending", "Delete this message"]);
    await fireEvent.press(screen.getByLabelText("Retry sending"));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });
});
