// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Live Spaces data for the portal: a context handing components the shell
 * bridge plus whether real data is flowing, and a hook that keeps the
 * reducer's Space list in sync with the cua SDK's Spaces registry.
 *
 * The registry (`list_spaces`) covers every location (this Mac, your machines
 * and clouds, Spaces added by address) and works signed out, so `live`
 * simply means "running in the native shell". Outside
 * it (browser dev, Vitest) the portal keeps its synthetic fixtures, which is
 * also what keeps the existing tests hermetic.
 */

import { t } from "../i18n";
import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";

import {
  composeCreates,
  createsRunning,
  isCancelledError,
  isDeleting,
  isPowering,
  isPendingCreate,
  NO_CREATES,
  reduceCreates,
  settleCreates,
  type CreateAction,
  type CreatesState,
} from "../model/creates";
import { withThisMachine } from "../model/host";
import { createsSignals } from "../model/telemetry";
import { telemetryBridge } from "../native/telemetry";
import { rowToSpace, SPACES_CONFIG, type SpaceRow } from "../model/spaces";
import type { HostStatus } from "../native/host";
import type { Location, Space, SpaceKind, SpaceOs } from "../model/types";
import {
  BUILTIN_DEFAULT_LOCATION,
  createFallbackSpacesBridge,
  type DefaultLocation,
  type SpacesBridge,
  type SpaceCreateConfig,
  type ViewerWindowRequest,
} from "../native/spacesBridge";
import type { PortalAction } from "./portal";

export interface SpacesContextValue {
  /** True when the native shell's Spaces registry drives the switcher. */
  live: boolean;
  bridge: SpacesBridge;
}

export const SpacesContext = createContext<SpacesContextValue>({
  live: false,
  bridge: createFallbackSpacesBridge(),
});

export function useSpaces(): SpacesContextValue {
  return useContext(SpacesContext);
}

/** Window request for a registered Space; null for fixtures and placeholders. */
export function viewerRequestFor(space: Space): ViewerWindowRequest | null {
  if (!space.sdk) return null;
  return {
    id: space.id,
    name: space.name,
    // Running/approval Spaces are agent-driven; the PiP badge reflects that.
    controller: space.status === "approval" ? "agent" : "you",
    os: space.os,
  };
}

export interface SpacesSync {
  live: boolean;
  /** Refresh failure; previously loaded rows remain available. */
  rosterError: string | null;
  /** Signed-in user identity (email/subject), when a user session is active. */
  identity?: string;
  /** Asks the shell again who is signed in. */
  refreshAccount: () => Promise<void>;
  /** Re-read the registry and sync the reducer now. */
  refresh: () => Promise<void>;
  /** Where new Spaces go when a create names no location. */
  defaultLocation: DefaultLocation;
  /** Reads the default location again (after "Make default" connected a cloud). */
  refreshDefaultLocation: () => Promise<void>;
  /** Create a Space (in the default location unless `config.on` says):
   * its row shows at once and follows the SDK's progress; resolves with its
   * id once it answers. A failure stays on the row (and rejects). */
  createSpace: (config?: SpaceCreateConfig, pendingId?: string) => Promise<string>;
  /** Removes a failed create's row. */
  dismissCreate: (pendingId: string) => void;
  /** Cancels a create still running: its row shows Cancelling until the
   * SDK stopped it and removed what it made, then goes; a cancel that
   * fails says so on the row. */
  cancelCreate: (pendingId: string) => Promise<void>;
  /** "Add Space by address"; resolves with its id. */
  addSpace: (url: string, token?: string, name?: string) => Promise<string>;
  /** Delete a created Space; a Space added by address is only forgotten.
   * `removeOnly` forgets any Space and keeps it running (Remove from List
   * for a Space in your cloud). */
  deleteSpace: (space: Space, removeOnly?: boolean) => Promise<void>;
  /** The power button: turns a Space off (`on` false) or back on. Its row
   * shows Suspending (and the like) at once; a failure shows inline. */
  setPower: (space: Space, on: boolean) => Promise<void>;
  /** The always-present "This machine" entry: the host status it reads
   * (null while it loads). The core puts it first (`host.withThisMachine`). */
  setThisMachine: (status: HostStatus | null) => void;
  /** This Mac's CPU architecture, once known (a local Space of another one
   * warns on its Architecture fact). */
  hostArch: string | null;
}

/** How often a running create's bar moves (4 Hz, as in the SwiftUI app). */
export const CREATE_TICK_MS = 250;

function uid(): string {
  return globalThis.crypto?.randomUUID?.() ?? Math.random().toString(36).slice(2);
}

export function useSpacesSync(
  bridge: SpacesBridge,
  dispatch: (action: PortalAction) => void,
  now: () => number,
): SpacesSync {
  const live = bridge.isNative;
  const [rosterError, setRosterError] = useState<string | null>(null);
  const rosterLoaded = useRef(false);
  const [identity, setIdentity] = useState<string | undefined>(undefined);
  const [defaultLocation, setDefaultLocationState] = useState<DefaultLocation>(BUILTIN_DEFAULT_LOCATION);
  /**
   * Spaces being created (the app core's `spaces::creating`): each shows the
   * instant its create starts, follows the SDK's create progress, and gives
   * way to the registry's row once it is ready. A failed one stays, with
   * its error, until dismissed.
   */
  const createsRef = useRef<CreatesState>(NO_CREATES);
  /** This Mac's CPU architecture (a pending create's platform, the
   * emulation warning), once the shell said. */
  const [hostArch, setHostArch] = useState<string | null>(null);
  const hostArchRef = useRef<string | null>(null);
  /** A create is running: the progress timer ticks. */
  const [creating, setCreating] = useState(false);
  /** The last good registry rows, so a failed refresh never blanks the list. */
  const rowsRef = useRef<SpaceRow[]>([]);
  /** "This machine": always first in the live roster, once the App set it
   * (`undefined` until then). */
  const thisMachineRef = useRef<HostStatus | null | undefined>(undefined);

  const publish = useCallback(() => {
    const timestamp = now();
    let spaces = rowsRef.current.map((row) => rowToSpace(row, timestamp));
    if (live && thisMachineRef.current !== undefined)
      spaces = withThisMachine(spaces, thisMachineRef.current, timestamp);
    dispatch({ type: "sync-spaces", spaces: composeCreates(spaces, createsRef.current) });
  }, [dispatch, now, live]);

  const sendCreate = useCallback(
    (action: CreateAction) => {
      // A create started, reached ready or failed: the usage events the app
      // core derives (the SwiftUI app sends the same ones).
      telemetryBridge().recordSignals(createsSignals(createsRef.current, action, now()));
      createsRef.current = reduceCreates(createsRef.current, action);
      setCreating(createsRunning(createsRef.current));
      publish();
    },
    [publish, now],
  );

  const setThisMachine = useCallback(
    (status: HostStatus | null) => {
      thisMachineRef.current = status;
      if (live) publish();
    },
    [live, publish],
  );

  // Reads overlap (the timer, the shell's changes, one after each action): one asked before the newest answer is
  // dropped, or a deleted Space would come back until the next read.
  const listAsked = useRef(0);
  const listAnswered = useRef(0);
  const refresh = useCallback(async () => {
    const mine = ++listAsked.current;
    let rows: SpaceRow[] | null = null;
    try {
      rows = await bridge.listSpaces();
    } catch {
      // Told below, unless a newer read already answered.
    }
    if (mine < listAnswered.current) return;
    listAnswered.current = mine;
    if (rows) {
      rowsRef.current = rows;
      rosterLoaded.current = true;
      setRosterError(null);
      // Finished creates the registry lists, finished deletes it dropped
      // (by id: the timestamp does not matter).
      createsRef.current = settleCreates(
        createsRef.current,
        rows.map((row) => rowToSpace(row, 0)),
      );
      publish();
      return;
    }
    // Do not display server bodies or credential-bearing URLs.
    const message = rosterLoaded.current
      ? t("errors:errors.spaces.refresh_failed")
      : t("errors:errors.spaces.load_failed");
    setRosterError(message);
    publish();
    throw new Error(message);
  }, [bridge, publish]);

  /** Show the new Space's row while `create` runs (following its
   * progress), then hand over to the registry's row. */
  const withPendingRow = useCallback(
    async (
      pendingId: string,
      name: string,
      os: SpaceOs,
      provider: Location | "relay",
      create: () => Promise<SpaceRow>,
      image?: string,
      kind?: SpaceKind,
      gpu?: boolean,
    ) => {
      sendCreate({
        type: "start",
        id: pendingId,
        name,
        os,
        provider,
        now: now(),
        image: image ?? null,
        kind: kind ?? null,
        hostArch: hostArchRef.current,
        gpu: gpu ?? false,
      });
      let row: SpaceRow;
      try {
        row = await create();
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        // Cancelled (here or by another client, `cua spaces cancel`): the
        // row goes; it did not fail.
        sendCreate(
          isCancelledError(message)
            ? { type: "cancel-done", id: pendingId }
            : { type: "fail", id: pendingId, error: message },
        );
        throw error;
      }
      sendCreate({ type: "finish", id: pendingId, spaceId: row.id });
      await refresh().catch(() => {});
      // The registry lists it now: the pending row has already given way.
      sendCreate({ type: "dismiss", id: pendingId });
      return row.id;
    },
    [now, sendCreate, refresh],
  );

  // The SDK's create progress, for every pending row.
  useEffect(() => {
    let unsub: (() => void) | undefined;
    let cancelled = false;
    void Promise.resolve(
      bridge.onCreateProgress?.((p) =>
        sendCreate({
          type: "progress",
          id: p.pendingId,
          phase: p.phase,
          fraction: p.fraction ?? null,
          now: now(),
          bytesDone: p.bytesDone ?? null,
          bytesTotal: p.bytesTotal ?? null,
          bytesPerSecond: p.bytesPerSecond ?? null,
        }),
      ),
    )
      .then((u) => {
        if (cancelled) u?.();
        else unsub = u;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      unsub?.();
    };
  }, [bridge, sendCreate, now]);

  // While a create runs, time moves its bar within a phase that reports no
  // fraction (the app core computes it from `now`, as the SwiftUI app does).
  useEffect(() => {
    if (!creating) return;
    const timer = window.setInterval(() => sendCreate({ type: "tick", now: now() }), CREATE_TICK_MS);
    return () => window.clearInterval(timer);
  }, [creating, sendCreate, now]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve(bridge.hostArch?.())
      .then((arch) => {
        if (!arch || cancelled) return;
        hostArchRef.current = arch;
        setHostArch(arch);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [bridge]);

  /** Who the shown Spaces belong to; `undefined` while signed out. */
  const accountRef = useRef<string | undefined>(undefined);
  /** The account left: its relay Spaces and creates go now, not when the next read answers (it may fail). What runs on
   * this computer or was added by address stays: it works signed out. */
  const showAccount = useCallback(
    (who: string | undefined) => {
      const left = accountRef.current !== undefined && accountRef.current !== who;
      accountRef.current = who;
      setIdentity(who);
      if (!left) return;
      // A read already asked may still answer for the account that left.
      listAnswered.current = ++listAsked.current;
      rowsRef.current = rowsRef.current.filter((row) => row.provider !== "relay");
      const kept = new Set(rowsRef.current.map((row) => row.id));
      const { pending, deleting, powering } = createsRef.current;
      createsRef.current = {
        pending: pending.filter((p) => p.provider !== "relay"),
        deleting: deleting?.filter((d) => kept.has(d.id)),
        powering: powering?.filter((p) => kept.has(p.id)),
      };
      setCreating(createsRunning(createsRef.current));
      publish();
      void refresh().catch(() => {});
    },
    [publish, refresh],
  );

  // Only the latest read counts: one started before a sign-out may answer after it.
  const statusRead = useRef(0);
  const applyStatus = useCallback(() => {
    const read = ++statusRead.current;
    return bridge
      .status()
      .then((status) => {
        if (read === statusRead.current) showAccount(status.identity);
      })
      .catch(() => {});
  }, [bridge, showAccount]);

  useEffect(() => {
    void applyStatus();
  }, [applyStatus]);

  useEffect(() => {
    let cancelled = false;
    void Promise.resolve(bridge.defaultLocation?.())
      .then((d) => {
        if (d && !cancelled) setDefaultLocationState(d);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [bridge]);

  const refreshDefaultLocation = useCallback(async () => {
    const d = await Promise.resolve(bridge.defaultLocation?.()).catch(() => undefined);
    if (d) setDefaultLocationState(d);
  }, [bridge]);

  // Re-sync when the user signs in or out (device grant).
  useEffect(() => {
    const unsubs: Array<() => void> = [];
    let cancelled = false;
    const track = (pending: Promise<() => void> | undefined) => {
      void Promise.resolve(pending)
        .then((unsub) => {
          if (!unsub) return;
          if (cancelled) unsub();
          else unsubs.push(unsub);
        })
        .catch(() => {});
    };
    track(
      bridge.onSignedIn?.((id) => {
        if (id) showAccount(id);
        void applyStatus();
        void refresh().catch(() => {});
      }),
    );
    track(
      bridge.onSignedOut?.(() => {
        showAccount(undefined);
        void applyStatus();
      }),
    );
    // Any window (or the MCP-driven control path) changing the registry.
    track(bridge.onSpacesChanged?.(() => void refresh().catch(() => {})));
    return () => {
      cancelled = true;
      for (const unsub of unsubs) unsub();
    };
  }, [bridge, applyStatus, refresh, showAccount]);

  // Poll the registry while live.
  useEffect(() => {
    if (!live) return;
    void refresh().catch((error: unknown) => {
      console.error("[Cua Spaces] registry refresh failed", error);
    });
    const timer = window.setInterval(() => {
      void refresh().catch(() => {});
    }, SPACES_CONFIG.refreshMs);
    return () => window.clearInterval(timer);
  }, [live, refresh]);

  const createSpace = useCallback(
    (config?: SpaceCreateConfig, pendingId?: string) => {
      const on = config?.on ?? defaultLocation.value;
      const macos = config?.runtime === "lume" || /\/macos[:-]/.test(config?.image ?? "");
      const windows = /\/windows[:-]/.test(config?.image ?? "");
      const id = pendingId ?? `pending:${uid()}`;
      const kind = config?.kind === "container" || config?.kind === "vm" ? config.kind : undefined;
      return withPendingRow(
        id,
        config?.name ?? "",
        macos ? "macos" : windows ? "windows" : "linux",
        // A Space in the user's own cloud lists as a relay machine.
        on === "local" ? "local" : "relay",
        () => bridge.createSpace(config, id),
        config?.image,
        kind,
        Boolean(config?.gpu),
      );
    },
    [bridge, withPendingRow, defaultLocation.value],
  );

  const dismissCreate = useCallback(
    (pendingId: string) => sendCreate({ type: "dismiss", id: pendingId }),
    [sendCreate],
  );

  const cancelCreate = useCallback(
    async (pendingId: string) => {
      if (!bridge.cancelCreate) return;
      sendCreate({ type: "cancel-start", id: pendingId });
      try {
        await bridge.cancelCreate(pendingId);
      } catch (error) {
        sendCreate({
          type: "cancel-fail",
          id: pendingId,
          error: error instanceof Error ? error.message : String(error),
        });
        return;
      }
      sendCreate({ type: "cancel-done", id: pendingId });
    },
    [bridge, sendCreate],
  );

  const addSpace = useCallback(
    async (url: string, token?: string, name?: string) => {
      const row = await bridge.addSpace(url, token, name);
      await refresh().catch(() => {});
      return row.id;
    },
    [bridge, refresh],
  );

  const deleteSpace = useCallback(
    async (space: Space, removeOnly = false) => {
      // A failed create is only removed from the list.
      if (isPendingCreate(space.id)) {
        sendCreate({ type: "dismiss", id: space.id });
        return;
      }
      if (!space.sdk) return;
      // The row shows Deleting at once (registry probes during the delete
      // cannot undo it); a second Delete does nothing.
      if (isDeleting(createsRef.current, space.id)) return;
      sendCreate({ type: "delete-start", id: space.id, now: now() });
      try {
        if (removeOnly) await bridge.removeSpace(space.id);
        else await bridge.deleteSpace(space.id);
      } catch (error) {
        sendCreate({ type: "delete-fail", id: space.id });
        throw error;
      }
      // Gone now, even while the registry still lists it.
      sendCreate({ type: "delete-done", id: space.id });
      await refresh().catch(() => {});
    },
    [bridge, refresh, sendCreate, now],
  );

  const setPower = useCallback(
    async (space: Space, on: boolean) => {
      if (!bridge.setSpacePower || isPowering(createsRef.current, space.id)) return;
      sendCreate({ type: "power-start", id: space.id, on, now: now() });
      try {
        await bridge.setSpacePower(space.id, on);
      } catch (error) {
        sendCreate({
          type: "power-fail",
          id: space.id,
          error: error instanceof Error ? error.message : String(error),
        });
        return;
      }
      // The row says so until the registry shows it on (or off).
      sendCreate({ type: "power-done", id: space.id });
      await refresh().catch(() => {});
    },
    [bridge, refresh, sendCreate, now],
  );

  return {
    live,
    rosterError,
    identity,
    refreshAccount: applyStatus,
    refresh,
    defaultLocation,
    refreshDefaultLocation,
    createSpace,
    dismissCreate,
    cancelCreate,
    addSpace,
    deleteSpace,
    setPower,
    setThisMachine,
    hostArch,
  };
}
