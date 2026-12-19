// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { Trans } from "react-i18next";

import { useT } from "@/i18n";
import { hostOs } from "@/lib/host-labels";

export const EXPLAINED_KEY = "cua.teleport.explained";

/** The explainer shows once, on a Mac, before the first run (macOS asks for permission during it). */
export function needsExplainer(): boolean {
  if (hostOs() !== "macos") return false;
  try {
    return localStorage.getItem(EXPLAINED_KEY) !== "1";
  } catch {
    return true;
  }
}

export function markExplained() {
  try {
    localStorage.setItem(EXPLAINED_KEY, "1");
  } catch {
    // Nothing to remember it in: it shows again next time.
  }
}

/** What teleport does and why the Mac asks, in plain words, before the prompt. */
export function TeleportExplainer() {
  const t = useT();
  return (
    <div className="space-y-4 px-5 pb-4 text-[13px] leading-relaxed" data-teleport-explainer>
      <p>
        <Trans i18nKey="teleport.explainer.what_it_does" ns="teleport" components={{ lead: <strong className="font-semibold" /> }} />
      </p>
      <p>
        <Trans i18nKey="teleport.explainer.permission" ns="teleport" components={{ lead: <strong className="font-semibold" /> }} />
      </p>
      <p className="text-muted-foreground">{t("teleport.explainer.only_selected")}</p>
    </div>
  );
}
