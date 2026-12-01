// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/** The Cua Driver page's words. Plain words only. */

import type { DriverStatus } from "@/bridge";
import { t as translate } from "@/i18n";
import { thisComputerText } from "@/lib/host-labels";

export const driverLine = (t: typeof translate = translate) => t("driver.copy.tagline", { place: thisComputerText() });

const place = (s: DriverStatus) => (s.thisMachine ? thisComputerText() : s.machineName);

/** "Working on this Mac." and friends: the status in one sentence. */
export function stateText(s: DriverStatus, t: typeof translate = translate): string {
  switch (s.state) {
    case "ready":
      return t("driver.state.ready", { place: place(s) });
    case "paused":
      return t("driver.state.paused", { computer: thisComputerText() });
    case "needs-permission":
      return t("driver.state.needs_permission");
    case "starting":
      return t("driver.state.starting");
    case "stopped":
      return t("driver.state.stopped");
    case "failed":
      return t("driver.state.failed");
  }
}

/** What the Cua Driver line in the sidebar and This Mac's Cua Driver row say when the driver needs a person. */
export interface DriverAttention {
  kind: "needs-permission" | "failed" | "stopped" | "update";
  /** One or two words beside the line. */
  word: string;
  /** The tooltip: what is wrong and what to do, in a sentence. */
  tip: string;
}

/**
 * Null while Cua Driver works, is starting, or was paused on purpose, so the
 * sidebar stays quiet. Otherwise the most urgent thing, from the same state
 * and update the page shows.
 */
export function driverAttention(s: DriverStatus, t: typeof translate = translate): DriverAttention | null {
  switch (s.state) {
    case "needs-permission":
      return { kind: "needs-permission", word: t("driver.attention.needs_permission_word"), tip: t("driver.attention.needs_permission_tip") };
    case "failed":
      return { kind: "failed", word: t("driver.attention.failed_word"), tip: t("driver.attention.failed_tip") };
    case "stopped":
      return { kind: "stopped", word: t("driver.attention.stopped_word"), tip: t("driver.attention.stopped_tip") };
  }
  if (s.update) return { kind: "update", word: t("driver.attention.update_word"), tip: t("driver.attention.update_tip", { version: s.update.version }) };
  return null;
}

function sinceLabel(atMs: number, now: number, t: typeof translate): string {
  const s = Math.max(0, Math.round((now - atMs) / 1000));
  if (s < 45) return t("driver.since.just_now");
  const m = Math.round(s / 60);
  if (m < 60) return t("driver.since.minutes", { count: m });
  const h = Math.round(m / 60);
  if (h < 24) return t("driver.since.hours", { count: h });
  const d = Math.round(h / 24);
  return t("driver.since.days", { count: d });
}

/** "Last test passed 2 minutes ago." / "Last test failed: …" / null. */
export function testText(s: DriverStatus, now = Date.now(), t: typeof translate = translate): string | null {
  const last = s.lastTest;
  if (!last) return null;
  if (last.passed) return t("driver.test.passed", { when: sinceLabel(last.atMs, now, t) });
  return last.failure != null ? t("driver.test.failed", { reason: last.failure }) : t("driver.test.failed_unknown");
}

/** "Version 0.38.0. Version 0.38.1 is ready: faster clicks in Chrome." */
export function versionText(s: DriverStatus, t: typeof translate = translate): string | null {
  if (!s.version) return null;
  if (!s.update) return t("driver.version.current", { version: s.version });
  if (s.update.note) return t("driver.version.update_ready_note", { version: s.version, update: s.update.version, note: lowerFirst(s.update.note) });
  return t("driver.version.update_ready", { version: s.version, update: s.update.version });
}

const lowerFirst = (s: string) => (s ? s[0]!.toLowerCase() + s.slice(1) : s);

/** The app mark id for a coding app (`components/agents/harness-mark.tsx`). */
export const markFor = (app: string) => (app === "t3-code" ? "t3code" : app);
