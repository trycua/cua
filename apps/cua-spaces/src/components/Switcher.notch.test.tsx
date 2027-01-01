// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { Space } from "../model/types";
import type { SpacesListBridge } from "../native/spacesList";
import { Switcher } from "./Switcher";

const spaces: Space[] = [
  {
    id: "this-mac",
    name: "This computer",
    os: "macos",
    status: "local",
    detail: "Local",
    lastUsedAt: 2,
    scene: "blank",
  },
  {
    id: "direct:aurora",
    name: "Aurora",
    os: "linux",
    status: "running",
    detail: "Agent testing",
    lastUsedAt: 1,
    scene: "blank",
  },
];

function fakeSpacesList(): SpacesListBridge {
  return {
    isNative: true,
    open: vi.fn(async () => {}),
    config: async () => ({ spaces: [] }),
    close: async () => {},
    openNewSpace: vi.fn(async () => {}),
    openSettings: vi.fn(async () => {}),
  };
}

function renderSwitcher() {
  const spacesList = fakeSpacesList();
  const onSelect = vi.fn();
  const onNew = vi.fn();
  render(
    <Switcher
      spaces={spaces}
      selectedId="direct:aurora"
      focusIndex={0}
      notice={null}
      onFocus={() => {}}
      onSelect={onSelect}
      onNew={onNew}
      onCollapse={() => {}}
      spacesList={spacesList}
    />,
  );
  return { spacesList, onSelect, onNew };
}

// The notch panel holds only the Space tiles; lists, settings and creation are
// windows the shell opens.
describe("Switcher (the notch panel)", () => {
  it("a Space tile switches to that Space; nothing drills in inside the notch", () => {
    const { onSelect } = renderSwitcher();
    fireEvent.click(screen.getByRole("option", { name: /Aurora/ }));
    expect(onSelect).toHaveBeenCalledWith("direct:aurora");
    expect(screen.queryByRole("button", { name: "Back to Spaces" })).toBeNull();
    expect(screen.getByRole("searchbox")).toBeInTheDocument();
  });

  it("controls have tooltips, and the whole search row focuses the field", () => {
    renderSwitcher();
    const tile = screen.getByRole("option", { name: /Aurora/ });
    expect(tile).toHaveAttribute("title", tile.getAttribute("aria-label"));
    expect(screen.getByRole("button", { name: "List view" })).toHaveAttribute("title");
    expect(screen.getByRole("button", { name: "Settings" })).toHaveAttribute("title", "Settings");
    // The search row is a <label>: a click anywhere in it (the glyph, the
    // padding) lands on the field.
    const row = screen.getByRole("searchbox").closest("label");
    expect(row).toHaveAttribute("title", "Search Spaces");
  });

  it("This machine opens its page in the main window", () => {
    const { spacesList, onSelect } = renderSwitcher();
    fireEvent.click(screen.getByRole("option", { name: /This computer/ }));
    expect(onSelect).not.toHaveBeenCalled();
    expect(spacesList.open).toHaveBeenCalledWith(expect.objectContaining({ selectedId: "this-mac" }));
  });

  it("the list button opens the main window on the current Space", () => {
    const { spacesList } = renderSwitcher();
    fireEvent.click(screen.getByRole("button", { name: "List view" }));
    expect(spacesList.open).toHaveBeenCalledWith(expect.objectContaining({ selectedId: "direct:aurora" }));
  });

  it("the gear opens Settings in the main window, not a panel in the notch", () => {
    const { spacesList } = renderSwitcher();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    expect(spacesList.openSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog", { name: "Settings" })).toBeNull();
  });

  describe("with a search typed", () => {
    const search = (query: string) => {
      const outside = vi.fn();
      window.addEventListener("keydown", outside);
      const view = renderSwitcher();
      const box = screen.getByRole("searchbox");
      fireEvent.change(box, { target: { value: query } });
      const press = (key: string, init = {}) => fireEvent.keyDown(box, { key, ...init });
      const done = () => window.removeEventListener("keydown", outside);
      return { ...view, press, outside, done };
    };

    it("Enter opens the first Space shown, not the focused one of the full list", () => {
      const { onSelect, spacesList, press, outside, done } = search("aur");
      press("Enter", { isComposing: true }); // picks a word in an input method
      expect(onSelect).not.toHaveBeenCalled();
      press("Enter");
      expect(onSelect.mock.calls).toEqual([["direct:aurora"]]);
      expect(spacesList.open).not.toHaveBeenCalled();
      // The portal's own handler would open the focused Space of the full list.
      expect(outside).not.toHaveBeenCalled();
      done();
    });

    it("Enter on this machine opens its page, as a click does", () => {
      const { onSelect, spacesList, press, done } = search("this comp");
      press("Enter");
      expect(onSelect).not.toHaveBeenCalled();
      expect(spacesList.open).toHaveBeenCalledWith(expect.objectContaining({ selectedId: "this-mac" }));
      done();
    });

    it("Enter without a match opens nothing", () => {
      const { onSelect, onNew, spacesList, press, outside, done } = search("no such space");
      press("Enter");
      expect(onSelect).not.toHaveBeenCalled();
      expect(onNew).not.toHaveBeenCalled();
      expect(spacesList.open).not.toHaveBeenCalled();
      expect(outside).not.toHaveBeenCalled();
      done();
    });

    it("the arrows, Home and End move in the text; Cmd+N still reaches the portal", () => {
      const { press, outside, done } = search("aur");
      for (const key of ["ArrowLeft", "ArrowRight", "Home", "End"]) press(key);
      expect(outside).not.toHaveBeenCalled();
      press("n", { metaKey: true });
      expect(outside).toHaveBeenCalledTimes(1);
      done();
    });
  });

  it("New asks for the New Space window", () => {
    const { onNew } = renderSwitcher();
    fireEvent.click(screen.getByRole("option", { name: /New/ }));
    expect(onNew).toHaveBeenCalledTimes(1);
  });
});
