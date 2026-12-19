// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The English catalog files by path, for code that runs outside Vite. The
 * page finds them with `import.meta.glob`, which only Vite understands; the
 * parity specs run through Playwright's own loader and still import modules
 * that import `./index`. `index.test.ts` checks this list against the folder.
 */

import agents from "./locales/en/agents.json" with { type: "json" };
import ci from "./locales/en/ci.json" with { type: "json" };
import common from "./locales/en/common.json" with { type: "json" };
import computers from "./locales/en/computers.json" with { type: "json" };
import driver from "./locales/en/driver.json" with { type: "json" };
import home from "./locales/en/home.json" with { type: "json" };
import keyvault from "./locales/en/keyvault.json" with { type: "json" };
import network from "./locales/en/network.json" with { type: "json" };
import newSpace from "./locales/en/new_space.json" with { type: "json" };
import notifications from "./locales/en/notifications.json" with { type: "json" };
import onboarding from "./locales/en/onboarding.json" with { type: "json" };
import settings from "./locales/en/settings.json" with { type: "json" };
import sharing from "./locales/en/sharing.json" with { type: "json" };
import shell from "./locales/en/shell.json" with { type: "json" };
import spaceDetail from "./locales/en/space_detail.json" with { type: "json" };
import spaces from "./locales/en/spaces.json" with { type: "json" };
import teleport from "./locales/en/teleport.json" with { type: "json" };
import thread from "./locales/en/thread.json" with { type: "json" };
import volume from "./locales/en/volume.json" with { type: "json" };

export const ENGLISH_FILES: Record<string, Record<string, string>> = {
  "./locales/en/agents.json": agents,
  "./locales/en/ci.json": ci,
  "./locales/en/common.json": common,
  "./locales/en/computers.json": computers,
  "./locales/en/driver.json": driver,
  "./locales/en/home.json": home,
  "./locales/en/keyvault.json": keyvault,
  "./locales/en/network.json": network,
  "./locales/en/new_space.json": newSpace,
  "./locales/en/notifications.json": notifications,
  "./locales/en/onboarding.json": onboarding,
  "./locales/en/settings.json": settings,
  "./locales/en/sharing.json": sharing,
  "./locales/en/shell.json": shell,
  "./locales/en/space_detail.json": spaceDetail,
  "./locales/en/spaces.json": spaces,
  "./locales/en/teleport.json": teleport,
  "./locales/en/thread.json": thread,
  "./locales/en/volume.json": volume,
};
