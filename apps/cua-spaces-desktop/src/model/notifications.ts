// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Notifications (the SwiftUI app's PersistentModel feed): the daemon's
// `notifications_list`, the system notifications the core says to post for
// entries not seen yet (the marker lives in the app settings, so a restart
// never posts one again), Mark all read, and the Cua Volume's sync line the
// menu bar item shows. Polled while the app runs.
import type { AppDriveSyncInput, AppNotificationInput, AppSystemNote } from "../native/generated/index";
import type { Native } from "../native/load";
import { words } from "./errors";
import { DroppedError, SharedRead } from "./shared-read";
import { TimeoutError, type Outcome } from "./time";

type Tool = (name: string, args?: Record<string, unknown>, signal?: AbortSignal) => Promise<unknown>;

const rows = (v: unknown, key: string): Record<string, unknown>[] => {
  const list = v && typeof v === "object" ? (v as Record<string, unknown>)[key] : null;
  return Array.isArray(list) ? list.filter((x): x is Record<string, unknown> => !!x && typeof x === "object") : [];
};

export class NotificationsModel {
  /** How long a read is waited for (s): the SDK sets no limit, and a read that never returns must not end the polling. */
  static readTimeout = 10;
  feed: AppNotificationInput[] = [];
  /** The Space each entry is about, by id (the core's input has no Space;
   * the web page's Open Space reads it). */
  private spaces = new Map<string, string>();
  /** Cua Volume's sync status (the menu's sync line), when read. */
  driveSync: AppDriveSyncInput | null = null;
  /** `volume_storage`'s backend (the menu hides sync on this machine's store with no other device). */
  driveBackend: string | null = null;
  private readonly feedRead = this.shared("notifications_list");
  private readonly storageRead = this.shared("volume_storage");
  private readonly syncRead = this.shared("volume_sync_status");
  /** Polls overlap (the timer, one after each change): an answer to a call made before the one shown is dropped. */
  private pollShown = 0;
  /** The marker the last plan went by: an entry is posted once, even when the marker could not be saved. */
  private planned = 0n;
  /** The polling was stopped (the app is quitting). */
  private stopped = false;
  /** Posts one system notification. */
  post: ((note: AppSystemNote) => void) | null = null;
  /** Told when the feed or the sync line changed. */
  onChange: (() => void) | null = null;

  constructor(
    private readonly native: Native,
    /** The daemon's tools; null while there is no daemon. */
    private readonly tool: () => Tool | null,
    /** The last-seen marker (the app settings file). */
    private readonly seen: { get(): bigint; set(ms: bigint): void },
  ) {}

  private call(name: string, args: Record<string, unknown> = {}, signal?: AbortSignal): Promise<unknown> {
    const tool = this.tool();
    if (!tool) return Promise.reject(new Error("Notifications need the cua daemon"));
    return tool(name, args, signal);
  }

  private shared(name: string): SharedRead<unknown> {
    return new SharedRead(
      (signal) => this.call(name, {}, signal),
      () => NotificationsModel.readTimeout,
    );
  }

  /** One poll of the feed: save the marker, post what the core says. `fresh` after a change this app made: the feed is read from now. */
  async poll(fresh = false): Promise<void> {
    if (this.stopped) return;
    const { at, answer } = await this.feedRead.read(fresh);
    if (this.stopped) return;
    if (!answer.ok) {
      // The connection was replaced under this read: the new one answers it.
      if (answer.error instanceof DroppedError) await this.poll();
      return;
    }
    const r = answer.value;
    const list = rows(r, "notifications").map((n) => ({
      id: n.id ?? "",
      atMs: n.at_ms ?? 0,
      agent: n.agent ?? null,
      kind: n.kind ?? "",
      title: n.title ?? "",
      body: n.body ?? "",
      read: n.read ?? false,
    }));
    let typed: AppNotificationInput[];
    try {
      typed = this.native.appNotificationsFromJson(JSON.stringify(list));
    } catch {
      return;
    }
    if (at < this.pollShown) return;
    this.pollShown = at;
    this.feed = typed;
    this.spaces = new Map(
      rows(r, "notifications").flatMap((n) => (typeof n.id === "string" && typeof n.space === "string" && n.space ? [[n.id, n.space] as const] : [])),
    );
    const saved = this.seen.get();
    const plan = this.native.appNotificationsPlan(typed, saved > this.planned ? saved : this.planned);
    // The marker moves before anything is posted, and each entry fails alone: none is posted again.
    this.planned = plan.seenMs;
    if (plan.seenMs !== saved) {
      try {
        this.seen.set(plan.seenMs);
      } catch (error) {
        console.warn(`[cua-spaces] the notifications' marker was not saved: ${words(error)}`);
      }
    }
    for (const note of plan.post) {
      if (this.stopped) return;
      try {
        this.post?.(note);
      } catch (error) {
        console.warn(`[cua-spaces] a notification was not posted: ${words(error)}`);
      }
    }
    if (this.stopped) return;
    this.onChange?.();
  }

  // A refused change throws: the page must not show it as done.

  async markAllRead(): Promise<void> {
    await this.call("notifications_ack", { ids: [] });
    await this.poll(true);
  }

  /** Marks these entries read (one was opened); none marks nothing, never
   * all (the daemon reads an empty list as every entry). */
  async markRead(ids: string[]): Promise<void> {
    if (!ids.length) return;
    await this.call("notifications_ack", { ids });
    await this.poll(true);
  }

  /** Deletes these entries for good (every app that reads the feed loses them). */
  async deleteEntries(ids: string[]): Promise<void> {
    if (!ids.length) return;
    await this.call("notifications_delete", { ids });
    await this.poll(true);
  }

  /** Deletes every entry. */
  async deleteAll(): Promise<void> {
    await this.call("notifications_delete", { ids: [], all: true });
    await this.poll(true);
  }

  /** The Space entry `id` is about, if any (the daemon's `space`). */
  spaceOf(id: string): string | null {
    return this.spaces.get(id) ?? null;
  }

  /** The Volume's backend and sync status (the menu bar item polls them). One that did not answer in time stays as last read. */
  async refreshSync(): Promise<void> {
    if (this.stopped) return;
    const [{ answer: storage }, { answer: sync }] = await Promise.all([this.storageRead.read(), this.syncRead.read()]);
    if (this.stopped) return;
    const unanswered = (o: Outcome<unknown>) => !o.ok && (o.error instanceof TimeoutError || o.error instanceof DroppedError);
    if (!unanswered(storage)) {
      const value = storage.ok ? storage.value : null;
      const backend = value && typeof value === "object" ? (value as Record<string, unknown>).backend : null;
      this.driveBackend = typeof backend === "string" ? backend : null;
    }
    if (!unanswered(sync)) {
      let next: AppDriveSyncInput | null = null;
      try {
        next = sync.ok && sync.value ? this.native.appDriveSyncFromJson(JSON.stringify(sync.value)) : null;
      } catch {
        next = null;
      }
      this.driveSync = next;
    }
    this.onChange?.();
  }

  /** The app has a new connection to the daemon: a call on the old one may never answer. */
  reconnected(): void {
    for (const read of [this.feedRead, this.storageRead, this.syncRead]) read.reset();
  }

  /** Polls every `ms` while the app runs; returns the stop, after which nothing is read, posted or told. */
  startPolling(ms = 5000): () => void {
    let ended = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    this.stopped = false;
    const round = async () => {
      try {
        await this.poll();
        if (!ended) await this.refreshSync();
      } catch (error) {
        // One failed round never ends the polling: nothing else posts the agents' notifications.
        console.warn(`[cua-spaces] the notifications poll: ${words(error)}`);
      }
      if (ended) return;
      timer = setTimeout(() => void round(), ms);
      timer.unref?.();
    };
    void round();
    return () => {
      if (ended) return;
      ended = true;
      this.stopped = true;
      clearTimeout(timer);
      this.reconnected();
    };
  }
}
