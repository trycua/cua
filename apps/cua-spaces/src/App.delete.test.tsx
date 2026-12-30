// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { App } from "./App";
import type { SpaceRow } from "./model/spaces";
import { createFallbackBridge } from "./native/bridge";
import type { SpacesBridge } from "./native/spacesBridge";
import { fakeSpacesBridge } from "./test/fakeSpacesBridge";

const row = (over: Partial<SpaceRow>): SpaceRow => ({
  id: "local:dev-box",
  name: "dev-box",
  provider: "local",
  spacesdVersion: "0.4.0",
  features: [],
  os: "linux",
  reachable: true,
  ...over,
});
const cloudRow = (cloudDelete: string) =>
  row({
    id: "relay:cloud-0000000000000a01",
    name: "research-box",
    provider: "relay",
    cloud: "aws",
    cloudPlace: "AWS us-west-2",
    cloudDelete,
  });

beforeEach(() => window.localStorage.clear());

async function openSwitcher(rows: SpaceRow[], overrides: Partial<SpacesBridge> = {}) {
  const deleteSpace = vi.fn(async (_id: string) => "Deleted");
  const removeSpace = vi.fn(async (_id: string) => {});
  const openSpaceWindow = vi.fn(async () => {});
  const spacesBridge = fakeSpacesBridge({
    isNative: true,
    listSpaces: async () => rows,
    screenshot: async () => "data:image/png;base64,AAAA",
    deleteSpace,
    removeSpace,
    openSpaceWindow,
    ...overrides,
  });
  render(<App bridge={createFallbackBridge("notched")} spacesBridge={spacesBridge} />);
  await act(async () => {});
  fireEvent.click(screen.getByRole("button", { name: /\d+ Space/ }));
  const trash = await screen.findByRole("button", { name: `Delete ${rows[0]!.name}` });
  return { trash, deleteSpace, removeSpace, openSpaceWindow };
}

describe("Enter on a tile", () => {
  it("opens the Space's desktop window, as a click does", async () => {
    const { openSpaceWindow } = await openSwitcher([cloudRow("{}")]);
    fireEvent.click(screen.getByRole("option", { name: /^research-box/ }));
    expect(openSpaceWindow).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(screen.getByRole("searchbox"), { key: "Enter", code: "Enter" });
    expect(openSpaceWindow).toHaveBeenCalledTimes(2);
  });
});

describe("Enter in the search field", () => {
  it("opens the Space that is shown, not the first of the full list", async () => {
    const { openSpaceWindow } = await openSwitcher([
      cloudRow("{}"),
      { ...cloudRow("{}"), id: "relay:other", name: "zebra" },
    ]);
    for (const [query, id] of [
      ["zeb", "relay:other"],
      ["research", "relay:cloud-0000000000000a01"],
    ]) {
      const box = screen.getByRole("searchbox");
      fireEvent.change(box, { target: { value: query } });
      fireEvent.keyDown(box, { key: "Enter", code: "Enter" });
      expect(openSpaceWindow).toHaveBeenLastCalledWith(expect.objectContaining({ id }));
    }
    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "nothing like it" } });
    fireEvent.keyDown(screen.getByRole("searchbox"), { key: "Enter", code: "Enter" });
    expect(openSpaceWindow).toHaveBeenCalledTimes(2);
  });
});

describe("the notch's trash button", () => {
  it("asks the core's question first; Keep, Escape and a click outside delete nothing", async () => {
    const { trash, deleteSpace, openSpaceWindow } = await openSwitcher([row({})]);
    fireEvent.click(trash);
    const ask = screen.getByRole("alertdialog", { name: "Delete dev-box?" });
    expect(ask).toHaveTextContent("Everything inside it, including its files, is deleted and can't be recovered.");
    const keep = within(ask).getByRole("button", { name: "Keep" });
    // Enter lands on the safe answer, and never on the tile behind.
    expect(keep).toHaveFocus();
    fireEvent.keyDown(document.body, { key: "Enter" });
    expect(openSpaceWindow).not.toHaveBeenCalled();
    // A press inside the question does not fold the notch away.
    fireEvent.mouseDown(ask);
    fireEvent.click(keep);
    expect(screen.queryByRole("alertdialog")).toBeNull();

    fireEvent.click(trash);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("alertdialog")).toBeNull();
    // Escape closed the question, not the notch.
    expect(screen.getByRole("searchbox")).toBeInTheDocument();

    fireEvent.click(trash);
    fireEvent.click(screen.getByRole("alertdialog").parentElement!);
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(deleteSpace).not.toHaveBeenCalled();
  });

  it("deletes once confirmed, and only once", async () => {
    const { trash, deleteSpace } = await openSwitcher([row({})], {});
    fireEvent.click(trash);
    fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete Space" }));
    await waitFor(() => expect(deleteSpace).toHaveBeenCalledWith("local:dev-box"));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(deleteSpace).toHaveBeenCalledTimes(1);
  });

  it("offers Remove from List for a Space in your cloud", async () => {
    const { trash, deleteSpace, removeSpace } = await openSwitcher([cloudRow("here")]);
    fireEvent.click(trash);
    const ask = screen.getByRole("alertdialog", { name: "Delete research-box?" });
    expect(ask).toHaveTextContent("everything Cua created for it in AWS us-west-2");
    expect(within(ask).getByRole("button", { name: "Delete Permanently" })).toBeEnabled();
    fireEvent.click(within(ask).getByRole("button", { name: "Remove from List" }));
    await waitFor(() => expect(removeSpace).toHaveBeenCalledWith("relay:cloud-0000000000000a01"));
    expect(deleteSpace).not.toHaveBeenCalled();
  });

  it("cannot delete a cloud Space another machine created, and says why", async () => {
    const { trash } = await openSwitcher([cloudRow("elsewhere")]);
    fireEvent.click(trash);
    const ask = screen.getByRole("alertdialog");
    expect(within(ask).getByRole("button", { name: "Delete Permanently" })).toBeDisabled();
    expect(ask).toHaveTextContent("Created on another machine: delete it there, or remove it from this list.");
  });

  it("says why a delete failed until dismissed", async () => {
    const deleteSpace = vi.fn(async () => {
      throw new Error("the disk is busy");
    });
    const { trash } = await openSwitcher([row({})], { deleteSpace });
    fireEvent.click(trash);
    fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete Space" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/Could not delete dev-box: the disk is busy/i);
    fireEvent.click(within(alert).getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("alert")).toBeNull();
    // The Space is still there to try again.
    expect(screen.getByRole("button", { name: "Delete dev-box" })).toBeInTheDocument();
  });
});
