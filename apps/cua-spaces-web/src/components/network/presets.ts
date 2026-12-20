// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The words and rules of the Network sheet.

import type { ClipboardMode, NetworkPreset, SpaceNetwork, SpaceTopology, VolumeScope } from "@/bridge/contracts/network";
import { t } from "@/i18n";

export interface PresetInfo {
  id: NetworkPreset;
  title: string;
  /** Its name in a row or a menu. */
  short: string;
  description: string;
  /** Opens more than the default: says so when chosen. */
  warning?: string;
}

/** What a preset adds to Internet only. The two extras are independent of each other. */
export interface Extras {
  /** Services running on this computer, on listed ports. */
  localhost: boolean;
  /** Printers, routers, NAS and other devices on the local network. */
  lan: boolean;
}

export const extrasOf = (p: NetworkPreset): Extras => ({ localhost: p === "localhost" || p === "localhost+lan", lan: p === "lan" || p === "localhost+lan" });

/** The Internet-only preset with these extras: `internet`, `localhost`, `lan` or `localhost+lan`. */
export const presetWith = ({ localhost, lan }: Extras): NetworkPreset =>
  localhost && lan ? "localhost+lan" : localhost ? "localhost" : lan ? "lan" : "internet";

/** Internet only with the extras ("Also allow"), or something else. */
export const isInternetBase = (p: NetworkPreset) => p === "internet" || p === "localhost" || p === "lan" || p === "localhost+lan";

/**
 * Whether `p` opens more than `ceiling`, a parent's preset: a child Space can't. Having
 * any network is more than none; each extra is more only where the ceiling lacks it, so
 * neither extra is above the other.
 */
export function exceeds(p: NetworkPreset, ceiling: NetworkPreset): boolean {
  const reaches = (x: NetworkPreset) => (x === "none" ? 0 : 1);
  if (reaches(p) > reaches(ceiling)) return true;
  const a = extrasOf(p);
  const c = extrasOf(ceiling);
  return (a.localhost && !c.localhost) || (a.lan && !c.lan);
}

/** The two "Also allow" choices under Internet only. */
export const EXTRAS: { id: keyof Extras; title: string; description: string; warning: string }[] = [
  {
    id: "localhost",
    get title() {
      return t("network.extra.localhost.title");
    },
    get description() {
      return t("network.extra.localhost.description");
    },
    get warning() {
      return t("network.extra.localhost.warning");
    },
  },
  {
    id: "lan",
    get title() {
      return t("network.extra.lan.title");
    },
    get description() {
      return t("network.extra.lan.description");
    },
    get warning() {
      return t("network.extra.lan.warning");
    },
  },
];

export const PRESETS: PresetInfo[] = [
  {
    id: "internet",
    get title() {
      return t("network.preset.internet.title");
    },
    get short() {
      return t("network.preset.internet.short");
    },
    get description() {
      return t("network.preset.internet.description");
    },
  },
  {
    id: "none",
    get title() {
      return t("network.preset.none.title");
    },
    get short() {
      return t("network.preset.none.short");
    },
    get description() {
      return t("network.preset.none.description");
    },
  },
  {
    id: "localhost",
    get title() {
      return t("network.preset.localhost.title");
    },
    get short() {
      return t("network.preset.localhost.short");
    },
    get description() {
      return t("network.preset.localhost.description");
    },
    get warning() {
      return t("network.preset.localhost.warning");
    },
  },
  {
    id: "lan",
    get title() {
      return t("network.preset.lan.title");
    },
    get short() {
      return t("network.preset.lan.short");
    },
    get description() {
      return t("network.preset.lan.description");
    },
    get warning() {
      return t("network.preset.lan.warning");
    },
  },
  {
    id: "localhost+lan",
    get title() {
      return t("network.preset.localhost_lan.title");
    },
    get short() {
      return t("network.preset.localhost_lan.short");
    },
    get description() {
      return t("network.preset.localhost_lan.description");
    },
    get warning() {
      return t("network.preset.localhost_lan.warning");
    },
  },
  {
    id: "custom",
    get title() {
      return t("network.preset.custom.title");
    },
    get short() {
      return t("network.preset.custom.short");
    },
    get description() {
      return t("network.preset.custom.description");
    },
  },
];

export function extrasList(translate: typeof t = t): { id: keyof Extras; title: string; description: string; warning: string }[] {
  return [
    {
      id: "localhost",
      title: translate("network.extra.localhost.title"),
      description: translate("network.extra.localhost.description"),
      warning: translate("network.extra.localhost.warning"),
    },
    {
      id: "lan",
      title: translate("network.extra.lan.title"),
      description: translate("network.extra.lan.description"),
      warning: translate("network.extra.lan.warning"),
    },
  ];
}

export function presetsList(translate: typeof t = t): PresetInfo[] {
  return [
    {
      id: "internet",
      title: translate("network.preset.internet.title"),
      short: translate("network.preset.internet.short"),
      description: translate("network.preset.internet.description"),
    },
    {
      id: "none",
      title: translate("network.preset.none.title"),
      short: translate("network.preset.none.short"),
      description: translate("network.preset.none.description"),
    },
    {
      id: "localhost",
      title: translate("network.preset.localhost.title"),
      short: translate("network.preset.localhost.short"),
      description: translate("network.preset.localhost.description"),
      warning: translate("network.preset.localhost.warning"),
    },
    {
      id: "lan",
      title: translate("network.preset.lan.title"),
      short: translate("network.preset.lan.short"),
      description: translate("network.preset.lan.description"),
      warning: translate("network.preset.lan.warning"),
    },
    {
      id: "localhost+lan",
      title: translate("network.preset.localhost_lan.title"),
      short: translate("network.preset.localhost_lan.short"),
      description: translate("network.preset.localhost_lan.description"),
      warning: translate("network.preset.localhost_lan.warning"),
    },
    {
      id: "custom",
      title: translate("network.preset.custom.title"),
      short: translate("network.preset.custom.short"),
      description: translate("network.preset.custom.description"),
    },
  ];
}

export const presetInfo = (id: NetworkPreset, translate: typeof t = t) => presetsList(translate).find((p) => p.id === id)!;

/** "Internet only", "Internet and this computer's services", "No network", "Custom". */
export function networkSummary(n: SpaceNetwork, translate: typeof t = t): string {
  const e = extrasOf(n.preset);
  if (e.localhost && e.lan) return translate("network.summary.internet_localhost_lan");
  if (e.localhost) return translate("network.summary.internet_localhost");
  if (e.lan) return translate("network.summary.internet_lan");
  if (n.preset === "internet") return translate("network.summary.internet_only");
  return presetInfo(n.preset, translate).short;
}

/** "Its own network", "This computer", a Space's name, or the proxy's address. */
export function exitLabel(via: string | undefined, members: SpaceTopology["members"] = [], translate: typeof t = t): string {
  if (!via || via === "internet") return translate("network.exit.own_network");
  if (via === "this-machine") return translate("network.exit.this_computer");
  if (via.startsWith("space:")) {
    const id = via.slice("space:".length);
    return members.find((m) => m.id === id || m.name === id)?.name.split(".")[0] ?? id.slice(id.lastIndexOf(":") + 1);
  }
  // A proxy, without any credentials in it.
  return via.replace(/\/\/[^@/]*@/, "//");
}

/** What an exit means, under the choice. */
export function exitDescription(via: string | undefined, translate: typeof t = t): string {
  if (!via || via === "internet") return translate("network.exit.description_own");
  if (via === "this-machine") return translate("network.exit.description_this_computer");
  if (via.startsWith("space:")) return translate("network.exit.description_space");
  return translate("network.exit.description_proxy");
}

/** A SOCKS5 proxy address the host takes. */
export const validProxy = (s: string) => /^socks5h?:\/\/([^@/\s]+@)?[a-z0-9.-]+(:\d{1,5})$/i.test(s.trim());

export function volumeText(scope: VolumeScope, translate: typeof t = t): string {
  return {
    "own-folder": translate("network.volume.own_folder"),
    granted: translate("network.volume.granted"),
    all: translate("network.volume.all"),
    off: translate("network.volume.off"),
  }[scope];
}

export function clipboardText(mode: ClipboardMode, translate: typeof t = t): string {
  return {
    viewing: translate("network.clipboard.viewing"),
    ask: translate("network.clipboard.ask"),
    off: translate("network.clipboard.off"),
  }[mode];
}

export const VOLUME_TEXT: Record<VolumeScope, string> = {
  get "own-folder"() {
    return volumeText("own-folder");
  },
  get granted() {
    return volumeText("granted");
  },
  get all() {
    return volumeText("all");
  },
  get off() {
    return volumeText("off");
  },
};

export const CLIPBOARD_TEXT: Record<ClipboardMode, string> = {
  get viewing() {
    return clipboardText("viewing");
  },
  get ask() {
    return clipboardText("ask");
  },
  get off() {
    return clipboardText("off");
  },
};

/** What the platform blocks whatever the settings say, by address. */
const ALWAYS: [RegExp, (translate: typeof t) => string][] = [
  [/^169\.254\.169\.254$|^fd00:ec2::254$|^metadata(\.google\.internal)?$/i, (tr) => tr("network.always_blocked.cloud_metadata")],
  [/^169\.254\./, (tr) => tr("network.always_blocked.link_local")],
  [/(^|\.)cua\.(ai|internal)$/i, (tr) => tr("network.always_blocked.cua_services")],
];

/** Why an entry can't be allowed ("cloud metadata"), or null. */
export function alwaysBlocked(entry: string, translate: typeof t = t): string | null {
  const host = entry.trim().replace(/\/\d+$/, "");
  return ALWAYS.find(([re]) => re.test(host))?.[1](translate) ?? null;
}

/** A domain, `*.domain`, an IPv4 address or an IPv4 CIDR. */
export function validEntry(entry: string): boolean {
  const e = entry.trim();
  return /^(\*\.)?([a-z0-9-]+\.)+[a-z]{2,}$/i.test(e) || /^(\d{1,3}\.){3}\d{1,3}(\/\d{1,2})?$/.test(e);
}
