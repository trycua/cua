// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { filterSpaces } from "../model/notch";
import type { Space } from "../model/types";
import { createSpacesListBridge, type SpacesListBridge } from "../native/spacesList";
import { NEW_SPACE_DROP_ID, NEW_TILE_INDEX, type Notice } from "../state/portal";
import { HotspotGlyph } from "./HotspotGlyph";
import { ListGlyph } from "./NavGlyphs";
import { SearchGlyph } from "./SearchGlyph";
import { GearGlyph } from "./SettingsPanel";
import { SpaceTile } from "./SpaceTile";
import { useT } from "../i18n";

interface SwitcherProps {
  spaces: readonly Space[];
  /** The portal's current Space (MRU head). The notch grid no longer marks it
   * — a tile click drills in rather than selecting — but the popped-out list
   * window opens on it. */
  selectedId: string;
  focusIndex: number;
  notice: Notice | null;
  onFocus: (index: number) => void;
  onSelect: (id: string) => void;
  onNew: () => void;
  onCollapse: () => void;
  /** Pin a cloud Space as picture-in-picture; omit to hide the affordance. */
  onPin?: (space: Space) => void;
  /** Start the "move a local app into this Space" consent flow. */
  onShareApp?: (space: Space) => void;
  /** Ask to delete a Space (a Space added by address is only removed). */
  onDelete?: (space: Space) => void;
  /** Turn a Space off (`on` false) or back on: the power button next to Delete. */
  onPower?: (space: Space, on: boolean) => void;
  /** True while this Mac is sharing its network to a Space. */
  hotspotActive?: boolean;
  /** The Space id currently borrowing this Mac's network, if any. */
  hotspotSpaceId?: string | null;
  /** Stop sharing the network (footer button when a hotspot is active). */
  onStopHotspot?: () => void;
  /** Window-drag in progress: tiles become clean drop targets. */
  dropMode?: boolean;
  /** Display name of the app being dragged (drop-mode header hint). */
  dragAppName?: string | null;
  /** Captured preview (data URL) of the dragged window; the tiny ghost echo. */
  dragGhost?: string | null;
  /** Id of the Space tile currently under the dragged window. */
  dropTargetId?: string | null;
  footer?: ReactNode;
  /** Shell bridge that opens the main window (Spaces list, New Space,
   * Settings). Nothing but the tiles renders in the notch panel itself. */
  spacesList?: SpacesListBridge;
}

const IS_MAC = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);
const MOD = IS_MAC ? "⌘" : "Ctrl";

export function Switcher({
  spaces,
  selectedId,
  focusIndex,
  notice,
  onFocus,
  onSelect,
  onNew,
  onPin,
  onShareApp,
  onDelete,
  onPower,
  hotspotActive = false,
  hotspotSpaceId,
  onStopHotspot,
  dropMode = false,
  dragAppName,
  dragGhost,
  dropTargetId,
  footer,
  spacesList,
}: SwitcherProps) {
  const t = useT("spaces");
  const newRef = useRef<HTMLButtonElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const [query, setQuery] = useState("");
  const defaultSpacesList = useMemo(() => createSpacesListBridge(), []);
  const spacesListBridge = spacesList ?? defaultSpacesList;
  // The list view pops OUT: a real OS window owned by the shell, so it survives
  // the notch panel losing focus instead of dismissing like a popover.
  const openList = (focusId: string = selectedId) => {
    void spacesListBridge
      .open({
        spaces: spaces.map((space) => ({
          id: space.id,
          name: space.name,
          detail: space.detail,
          status: space.status,
          os: space.os,
        })),
        selectedId: focusId,
      })
      .catch(() => {});
  };
  // Focus the filter box when the switcher opens (runs after the child tiles'
  // roving-focus effect, so it wins) — unless we opened straight into drop mode.
  useEffect(() => {
    if (!dropMode) searchRef.current?.focus({ preventScroll: true });
    // Open-time only.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  // Filter the visible Spaces by name, OS, status, location or detail: the
  // core's rule (`notch.filter`), the same the SwiftUI notch uses.
  const filtered = useMemo(() => filterSpaces(spaces, query), [spaces, query]);
  const searching = query.trim() !== "";
  // The tiles, in the order shown. While teleporting, drop "This Mac": you cannot teleport to the local machine.
  // Spaces borrowing this Mac's network sort first.
  const shown = (dropMode ? filtered.filter((s) => s.status !== "local") : filtered)
    .slice()
    .sort((a, b) => Number(b.id === hotspotSpaceId) - Number(a.id === hotspotSpaceId));
  // A tile switches to its Space (opens its desktop); "This machine" opens its page in the main window. While a
  // window-drag is in flight the tile is the teleport target.
  const choose = (space: Space) => (!dropMode && space.status === "local" ? openList(space.id) : onSelect(space.id));
  useEffect(() => {
    if (focusIndex === NEW_TILE_INDEX && newRef.current && document.activeElement !== newRef.current) {
      newRef.current.focus({ preventScroll: true });
      newRef.current.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    }
  }, [focusIndex]);

  return (
    <section
      className="shelf switcher"
      aria-label={t("spaces.switcher.label")}
      data-drop-mode={dropMode ? "true" : undefined}
    >
      <header className="shelf-header">
        {dropMode ? (
          <p className="shelf-drop-hint" role="status">
            {dragAppName ? t("spaces.switcher.drop_hint_app", { app: dragAppName }) : t("spaces.switcher.drop_hint")}
          </p>
        ) : (
          <label className="switcher-search" title={t("spaces.switcher.search_hint")}>
            <SearchGlyph className="glyph switcher-search-glyph" />
            <input
              ref={searchRef}
              type="search"
              className="switcher-search-input"
              placeholder={t("spaces.switcher.search_placeholder")}
              value={query}
              aria-label={t("spaces.switcher.search_label")}
              spellCheck={false}
              autoComplete="off"
              // The filter box is focused on open, so let navigation + shortcut
              // keys reach the portal's global handler (arrow tile nav, ⌘N,
              // Enter to switch, Escape to collapse) while plain typing stays
              // local. Escape clears the query first when there is one.
              // With a query the tiles are another list than the portal's, so
              // Enter opens the first one shown and the arrows move in the text.
              onKeyDown={(event) => {
                if (event.key === "Escape" && query) {
                  event.stopPropagation();
                  setQuery("");
                  return;
                }
                const isShortcut = event.metaKey || event.ctrlKey;
                if (searching && !isShortcut && event.key !== "Escape") {
                  event.stopPropagation();
                  if (event.key === "Enter" && !event.nativeEvent.isComposing && shown[0]) choose(shown[0]);
                  return;
                }
                const isNav =
                  event.key.startsWith("Arrow") ||
                  event.key === "Enter" ||
                  event.key === "Home" ||
                  event.key === "End" ||
                  event.key === "Escape";
                if (!isShortcut && !isNav) event.stopPropagation();
              }}
              onChange={(event) => setQuery(event.target.value)}
            />
            {query && (
              <span className="switcher-search-count" aria-live="polite">
                {filtered.length}
              </span>
            )}
          </label>
        )}
      </header>

      <div className="tile-row" role="listbox" aria-label={t("spaces.switcher.list_label")}>
        {searching && filtered.length === 0 ? (
          // No matches: fold the "New" action into the empty message as a link.
          <p className="switcher-empty" role="status">
            {t("spaces.switcher.no_match", { query: query.trim() })}{" "}
            <button type="button" className="link-button" data-owns-enter onClick={onNew}>
              {t("spaces.switcher.create_new")}
            </button>
          </p>
        ) : (
          <>
            <button
              ref={newRef}
              type="button"
              role="option"
              aria-selected={false}
              className="tile tile-new"
              data-owns-enter
              // Marks the "+" tile as a drag drop target: dropping an app here
              // (not on an existing Space) creates a Space + teleports into it.
              data-space-id={NEW_SPACE_DROP_ID}
              data-drop-target={dropMode && dropTargetId === NEW_SPACE_DROP_ID ? "true" : undefined}
              tabIndex={focusIndex === NEW_TILE_INDEX ? 0 : -1}
              onFocus={() => onFocus(NEW_TILE_INDEX)}
              onClick={onNew}
              aria-label={
                dropMode
                  ? t("spaces.switcher.new_drop_label")
                  : t("spaces.switcher.new_label", { shortcut: `${MOD} N` })
              }
            >
              <span className="tile-frame tile-new-frame">
                <span className="tile-plus" aria-hidden="true">
                  +
                </span>
              </span>
              <span className="tile-caption">
                <span className="tile-name">{t("spaces.switcher.new_tile")}</span>
              </span>
            </button>
            {shown.map((space) => (
              <SpaceTile
                key={space.id}
                space={space}
                hotspot={space.id === hotspotSpaceId}
                focused={searching ? false : focusIndex === spaces.indexOf(space)}
                onFocus={() => onFocus(spaces.indexOf(space))}
                onSelect={() => choose(space)}
                onPin={onPin ? () => onPin(space) : undefined}
                onShareApp={onShareApp && space.status !== "local" ? () => onShareApp(space) : undefined}
                onDelete={onDelete ? () => onDelete(space) : undefined}
                onPower={onPower ? (on) => onPower(space, on) : undefined}
                dropMode={dropMode}
                dropTarget={dropMode && dropTargetId === space.id}
                dropGhost={dropMode && dropTargetId === space.id ? (dragGhost ?? null) : null}
              />
            ))}
          </>
        )}
      </div>

      {!dropMode && (
        <footer className="shelf-footer switcher-footer">
          {
            <div className="switcher-space-actions">
              {/* List first, gear second (the list sits left of Settings). */}
              <button
                type="button"
                className="settings-gear"
                data-owns-enter
                aria-label={t("spaces.switcher.list_view_label")}
                title={t("spaces.switcher.list_view_hint")}
                onClick={() => openList()}
              >
                <ListGlyph className="glyph" />
              </button>
              <button
                type="button"
                className="settings-gear"
                data-owns-enter
                aria-label={t("spaces.switcher.settings")}
                title={t("spaces.switcher.settings")}
                onClick={() => void spacesListBridge.openSettings().catch(() => {})}
              >
                <GearGlyph className="glyph" />
              </button>
            </div>
          }
          <div className="switcher-footer-main">
            {hotspotActive && (
              <button
                type="button"
                className="switcher-hotspot-stop"
                data-owns-enter
                onClick={onStopHotspot}
                title={t("spaces.switcher.stop_hotspot_hint")}
              >
                <HotspotGlyph className="switcher-hotspot-stop-glyph" />
                {t("spaces.switcher.stop_hotspot")}
              </button>
            )}
            {notice && (
              <span className="notice" data-kind={notice.kind} role="status">
                <span className="notice-mark" aria-hidden="true" />
                {notice.text}
              </span>
            )}
            {footer}
          </div>
        </footer>
      )}
    </section>
  );
}
