// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useCallback } from "react";

import { useSession } from "@/bridge";
import { toastError } from "@/components/ui/toast";
import { useT } from "@/i18n";

/** Opens a page in the person's browser, and says so when the host could not. */
export function useOpenLink(): (url: string) => void {
  const { openExternal } = useSession();
  const t = useT();
  return useCallback((url: string) => void openExternal(url).catch(toastError(t("settings.general.open_failed"))), [openExternal, t]);
}
