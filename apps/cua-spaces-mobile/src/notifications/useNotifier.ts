// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import * as Notifications from "expo-notifications";
import { useRouter } from "expo-router";
import { useEffect, useRef } from "react";

import type { Backend } from "../data/types";
import { useApp } from "../state/app";
import { useBackend, useForeground, useSpaceList } from "../state/backend";
import { usePrefs } from "../state/prefs";
import { useOutbox } from "../state/stores";
import { ACTION_ALLOW, ACTION_DENY, needsYouIn, permissionState, postNeedsYou, setUpNotifications } from "./index";
import { routeFor, syncPush } from "./push";

/**
 * Watches the Space list: each new "needs you" posts one local notification. A push from the relay (or a local one)
 * opens the approval or the thread it is about; Allow and Decline on the alert answer it through the outbox, so an
 * answer made offline waits and goes once. The phone's push registration follows the switches in Settings.
 */
export function useNotifier(): void {
  const backend = useBackend();
  const router = useRouter();
  const outbox = useOutbox();
  const { list } = useSpaceList();
  const { deviceId } = useApp();
  const needsYouOn = usePrefs((p) => p.notifyNeedsYou);
  const doneOn = usePrefs((p) => p.notifyDone);
  const seen = useRef(new Set<string>());
  /** The Spaces that waited on the reader when the first list came, until each was read once: what they hold is not news. */
  const old = useRef<Set<string> | null>(null);
  const foreground = useForeground();
  /** The backend on screen now, null once this is gone: an alert is never posted for an account that left. */
  const current = useRef<Backend | null>(backend);
  useEffect(() => {
    current.current = backend;
    return () => {
      current.current = null;
    };
  }, [backend]);

  useEffect(() => {
    setUpNotifications().catch(() => {});
  }, []);

  // The relay knows where to push for this phone, and stops when the switches go off.
  useEffect(() => {
    let alive = true;
    void (async () => {
      const permission = await permissionState().catch(() => "undetermined" as const);
      if (alive) await syncPush({ backend, deviceId: deviceId(), permission, needsYou: needsYouOn, done: doneOn });
    })();
    return () => {
      alive = false;
    };
  }, [backend, deviceId, needsYouOn, doneOn, foreground]);

  useEffect(() => {
    if (!list || !needsYouOn) return;
    const waiting = list.spaces.filter((x) => x.tone === "you").map((x) => x.id);
    // The alert about a Space with no entry of its own to name: once the Space stops waiting, the next time is news again.
    for (const key of [...seen.current]) if (key.endsWith("#") && !waiting.includes(key.slice(0, -1))) seen.current.delete(key);
    // Only entries that appear after the app has the first list notify: opening the app is not news.
    old.current = new Set(old.current ? waiting.filter((id) => old.current!.has(id)) : waiting);
    const quiet = new Set(old.current);
    (async () => {
      const needs = new Map<string, { seq: number; kind: "approval" | "question"; text: string }[]>();
      for (const id of waiting) {
        // Agents that could not be read are not agents that need nothing: the next list asks again.
        const ms = await backend.members(id).catch(() => null);
        if (!ms) continue;
        needs.set(
          id,
          ms.flatMap((m) => (m.needsYou ?? []).map((n) => ({ seq: n.seq, kind: n.kind, text: n.text }))),
        );
      }
      for (const n of needsYouIn(list, needs)) {
        if (seen.current.has(n.key)) continue;
        seen.current.add(n.key);
        if (quiet.has(n.payload.spaceId)) continue;
        if ((await permissionState()) === "granted" && current.current === backend) await postNeedsYou(n).catch(() => {});
      }
      for (const id of needs.keys()) old.current?.delete(id);
    })();
  }, [list, needsYouOn, backend]);

  useEffect(() => {
    const open = (r: Notifications.NotificationResponse) => {
      const data = r.notification.request.content.data as unknown;
      const route = routeFor(data);
      if (!route || route.target === "home" || !route.spaceId) return;
      if (r.actionIdentifier === ACTION_ALLOW || r.actionIdentifier === ACTION_DENY) {
        // Answered from the alert: the same outbox as the card, so offline it waits and goes once.
        if (route.approval != null) {
          const extra = { approval: route.approval, approve: r.actionIdentifier === ACTION_ALLOW, scope: "once" };
          if (outbox) void outbox.send({ space: route.spaceId, kind: "answer", extra });
          else backend.answer(route.spaceId, route.approval, r.actionIdentifier === ACTION_ALLOW).catch(() => {});
        }
        return;
      }
      router.push(route.link as never);
    };
    const sub = Notifications.addNotificationResponseReceivedListener((r) => {
      const key = keyOf(r);
      const answer = r.actionIdentifier === ACTION_ALLOW || r.actionIdentifier === ACTION_DENY;
      // The system may hand over the tap that opened the app twice, here and as the last response.
      if (replayed.has(key) || (answer && handled.has(key))) return;
      handled.add(key);
      open(r);
    });
    let alive = true;
    // The app was closed and a tap on a push opened it: that tap is the last response.
    void Notifications.getLastNotificationResponseAsync?.()
      ?.then((r) => {
        if (!alive || !r || handled.has(keyOf(r))) return;
        handled.add(keyOf(r));
        replayed.add(keyOf(r));
        open(r);
      })
      .catch(() => {});
    return () => {
      alive = false;
      sub.remove();
    };
  }, [backend, router, outbox]);
}

const keyOf = (r: Notifications.NotificationResponse) => `${r.notification.request.identifier}:${r.actionIdentifier}`;
/**
 * What was tapped and acted on in this launch. The system keeps the last response and gives it again each time it is
 * asked, so without this an Allow would be answered again when the screen mounts again, for whoever is signed in then.
 */
const handled = new Set<string>();
/** The ones of those that came as the last response. */
const replayed = new Set<string>();
