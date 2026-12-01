// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { createFileRoute } from "@tanstack/react-router";
import { WorkflowIcon } from "lucide-react";

import { useExperimentFlags } from "@/bridge";
import { CiPage } from "@/components/ci/ci-page";
import { EmptyState, Page, PageHeader } from "@/components/page";
import { useT } from "@/i18n";

export const Route = createFileRoute("/ci/")({ component: CiRoute });

/** The CI Runners page, shown only with the CI runners experiment on. */
function CiRoute() {
  const t = useT();
  const experiments = useExperimentFlags();
  if (experiments && !experiments.ciRunners) {
    return (
      <Page className="max-w-3xl">
        <PageHeader title={t("ci.page.title")} />
        <EmptyState icon={<WorkflowIcon />} title={t("ci.off.title")}>
          {t("ci.off.body")}
        </EmptyState>
      </Page>
    );
  }
  return <CiPage />;
}
