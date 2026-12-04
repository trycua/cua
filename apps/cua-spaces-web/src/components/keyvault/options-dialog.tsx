// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useState } from "react";

import { useSettings, type SettingsRow } from "@/bridge";
import { CoreSettingsRow } from "@/components/settings/core-section";
import { Button } from "@/components/ui/button";
import { Dialog, DialogPopup, DialogTitle } from "@/components/ui/dialog";
import { toastError } from "@/components/ui/toast";
import { useT } from "@/i18n";
import { keyvaultRows } from "@/lib/keyvault";

/**
 * Keyvault, Options: the switches that were in Settings, General. A Mac
 * setting: the dialog's button shows only where the core reports them.
 */
export function KeyvaultOptions() {
  const t = useT();
  const [open, setOpen] = useState(false);
  const { data: settings, chooseSetting } = useSettings();
  const section = settings?.page?.sections.find((s) => s.id === "keyvault");
  if (!section) return null;
  /** The Keyvault's options in plain words (they used to be in Settings, General). */
  const copy: Record<string, { label: string; help?: string }> = {
    "keyvault-auto-wipe": { label: t("keyvault.options.auto_wipe_label"), help: t("keyvault.options.auto_wipe_help") },
    "keyvault-unlock-prompt": { label: t("keyvault.options.unlock_prompt_label"), help: t("keyvault.options.unlock_prompt_help") },
    "keyvault-site-icons": { label: t("keyvault.options.site_icons_label"), help: t("keyvault.options.site_icons_help") },
  };
  const all = keyvaultRows(section.rows, settings?.hostSettings);
  const rows = all.filter((r) => r.id in copy);
  const facts = all.filter((r) => r.id.startsWith("keyvault-protection:"));
  if (rows.length === 0) return null;
  const choose = (row: SettingsRow, option: string) => void chooseSetting(row.id, option).catch(toastError(t("keyvault.options.change_failed")));
  return (
    <>
      <Button variant="outline" onClick={() => setOpen(true)} data-keyvault-options="">
        {t("keyvault.options.trigger")}
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogPopup data-keyvault-options-dialog="">
          <div className="px-5 pt-5 pb-3">
            <DialogTitle className="text-[15px] font-semibold">{t("keyvault.options.title")}</DialogTitle>
          </div>
          <div className="divide-y border-y">
            {rows.map((r) => (
              <CoreSettingsRow key={r.id} row={{ ...r, label: copy[r.id]!.label }} description={copy[r.id]!.help} onChoose={choose} />
            ))}
            {facts.map((r) => (
              <CoreSettingsRow key={r.id} row={r} />
            ))}
          </div>
          <div className="flex justify-end px-5 py-3">
            <Button variant="outline" onClick={() => setOpen(false)}>
              {t("keyvault.options.done")}
            </Button>
          </div>
        </DialogPopup>
      </Dialog>
    </>
  );
}
