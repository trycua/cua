// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useEffect, useState } from "react";

import { dataWords, useExperiments, useShareSettings, type ShareLanding } from "@/bridge";
import { allowProblem, parseAllow } from "@/components/links/tcp-words";
import { SettingsGroup, SettingsRow } from "@/components/settings-group";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ui/alert-dialog";
import { Input } from "@/components/ui/input";
import { Select } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { toastError } from "@/components/ui/toast";
import { t as tr, useT } from "@/i18n";

const landingOptions = (t: typeof tr): { value: ShareLanding; label: string }[] => [
  { value: "auto", label: t("sharing.settings.landing_auto") },
  { value: "only_my_cloud", label: t("sharing.settings.landing_only_my_cloud") },
  { value: "allow_relay", label: t("sharing.settings.landing_allow_relay") },
];

const landingHelp = (t: typeof tr, landing: ShareLanding): string =>
  landing === "auto"
    ? t("sharing.settings.landing_auto_help")
    : landing === "only_my_cloud"
      ? t("sharing.settings.landing_only_my_cloud_help")
      : t("sharing.settings.landing_allow_relay_help");

/** MiB a day: Off, 1, 2, 5 or 10 GB. */
const capOptions = (t: typeof tr) => [
  { value: 0, label: t("sharing.settings.cap_off") },
  { value: 1024, label: t("sharing.settings.cap_gb", { count: 1 }) },
  { value: 2048, label: t("sharing.settings.cap_gb", { count: 2 }) },
  { value: 5120, label: t("sharing.settings.cap_gb", { count: 5 }) },
  { value: 10240, label: t("sharing.settings.cap_gb", { count: 10 }) },
];

const whoOptions = (t: typeof tr) => [
  { value: "anyone", label: t("sharing.settings.who_anyone") },
  { value: "only", label: t("sharing.settings.who_only") },
];

/** "1.4 GB of 2 GB used today" or, with no cap, "1.4 GB used today". */
export function usedWords(usedBytes: number, capMib: number, t: typeof tr = tr): string {
  const cap = capOptions(t).find((c) => c.value === capMib)?.label ?? t("sharing.settings.cap_mb", { count: capMib });
  return capMib === 0
    ? t("sharing.settings.used_today", { used: dataWords(usedBytes) })
    : t("sharing.settings.used_of_cap_today", { used: dataWords(usedBytes), cap });
}

/**
 * Settings, Sharing (Labs: Public TCP shares): where shares go, the daily data
 * cap, who may connect by default, whether an agent's share asks first, and
 * the share server in your cloud when there is one.
 */
export function SharingSettings() {
  const t = useT();
  const on = useExperiments().data?.experiments.tcpShares === true;
  const { settings, unsupported, save, removeEdge } = useShareSettings({ load: on });
  const [addresses, setAddresses] = useState("");
  const [only, setOnly] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const saved = settings?.defaultAllow.join(", ") ?? "";
  useEffect(() => {
    setAddresses(saved);
    if (saved !== "") setOnly(true);
  }, [saved]);
  if (!on || unsupported || !settings) return null;

  const change = (patch: Parameters<typeof save>[0]) => void save(patch).catch(toastError(t("sharing.settings.change_failed")));
  const list = parseAllow(addresses);
  const problem = list.length === 0 ? null : allowProblem(list);
  const edgeCloud = settings.edgeCloud ?? t("sharing.settings.your_cloud");

  return (
    <SettingsGroup title={t("sharing.settings.title")} data-sharing-settings="">
      <SettingsRow
        label={t("sharing.settings.where_shares_go")}
        description={landingHelp(t, settings.landing)}
        control={
          <Select
            aria-label={t("sharing.settings.where_shares_go")}
            value={settings.landing}
            options={landingOptions(t)}
            onValueChange={(landing) => change({ landing, relayFallback: landing !== "only_my_cloud" })}
          />
        }
      />
      <SettingsRow
        label={t("sharing.settings.daily_cap")}
        description={<span data-sharing-used="">{usedWords(settings.usedToday, settings.dailyCapMib, t)}</span>}
        control={
          <Select
            aria-label={t("sharing.settings.daily_cap")}
            value={settings.dailyCapMib}
            options={capOptions(t)}
            onValueChange={(dailyCapMib) => change({ dailyCapMib })}
          />
        }
      />
      <SettingsRow
        label={t("sharing.settings.who_can_connect")}
        description={problem ?? (only ? t("sharing.settings.separate_addresses") : undefined)}
        control={
          <div className="flex items-center gap-2">
            {only ? (
              <Input
                aria-label={t("sharing.settings.addresses_label")}
                placeholder="203.0.113.0/24"
                className="w-48"
                value={addresses}
                onChange={(e) => setAddresses(e.target.value)}
                onBlur={() => !problem && change({ defaultAllow: list })}
                data-sharing-allow=""
              />
            ) : null}
            <Select
              aria-label={t("sharing.settings.who_can_connect")}
              className="min-w-40"
              value={only ? "only" : "anyone"}
              options={whoOptions(t)}
              onValueChange={(v) => {
                setOnly(v === "only");
                if (v === "anyone") {
                  setAddresses("");
                  change({ defaultAllow: [] });
                }
              }}
            />
          </div>
        }
      />
      <SettingsRow
        label={t("sharing.settings.ask_before_agent_shares")}
        description={t("sharing.settings.ask_before_agent_shares_help")}
        control={
          <Switch
            aria-label={t("sharing.settings.ask_before_agent_shares")}
            checked={settings.approveAgentShares}
            onCheckedChange={(approveAgentShares) => change({ approveAgentShares })}
            data-sharing-ask=""
          />
        }
      />
      {settings.edgeHost ? (
        <SettingsRow
          label={t("sharing.settings.share_server")}
          description={
            <span data-sharing-edge="">
              {settings.edgeMonthlyUsd != null
                ? t("sharing.settings.edge_description_cost", {
                    host: settings.edgeHost,
                    cloud: edgeCloud,
                    usd: Math.round(settings.edgeMonthlyUsd),
                  })
                : t("sharing.settings.edge_description", { host: settings.edgeHost, cloud: edgeCloud })}
            </span>
          }
          control={
            <Button size="sm" variant="outline" onClick={() => setConfirm(true)} data-sharing-edge-remove="">
              {t("sharing.settings.remove")}
            </Button>
          }
        />
      ) : null}
      <ConfirmDialog
        open={confirm}
        onOpenChange={setConfirm}
        title={t("sharing.settings.remove_edge_title")}
        description={t("sharing.settings.remove_edge_description")}
        confirmLabel={t("sharing.settings.remove")}
        destructive
        onConfirm={() => {
          setConfirm(false);
          void removeEdge().catch(toastError(t("sharing.settings.remove_edge_failed")));
        }}
      />
    </SettingsGroup>
  );
}
