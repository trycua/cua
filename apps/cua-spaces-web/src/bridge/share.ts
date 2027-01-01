// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The Share sheet for one Space, as the SwiftUI app's `ShareModel` runs it:
 * the app core's `share.*` state machine over the host's sharing commands
 * (`ops/share.ts`). Every word on the sheet is the core's. Sharing asks for
 * presence in the daemon before anything reaches the relay; the sheet only
 * shows that a request is running.
 */

import { noteTeammates } from "./first-run";
import { useContext, useSyncExternalStore } from "react";
import type { DataAdapter } from "./adapter";
import { BridgeContext } from "./BridgeProvider";
import { checklistDone } from "./checklist";
import type { CoreClient } from "./core";
import type { ShareEntry, ShareGate, ShareInput, ShareSheetAction, ShareSheetState, ShareSheetView } from "./contracts/share";
import type { Space } from "./contracts/spaces";
import { stripInternalPrefixes } from "./friendly-errors";
import type { BridgeStore } from "./store";
import { telemetryShare, type TelemetrySignal } from "./telemetry";

export const shareInitial = (core: CoreClient) => core.call<ShareSheetState>("share.initial", {});
export const shareReduce = (core: CoreClient, input: ShareInput, state: ShareSheetState, action: ShareSheetAction) =>
  core.call<ShareSheetState>("share.reduce", { input, state, action });
export const shareView = (core: CoreClient, input: ShareInput, state: ShareSheetState) => core.call<ShareSheetView>("share.view", { input, state });

/** The Space can be shared: a relay host's, or a driver with `relay_attach`
 * (as the SwiftUI app decides it). */
export const shareable = (space: Pick<Space, "id" | "sdk">): boolean => space.id.startsWith("relay:") || Boolean(space.sdk?.features.includes("relay_attach"));

/** Whether `input.shares` is who has access: an empty list says "only you" only once it was `read`. */
export type SharePeople =
  /** Signed out: never asked for. */
  { status: "unread" } | { status: "loading" } | { status: "read" } | { status: "failed"; error: string };

export interface ShareSession {
  input: ShareInput;
  state: ShareSheetState;
  people: SharePeople;
  view: ShareSheetView;
  /** Closed because the account is in no team (null: open, or not known). */
  gate: ShareGate | null;
}

const words = (e: unknown) => (e instanceof Error ? e.message : String(e));

export class ShareStore {
  private session: { input: ShareInput; state: ShareSheetState; people: SharePeople } | null = null;
  /** In a team that can share; null until the host says. */
  private hasTeam: boolean | null = null;
  private view: ShareSession | null = null;
  private listeners = new Set<() => void>();
  /** Counts what may change the list shown (a sheet opened, a share or unshare answered): a list asked for before one is out of date. */
  private changes = 0;

  constructor(
    readonly adapter: DataAdapter,
    readonly core: CoreClient,
    /** Where usage events go (`BridgeStore.telemetry`): shared, unshared or
     * a role changed, view-only or not; never who. */
    private readonly track: (signals: TelemetrySignal[]) => void = () => {},
    /** A Space was shared with someone (the getting-started checklist). */
    private readonly onShared: () => void = () => {},
  ) {}

  subscribe = (l: () => void) => {
    this.listeners.add(l);
    return () => this.listeners.delete(l);
  };
  getSession = () => this.view;

  private publish(): void {
    const s = this.session;
    const gate = this.core.tryCall<ShareGate | null>("share.gate", { hasTeam: this.hasTeam }) ?? null;
    this.view = s ? { ...s, view: shareView(this.core, s.input, s.state), gate } : null;
    for (const l of [...this.listeners]) l();
  }

  private setShares(spaceId: string, shares: ShareEntry[]): void {
    if (this.session?.input.spaceId !== spaceId) return;
    this.changes++;
    this.session = { ...this.session, input: { ...this.session.input, shares }, people: { status: "read" } };
  }

  /** Opens the sheet and reads who the Space is shared with. */
  open(space: Pick<Space, "id" | "name" | "sdk">, signedIn: boolean): void {
    if (this.core.status !== "ready") throw new Error("Sharing needs the app core, which isn't loaded");
    const input: ShareInput = { spaceId: space.id, spaceName: space.name, shares: [], signedIn, shareable: shareable(space) };
    this.session = { input, state: shareInitial(this.core), people: { status: "unread" } };
    this.readShares();
  }

  /** Reads who the open sheet's Space is shared with (again, after a failed read). */
  readShares(): void {
    const s = this.session;
    if (!s) return;
    const asked = ++this.changes;
    const { spaceId, signedIn } = s.input;
    if (signedIn) this.session = { ...s, people: { status: "loading" } };
    this.publish();
    if (!signedIn) return;
    void this.adapter.call("sharing.list", { spaceId }).then(
      (shares) => {
        if (asked !== this.changes) return;
        this.setShares(spaceId, shares);
        this.publish();
      },
      (e: unknown) => {
        if (asked !== this.changes || !this.session) return;
        this.session = { ...this.session, people: { status: "failed", error: stripInternalPrefixes(words(e)) } };
        this.publish();
      },
    );
  }

  /** Whether the account is in a team that can share (null: not known). */
  setHasTeam(hasTeam: boolean | null): void {
    if (this.hasTeam === hasTeam) return;
    this.hasTeam = hasTeam;
    if (this.session) this.publish();
  }

  close(): void {
    this.session = null;
    this.publish();
  }

  /** One input through the core; a share or unshare it asks for runs on the host. */
  async send(action: ShareSheetAction): Promise<void> {
    const s = this.session;
    if (!s) return;
    const wasBusy = s.state.busy;
    const state = shareReduce(this.core, s.input, s.state, action);
    this.session = { ...s, state };
    this.publish();
    const request = state.request;
    if (wasBusy || !state.busy || !request) return;
    const spaceId = s.input.spaceId;
    // Who it was shared with before the call (a role change or a new
    // share), for the usage event (`ShareModel.send`).
    const before = s.input;
    let outcome: ShareSheetAction;
    try {
      const shares =
        request.kind === "share"
          ? await this.adapter.call("sharing.share", { spaceId: request.space, who: request.who, role: request.role })
          : await this.adapter.call("sharing.unshare", { spaceId: request.space, who: request.who });
      this.setShares(spaceId, shares);
      outcome = { type: "done" };
      if (request.kind === "share") {
        this.onShared();
        // Teammates' emails entered: the first run's plan card offers Teams, not Pro.
        if (request.who.includes("@")) noteTeammates();
      }
    } catch (e) {
      // A refusal for who is not in the team (or no team) reads in plain words.
      const plain = this.core.tryCall<string | null>("share.errorWords", { error: words(e), who: request.who });
      outcome = { type: "failed", error: plain ?? words(e) };
    }
    this.track(telemetryShare(this.core, before, state, outcome));
    const now = this.session;
    if (now?.input.spaceId !== spaceId) return;
    this.session = { ...now, state: shareReduce(this.core, now.input, now.state, outcome) };
    this.publish();
  }

  /* ---- parity harness ---- */

  /** Draws this input and state, as if the host and the user had produced them. */
  show(input: ShareInput, state: ShareSheetState): void {
    this.session = { input, state, people: { status: "read" } };
    this.publish();
  }
}

const stores = new WeakMap<BridgeStore, ShareStore>();

export function shareStore(store: BridgeStore): ShareStore {
  let s = stores.get(store);
  if (!s) {
    s = new ShareStore(
      store.adapter,
      store.core,
      (signals) => void store.telemetry.track(signals),
      () => checklistDone(store, "share"),
    );
    stores.set(store, s);
  }
  return s;
}

const noop = () => () => {};

export interface ShareHook {
  /** The open sheet, or null. */
  session: ShareSession | null;
  sharing: ShareStore | null;
  /** Opens the sheet for a Space. */
  open(space: Pick<Space, "id" | "name" | "sdk">, signedIn: boolean): Promise<void>;
}

/** "Share": the open sheet and its actions. */
export function useShareSheet(): ShareHook {
  const ctx = useContext(BridgeContext);
  if (!ctx) throw new Error("useShareSheet needs a <BridgeProvider> above it");
  const s = ctx.store ? shareStore(ctx.store) : null;
  const session = useSyncExternalStore(
    s ? s.subscribe : noop,
    () => s?.getSession() ?? null,
    () => null,
  );
  return { session, sharing: s, open: (space, signedIn) => ctx.ready.then((b) => shareStore(b).open(space, signedIn)) };
}
