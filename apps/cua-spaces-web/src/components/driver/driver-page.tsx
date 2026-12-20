// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { Link } from "@tanstack/react-router";
import { CheckIcon, ChevronRightIcon, MousePointer2Icon } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import {
  pointerChange,
  pointerSettings,
  POINTER_STYLES,
  useBridge,
  useDriver,
  useDriverMachines,
  type DriverApp,
  type DriverHook,
  type DriverStatus,
  type PointerSettings,
} from "@/bridge";
import { useAppPermissions } from "@/bridge/app-permissions";
import { AppMarkImage } from "@/components/agents/harness-mark";
import { AppPermissionList } from "@/components/app-permissions";
import { BackLink } from "@/components/back-link";
import { CuaKey } from "@/components/cua-key";
import { OsIcon } from "@/components/os-icon";
import { EmptyState, Page } from "@/components/page";
import { Button } from "@/components/ui/button";
import { GroupedSection, PlainList, plainRowClass, SettingRow } from "@/components/ui/grouped";
import { Segmented } from "@/components/ui/segmented";
import { Select } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { toast, toastError } from "@/components/ui/toast";
import { useT } from "@/i18n";
import { repairOutcome } from "@/lib/app-permissions";
import { thisComputerLabel, thisComputerText } from "@/lib/host-labels";
import { THIS_COMPUTER } from "@/lib/machines";
import { cn } from "@/lib/utils";
import { driverLine, markFor, stateText, testText, versionText } from "./copy";
import { PointerPreview } from "./pointer-preview";

/**
 * The Cua Driver page (CUA-2706, design A): what it is in one line, its
 * state and version, Set up or Repair and Test now, the switch that lets
 * agents use this Mac, a live preview of the agent pointer and its
 * settings, the coding agents connected to it, and the two permissions it
 * uses (Cua Spaces' own). A part the host can't answer hides.
 */
export function DriverPage({ machine }: { machine: string | null }) {
  const t = useT();
  const driver = useDriver(machine);
  if (driver.loading) return <Page className="max-w-5xl">{null}</Page>;
  if (!driver.available || !driver.status) {
    return (
      <Page className="max-w-3xl">
        {machine ? <BackLink /> : <BackLink computerId={THIS_COMPUTER} label={thisComputerLabel(undefined, t)} />}
        <EmptyState icon={<MousePointer2Icon />} title={t("driver.empty.title")}>
          {t("driver.empty.body")}
        </EmptyState>
      </Page>
    );
  }
  return <DriverBody driver={driver} status={driver.status} />;
}

function DriverBody({ driver, status }: { driver: DriverHook; status: DriverStatus }) {
  const t = useT();
  const settings = pointerSettings(driver.config);
  const hasPointer = status.thisMachine && Object.values(settings).some((v) => v !== null);
  const apps = status.thisMachine ? status.apps : null;
  return (
    <Page className="max-w-5xl">
      <div data-driver-page={status.machineId} />
      <BackLink
        computerId={status.thisMachine ? THIS_COMPUTER : status.machineId}
        label={status.thisMachine ? thisComputerLabel(undefined, t) : status.machineName}
      />
      <Hero driver={driver} status={status} settings={settings} />
      {status.thisMachine && status.canPause ? <AllowSection driver={driver} status={status} /> : null}
      <div className="grid gap-x-6 [@media(min-width:900px)]:grid-cols-2">
        {hasPointer ? <PointerSection driver={driver} settings={settings} /> : null}
        <div className="min-w-0">
          {apps ? <AppsSection apps={apps} /> : null}
          {status.thisMachine ? <PermissionsSection driver={driver} /> : null}
          {!status.thisMachine ? (
            <GroupedSection title={t("driver.remote.title")} className="mb-8">
              <SettingRow label={t("driver.remote.pointer_apps_label")} help={t("driver.remote.pointer_apps_help", { machine: status.machineName })} />
            </GroupedSection>
          ) : null}
        </div>
      </div>
      <Computers current={status.machineId} />
    </Page>
  );
}

/* ---- The top: keycap, the line, state, version, actions, preview ---------------- */

function Hero({ driver, status, settings }: { driver: DriverHook; status: DriverStatus; settings: PointerSettings }) {
  const t = useT();
  const bridge = useBridge();
  const [busy, setBusy] = useState<"test" | "setup" | null>(null);
  const run = async (what: "test" | "setup", work: () => Promise<void>) => {
    setBusy(what);
    try {
      await work();
    } finally {
      setBusy(null);
    }
  };
  const test = () =>
    run("test", async () => {
      const result = await driver.test().catch((e) => {
        toastError(t("driver.hero.test_error"))(e);
        return null;
      });
      if (result && !result.passed) toast(t("driver.hero.test_failed_toast"), { description: result.failure ?? undefined, type: "error" });
    });
  const connected = (status.apps ?? []).some((a) => a.on);
  const setup = () =>
    run("setup", async () => {
      const after = await driver.setup().catch((e) => {
        toastError(connected ? t("driver.hero.repair_error") : t("driver.hero.setup_error"))(e);
        return undefined;
      });
      if (after === undefined) return;
      if (!after) return;
      const outcome = repairOutcome(after);
      if (outcome.kind === "ok") toast(outcome.title, { description: outcome.description });
      else toast(outcome.title, { description: outcome.description, type: "error" });
      // A switch that's off: open its guide now, so Repair leaves one thing to do.
      if (outcome.kind === "permission" && outcome.settingsUrl)
        await bridge.data?.call("host.openSettings", { url: outcome.settingsUrl }).catch(toastError(t("driver.hero.open_settings_error")));
    });
  const ok = status.state === "ready";
  const tested = testText(status, undefined, t);
  const version = versionText(status, t);
  const problem = (status.state === "failed" || status.state === "stopped") && status.lastError ? status.lastError : null;
  return (
    <section className="grid items-center gap-8 [@media(min-width:900px)]:grid-cols-[1fr_minmax(0,400px)]" data-driver-hero="">
      <div className="flex min-w-0 gap-5">
        <CuaKey size={56} className="mt-1 size-14 self-start" />
        <div className="min-w-0">
          <h1 className="font-display text-[28px] leading-tight font-semibold tracking-[-0.02em]">{t("common.cua_driver")}</h1>
          <p className="mt-1 text-[14px] text-muted-foreground">
            {status.thisMachine ? driverLine(t) : t("driver.copy.tagline", { place: status.machineName })}
          </p>
          <p className="mt-4 flex items-start gap-2 text-[13px]" data-driver-state={status.state}>
            {ok ? (
              <span className="mt-px flex size-4 shrink-0 items-center justify-center rounded-full bg-[#1f9d55] text-white" aria-hidden>
                <CheckIcon className="size-2.5" strokeWidth={3} />
              </span>
            ) : null}
            <span>
              <span className="font-medium">{stateText(status, t)}</span>
              {busy === "test" ? (
                <span className="text-muted-foreground"> {t("driver.hero.testing_now")}</span>
              ) : tested ? (
                <span className="text-muted-foreground"> {tested}</span>
              ) : null}
            </span>
          </p>
          {problem ? (
            <p className="mt-1 text-[13px] text-muted-foreground" data-driver-problem="">
              {problem}
            </p>
          ) : null}
          {version ? (
            <p className="mt-1 text-[13px] text-muted-foreground" data-driver-version="">
              {version}
            </p>
          ) : null}
          {status.thisMachine ? (
            <div className="mt-5 flex flex-wrap items-center gap-2">
              <Button
                disabled={busy !== null}
                onClick={() => void setup()}
                data-driver-setup={connected ? "repair" : "setup"}
                title={connected ? t("driver.hero.repair_tooltip") : t("driver.hero.setup_tooltip")}
              >
                {busy === "setup"
                  ? connected
                    ? t("driver.hero.repairing")
                    : t("driver.hero.setting_up")
                  : connected
                    ? t("driver.hero.repair")
                    : t("driver.hero.setup")}
              </Button>
              <Button variant="outline" disabled={busy !== null || status.state === "paused"} onClick={() => void test()} data-driver-test="">
                {busy === "test" ? t("driver.hero.testing") : t("driver.hero.test_now")}
              </Button>
            </div>
          ) : null}
        </div>
      </div>
      {status.thisMachine ? <PointerPreview settings={settings} /> : null}
    </section>
  );
}

/* ---- Let agents use this computer ---------------------------------------------------- */

function AllowSection({ driver, status }: { driver: DriverHook; status: DriverStatus }) {
  const t = useT();
  const on = status.state !== "paused";
  const allowLabel = t("driver.allow.label", { computer: thisComputerText() });
  return (
    <GroupedSection title={t("driver.allow.title")} className="mt-8 mb-8" data-driver-allow="">
      <SettingRow
        label={allowLabel}
        help={on ? t("driver.allow.help_on") : t("driver.allow.help_off")}
        control={
          <Switch
            checked={on}
            onCheckedChange={(next) => void driver.pause(!next).catch(toastError(next ? t("driver.allow.turn_on_error") : t("driver.allow.turn_off_error")))}
            aria-label={allowLabel}
          />
        }
      />
    </GroupedSection>
  );
}

/* ---- Agent pointer --------------------------------------------------------------- */

function pointerStyleLabel(value: string, fallback: string, t: ReturnType<typeof useT>): string {
  switch (value) {
    case "signature_arc":
      return t("driver.pointer.style_signature_arc");
    case "spring_settle":
      return t("driver.pointer.style_spring_settle");
    case "comet_swoop":
      return t("driver.pointer.style_comet_swoop");
    case "magnetic":
      return t("driver.pointer.style_magnetic");
    case "adaptive":
      return t("driver.pointer.style_adaptive");
    case "classic":
      return t("driver.pointer.style_classic");
    default:
      return fallback;
  }
}

function PointerSection({ driver, settings }: { driver: DriverHook; settings: PointerSettings }) {
  const t = useT();
  const change = <K extends keyof PointerSettings>(key: K, value: NonNullable<PointerSettings[K]>) =>
    void driver.setConfig(pointerChange(key, value)).catch(toastError(t("driver.pointer.change_error")));
  const off = settings.show === false;
  const styleOptions = POINTER_STYLES.map((s) => ({ value: s.value, label: pointerStyleLabel(s.value, s.label, t) }));
  return (
    <GroupedSection title={t("driver.pointer.title")} className="mb-8 min-w-0" data-driver-pointer="">
      {settings.show !== null ? (
        <SettingRow
          label={t("driver.pointer.show_label")}
          help={t("driver.pointer.show_help")}
          control={<Switch checked={settings.show} onCheckedChange={(on) => change("show", on)} aria-label={t("driver.pointer.show_label")} />}
        />
      ) : null}
      {settings.style !== null ? (
        <SettingRow
          label={t("driver.pointer.style_label")}
          dim={off}
          control={
            <Select
              aria-label={t("driver.pointer.style_aria")}
              value={settings.style}
              options={
                styleOptions.some((s) => s.value === settings.style) ? styleOptions : [...styleOptions, { value: settings.style, label: settings.style }]
              }
              onValueChange={(v) => change("style", v)}
              disabled={off}
            />
          }
        />
      ) : null}
      {settings.float !== null ? (
        <SettingRow
          label={t("driver.pointer.float_label")}
          dim={off}
          control={
            <Switch checked={settings.float} disabled={off} onCheckedChange={(on) => change("float", on)} aria-label={t("driver.pointer.float_label")} />
          }
        />
      ) : null}
      {settings.marks !== null ? (
        <SettingRow
          label={t("driver.pointer.marks_label")}
          dim={off}
          control={
            <Switch checked={settings.marks} disabled={off} onCheckedChange={(on) => change("marks", on)} aria-label={t("driver.pointer.marks_label")} />
          }
        />
      ) : null}
      {settings.rotate !== null ? (
        <SettingRow
          label={t("driver.pointer.rotate_label")}
          dim={off}
          control={
            <Switch checked={settings.rotate} disabled={off} onCheckedChange={(on) => change("rotate", on)} aria-label={t("driver.pointer.rotate_label")} />
          }
        />
      ) : null}
      {settings.nameTag !== null ? (
        <SettingRow
          label={t("driver.pointer.name_tag_label")}
          dim={off}
          control={
            <Segmented
              aria-label={t("driver.pointer.name_tag_label")}
              value={settings.nameTag}
              disabled={off}
              options={[
                { value: "minimal", label: t("driver.pointer.name_tag_minimal") },
                { value: "verbose", label: t("driver.pointer.name_tag_verbose") },
                { value: "off", label: t("driver.pointer.name_tag_off") },
              ]}
              onValueChange={(v) => change("nameTag", v)}
            />
          }
        />
      ) : null}
    </GroupedSection>
  );
}

/* ---- Coding apps and permissions --------------------------------------------- */

function appLine(a: DriverApp, t: ReturnType<typeof useT>): string {
  if (a.bringsOwn) return t("driver.apps.brings_own");
  if (a.on) return t("driver.apps.uses_spaces");
  if (a.own) return t("driver.apps.uses_other");
  return t("driver.apps.not_connected");
}

function AppsSection({ apps }: { apps: DriverApp[] }) {
  const t = useT();
  return (
    <GroupedSection title={t("driver.apps.title")} className="mb-8" data-driver-apps="">
      {apps.length === 0 ? <SettingRow label={t("driver.apps.empty_label")} help={t("driver.apps.empty_help")} /> : null}
      {apps.map((a) => (
        <SettingRow
          key={a.id}
          data-driver-app={a.id}
          data-driver-app-on={a.on ? "" : undefined}
          label={
            <span className="flex items-center gap-2.5">
              <AppMarkImage agent={markFor(a.id)} className="size-4" />
              {a.name}
            </span>
          }
          help={appLine(a, t)}
          value={a.bringsOwn ? undefined : a.on ? t("driver.apps.connected") : undefined}
        />
      ))}
    </GroupedSection>
  );
}

/** Cua Spaces' own two permissions, live (the first run's step shows the same rows); when both come on, the driver's state is read again. */
function PermissionsSection({ driver }: { driver: DriverHook }) {
  const perms = useAppPermissions();
  const { allGranted } = perms;
  const refresh = useRef(driver.refresh);
  refresh.current = driver.refresh;
  useEffect(() => {
    if (allGranted) void refresh.current().catch(() => {});
  }, [allGranted]);
  if (!perms.data) return null;
  return <AppPermissionList perms={perms} variant="settings" />;
}

/* ---- The account's other computers -------------------------------------------- */

function Computers({ current }: { current: string }) {
  const t = useT();
  const machines = useDriverMachines(true);
  if (machines.length < 2) return null;
  return (
    <section data-driver-computers="">
      <GroupedSection title={t("driver.computers.title")} className="mb-8">
        <PlainList className="p-1">
          {machines.map((m) => {
            const line = m.update
              ? t("driver.computers.update_ready", { version: m.version ?? "", update: m.update })
              : m.version
                ? t("driver.computers.version", { version: m.version })
                : t("driver.computers.none");
            return (
              <Link
                key={m.machineId}
                to="/spaces/computer/$computerId/driver"
                params={{ computerId: m.thisMachine ? THIS_COMPUTER : m.machineId }}
                className={cn(plainRowClass(m.machineId === current))}
                data-driver-computer={m.machineId}
              >
                <OsIcon os={m.os} className="size-4 text-muted-foreground" />
                <span className="flex-1 truncate">{m.thisMachine ? thisComputerLabel() : m.name}</span>
                <span className="truncate text-xs text-muted-foreground">{line}</span>
                <ChevronRightIcon className="size-3.5 text-muted-foreground" />
              </Link>
            );
          })}
        </PlainList>
      </GroupedSection>
    </section>
  );
}
