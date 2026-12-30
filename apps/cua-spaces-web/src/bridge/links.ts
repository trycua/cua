// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Links to things you run (`links.*`, `ops/links.ts`): the list for Settings
 * and `createLink` for "Copy link". A host without links (Tauri) reads as
 * `unsupported`, and the page shows nothing.
 */

import { useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { isUnsupported } from "./adapter";
import { BridgeContext } from "./BridgeProvider";
import type { LinkCreate, ShareLink, ShareSettings } from "./ops/links";
import { Reads } from "./reads";

export type { LinkAccess, LinkCreate, ShareLanding, ShareLink, ShareSettings } from "./ops/links";

export interface LinksHook {
  links: ShareLink[];
  unsupported: boolean;
  error: string | null;
  refresh(): Promise<void>;
  /** Shares `target` and returns the link. Rejects with the host's words. */
  createLink(req: LinkCreate): Promise<ShareLink>;
  stopLink(id: string): Promise<void>;
  stopAll(): Promise<void>;
  /** A waiting share goes live; `always`: its Space may share without asking from now on. */
  approveLink(id: string, always?: boolean): Promise<ShareLink>;
  /** Turns down a waiting share. */
  denyLink(id: string): Promise<void>;
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function useLinks(options: { load?: boolean } = {}): LinksHook {
  const load = options.load ?? true;
  const ctx = useContext(BridgeContext);
  if (!ctx) throw new Error("bridge hooks need a <BridgeProvider> above them");
  const data = ctx.adapter;
  const [links, setLinks] = useState<ShareLink[]>([]);
  const [unsupported, setUnsupported] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Reads overlap (the timer, and one after each change): an answer from before a change never shows over a later one.
  const reads = useMemo(() => {
    const read = async () => {
      if (!data) return;
      try {
        const r = await data.call("links.list", {});
        setLinks(r.links);
        setError(null);
      } catch (e) {
        if (isUnsupported(e)) setUnsupported(true);
        else setError(message(e));
      }
    };
    return new Reads<"links">(read);
  }, [data]);
  const refresh = useCallback(() => reads.fresh("links"), [reads]);

  useEffect(() => {
    if (!load) return;
    void refresh();
    // Links end on their own (a TTL): look again now and then.
    const t = setInterval(() => void reads.join("links"), 30_000);
    return () => clearInterval(t);
  }, [load, reads, refresh]);

  return {
    links,
    unsupported,
    error,
    refresh,
    async createLink(req) {
      if (!data) throw new Error("the host is not ready yet");
      const link = await data.call("links.create", req);
      if (load) void refresh();
      return link;
    },
    async stopLink(id) {
      await data?.call("links.stop", { id });
      await refresh();
    },
    async stopAll() {
      await data?.call("links.stop", { id: "all" });
      await refresh();
    },
    async approveLink(id, always = false) {
      if (!data) throw new Error("the host is not ready yet");
      const link = await data.call("links.approve", { id, always });
      await refresh();
      return link;
    },
    async denyLink(id) {
      await data?.call("links.deny", { id });
      await refresh();
    },
  };
}

export interface ShareSettingsHook {
  settings: ShareSettings | null;
  unsupported: boolean;
  error: string | null;
  /** Saves the changes and keeps what the host answers. */
  save(patch: Partial<ShareSettings>): Promise<void>;
  /** Removes the share edge from your cloud; the shares that ended with it. */
  removeEdge(): Promise<string[]>;
}

/** The public TCP share settings (`shares.settings.*`, Labs: Public TCP shares). */
export function useShareSettings(options: { load?: boolean } = {}): ShareSettingsHook {
  const load = options.load ?? true;
  const ctx = useContext(BridgeContext);
  if (!ctx) throw new Error("bridge hooks need a <BridgeProvider> above them");
  const data = ctx.adapter;
  const [settings, setSettings] = useState<ShareSettings | null>(null);
  const [unsupported, setUnsupported] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // The newest settings known, and the changes on their way: each save starts from what the one before it left, so two
  // quick changes both stay (the second would else put back what the first changed, and open a share to anyone again).
  const latest = useRef<ShareSettings | null>(null);
  const saving = useRef<Promise<unknown>>(Promise.resolve());
  /** Counts changes: a read asked for before one is from before it. */
  const changes = useRef(0);
  const show = useCallback((next: ShareSettings) => {
    latest.current = next;
    setSettings(next);
  }, []);

  const refresh = useCallback(async () => {
    if (!data) return;
    const asked = changes.current;
    try {
      const next = await data.call("shares.settings.get", {});
      if (asked !== changes.current) return;
      show(next);
      setError(null);
    } catch (e) {
      if (isUnsupported(e)) setUnsupported(true);
      else setError(message(e));
    }
  }, [data, show]);

  useEffect(() => {
    if (!load) return;
    void refresh();
    // Today's data moves on its own.
    const t = setInterval(() => void refresh(), 30_000);
    return () => clearInterval(t);
  }, [load, refresh]);

  return {
    settings,
    unsupported,
    error,
    save(patch) {
      const run = async () => {
        if (!data || !latest.current) return;
        changes.current++;
        try {
          show(await data.call("shares.settings.set", { settings: { ...latest.current, ...patch } }));
        } finally {
          // Also a read asked for while this was on its way may be from before it.
          changes.current++;
        }
      };
      const mine = saving.current.then(run, run);
      saving.current = mine.catch(() => undefined);
      return mine;
    },
    async removeEdge() {
      if (!data) return [];
      const r = await data.call("shares.edge.remove", {});
      changes.current++;
      await refresh();
      return r.ended;
    },
  };
}

/** "ends in 59 min", "never". */
export function linkEnds(link: ShareLink, nowMs = Date.now()): string {
  if (link.expiresAtUnix === null) return "Until stopped";
  const s = Math.max(0, link.expiresAtUnix - Math.floor(nowMs / 1000));
  if (s < 90) return `${s} s`;
  if (s < 5400) return `${Math.round(s / 60)} min`;
  return `${Math.round(s / 3600)} h`;
}

/** Whether the host's words say the machine is not on the relay (so the fix is This machine's setup). */
export function needsRelaySetup(msg: string): boolean {
  return /not on your cua\.ai relay|cua host setup|not signed in to cua\.ai/i.test(msg);
}

/** "1.4 GB", "300 MB": bytes in plain words. */
export function dataWords(bytes: number): string {
  const gb = bytes / 1024 ** 3;
  if (gb >= 0.95) return `${(Math.round(gb * 10) / 10).toString()} GB`;
  return `${Math.max(0, Math.round(bytes / 1024 ** 2))} MB`;
}
