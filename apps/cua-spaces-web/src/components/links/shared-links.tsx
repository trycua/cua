// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useState } from "react";

import { linkEnds, useLinks, type ShareLink } from "@/bridge";
import { SettingsGroup } from "@/components/settings-group";
import { portOf, shareFoot, spaceOf } from "@/components/links/tcp-words";
import { WaitingShare } from "@/components/links/waiting-share";
import { Button } from "@/components/ui/button";
import { toastError } from "@/components/ui/toast";
import { t as tr, useT } from "@/i18n";

const accessLabel = (t: typeof tr, access: ShareLink["access"]): string =>
  access === "private" ? t("sharing.links.access_private") : access === "team" ? t("sharing.links.access_team") : t("sharing.links.access_public");

/** Settings: the links this machine is serving, each with Copy link and Stop. Hidden where the host has no links. */
export function SharedLinks() {
  const t = useT();
  const { links, unsupported, stopLink, stopAll, approveLink, denyLink } = useLinks();
  const [copied, setCopied] = useState<string | null>(null);
  if (unsupported) return null;

  // A public TCP share copies its address (what people type), not a link.
  const copy = (l: ShareLink) =>
    navigator.clipboard.writeText(l.tcpConnectWith ?? l.url).then(
      () => {
        setCopied(l.id);
        setTimeout(() => setCopied((c) => (c === l.id ? null : c)), 2000);
      },
      toastError(t("sharing.links.copy_failed")),
    );

  return (
    <SettingsGroup className="mb-7" title={t("sharing.links.title")}>
      {links.length === 0 ? (
        <p data-links-empty="" className="px-4 py-3 text-[13px] text-muted-foreground">
          {t("sharing.links.empty")}
        </p>
      ) : (
        links.map((l) =>
          l.waiting ? (
            <div key={l.id} data-link={l.id} data-link-waiting={l.waiting} className="flex flex-col gap-2.5 px-4 py-3">
              <div className="min-w-0">
                <div className="truncate text-[13px]">{t("sharing.links.space_port", { space: spaceOf(l), port: portOf(l) })}</div>
                <div className="text-xs text-muted-foreground">{t("sharing.links.waiting")}</div>
              </div>
              <WaitingShare link={l} onApprove={(always) => approveLink(l.id, always)} onDeny={() => denyLink(l.id)} />
            </div>
          ) : (
            <div key={l.id} data-link={l.id} className="flex min-h-12 items-center justify-between gap-4 px-4 py-2">
              <div className="min-w-0">
                {l.tcpConnectWith ? (
                  <>
                    <div className="font-mono text-[13px] break-all" data-link-address="">
                      {l.tcpConnectWith}
                    </div>
                    {l.routeLine ? (
                      <div className="truncate text-xs" data-link-route={l.route ?? ""}>
                        {l.routeLine}
                      </div>
                    ) : null}
                    <div className="truncate text-xs text-muted-foreground">
                      {t("sharing.links.tcp_meta", { space: spaceOf(l), port: portOf(l), summary: shareFoot(l) })}
                    </div>
                  </>
                ) : (
                  <>
                    <div className="truncate text-[13px]">{l.name ?? l.target}</div>
                    <div className="truncate text-xs text-muted-foreground">
                      {l.expiresAtUnix === null
                        ? t("sharing.links.meta_until_stopped", { access: accessLabel(t, l.access) })
                        : t("sharing.links.meta_ends_in", { access: accessLabel(t, l.access), remaining: linkEnds(l) })}
                    </div>
                  </>
                )}
              </div>
              <div className="flex shrink-0 gap-2">
                <Button variant="outline" onClick={() => void copy(l)} data-link-copy="">
                  {copied === l.id
                    ? l.tcpConnectWith
                      ? t("sharing.links.address_copied")
                      : t("sharing.links.link_copied")
                    : l.tcpConnectWith
                      ? t("sharing.links.copy_address")
                      : t("sharing.links.copy_link")}
                </Button>
                <Button variant="outline" onClick={() => void stopLink(l.id).catch(toastError(t("sharing.links.stop_failed")))} data-link-stop="">
                  {t("sharing.links.stop")}
                </Button>
              </div>
            </div>
          ),
        )
      )}
      {links.length > 1 ? (
        <div className="flex justify-end px-4 py-2">
          <Button variant="outline" onClick={() => void stopAll().catch(toastError(t("sharing.links.stop_all_failed")))} data-link-stop-all="">
            {t("sharing.links.stop_all")}
          </Button>
        </div>
      ) : null}
    </SettingsGroup>
  );
}
