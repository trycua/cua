// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Source paths (relative to `src/`, files or directories) whose words are
 * all in the catalog. `no-hardcoded-strings.test.ts` fails on English left
 * in them. A PR that extracts a screen adds its paths here; the list grows
 * until it is `["."]`.
 */
export const LOCALIZED: readonly string[] = [
  "i18n",
  "components",
  "routes",
  "hooks/use-connected-apps.ts",
  "hooks/use-new-space.ts",
  "lib/agent-home/answer.ts",
  "lib/agent-home/requests.ts",
  "lib/app-permissions.ts",
  "lib/commands.ts",
  "lib/first-run-new.ts",
  "lib/host-labels.ts",
  "lib/pool.ts",
  "lib/settings-copy.ts",
  "lib/utils.ts",
];
