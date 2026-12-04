// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { ChevronRightIcon, FolderIcon } from "lucide-react";
import { useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogPopup, DialogTitle } from "@/components/ui/dialog";
import { GroupedSection, SettingRow } from "@/components/ui/grouped";
import { Segmented } from "@/components/ui/segmented";
import { Select } from "@/components/ui/select";
import { useT } from "@/i18n";

import { useNetworkPreview } from "./use-network";

type Access = "read" | "write";
type Duration = "off" | "hour" | "running";

/**
 * An agent in a Space asks for a folder of the Volume (demo data for now:
 * real requests are answered on the Volume page)
 * (modeled on Keyvault's approval sheet). Read only is the default; nothing
 * is given until Allow.
 */
export function VolumeGrantDialog({ spaceId, spaceName }: { spaceId: string; spaceName: string }) {
  const t = useT();
  const store = useNetworkPreview();
  const req = store?.volumeRequest(spaceId);
  const [access, setAccess] = useState<Access>("read");
  const [duration, setDuration] = useState<Duration>("off");
  if (!store || !req) return null;
  const answer = () => store.answerVolume(req.id);
  const [first, ...rest] = req.path.split("/");
  return (
    <Dialog open onOpenChange={(open) => !open && answer()}>
      <DialogPopup data-volume-grant="" className="w-[min(520px,calc(100vw-2rem))]">
        <div className="px-5 pt-5 pb-4">
          <DialogTitle className="text-[15px] font-semibold">{t("network.volume_grant.title", { spaceName })}</DialogTitle>
          <p className="mt-1 text-xs text-muted-foreground">{t("network.volume_grant.description", { who: req.who, spaceName, path: req.path })}</p>
          <GroupedSection className="mt-4">
            <SettingRow
              label={t("network.volume_grant.folder")}
              control={
                <span data-volume-grant-path="" className="inline-flex h-6 items-center gap-1 rounded-lg bg-muted px-2 text-xs">
                  <FolderIcon className="size-3.5 text-muted-foreground" />
                  {t("network.security.volume")}
                  <ChevronRightIcon className="size-3 text-muted-foreground" />
                  <span className="font-medium">{[first, ...rest].join("/")}</span>
                </span>
              }
            />
            <SettingRow
              label={t("network.volume_grant.access")}
              control={
                <Segmented
                  aria-label={t("network.volume_grant.access")}
                  value={access}
                  options={[
                    { value: "read", label: t("network.volume_grant.read_only") },
                    { value: "write", label: t("network.volume_grant.read_write") },
                  ]}
                  onValueChange={setAccess}
                />
              }
            />
            <SettingRow
              label={t("network.volume_grant.duration")}
              control={
                <Select
                  aria-label={t("network.volume_grant.duration")}
                  className="min-w-44"
                  value={duration}
                  options={[
                    { value: "off", label: t("network.volume_grant.until_off") },
                    { value: "hour", label: t("network.volume_grant.one_hour") },
                    { value: "running", label: t("network.volume_grant.while_running") },
                  ]}
                  onValueChange={setDuration}
                />
              }
            />
          </GroupedSection>
        </div>
        <div /* design-ok: full-width dialog footer */ className="flex items-center gap-2 border-t bg-muted/60 px-5 py-3">
          <span className="flex-1 text-xs text-muted-foreground">{t("network.volume_grant.footer_hint")}</span>
          <Button variant="secondary" data-volume-grant-deny="" onClick={answer}>
            {t("network.volume_grant.deny")}
          </Button>
          <Button data-volume-grant-allow="" onClick={answer}>
            {t("network.volume_grant.allow")}
          </Button>
        </div>
      </DialogPopup>
    </Dialog>
  );
}
