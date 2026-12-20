// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useNavigate } from "@tanstack/react-router";
import { CheckIcon, CopyIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { Trans } from "react-i18next";

import { useAgents, type AgentSetupRow } from "@/bridge";
import { HarnessMark } from "@/components/agents/harness-mark";
import { Button } from "@/components/ui/button";
import { t as tr, useT } from "@/i18n";
import { thisComputerText } from "@/lib/host-labels";

/** "Claude Code, Codex and Cursor". */
export function nameList(names: string[], translate: typeof tr = tr): string {
  if (names.length <= 1) return names[0] ?? "";
  return translate("agents.empty.list_last", {
    init: names.slice(0, -1).join(translate("agents.empty.list_separator")),
    last: names[names.length - 1]!,
  });
}

/**
 * The Agents page before any run. It says what to do next, by what is true
 * on this computer: coding apps found but Cua not in them yet (their marks
 * and a button to Settings, Connections, where each has its switch); Cua already in them (the first prompts to
 * try); or no coding app found.
 */
export function AgentsEmpty() {
  const t = useT();
  const { agentSetup } = useAgents();
  const navigate = useNavigate();
  const [rows, setRows] = useState<AgentSetupRow[] | null>(null);

  useEffect(() => {
    let live = true;
    agentSetup().then(
      (r) => live && setRows(r),
      () => live && setRows([]),
    );
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- once per showing
  }, []);

  if (rows === null) return <div className="min-h-64" />;
  const installed = rows.filter((r) => r.installed);
  const ready = installed.filter((r) => r.configured);
  const todo = installed.filter((r) => !r.configured);
  const state = installed.length === 0 ? "none" : ready.length === 0 ? "setup" : "ready";
  const mainPrompt = t("agents.empty.prompt_main");
  const morePrompts = [t("agents.empty.prompt_more_tests"), t("agents.empty.prompt_more_installer")];

  // Connecting is its switch in Settings, Connections: open it at the first app waiting for Cua.
  const openConnectors = (agent?: string) => void navigate({ to: "/settings/connections", search: { app: agent } });

  return (
    <div className="mx-auto flex w-full max-w-xl flex-col items-center pt-8 text-center" data-agents-empty={state}>
      <img src="/cua-key-128.png" alt="" className="size-24" />
      <h2 className="mt-6 text-[22px] font-semibold tracking-[-0.01em]">
        {state === "ready" ? t("agents.empty.ready_title") : state === "setup" ? t("agents.empty.setup_title") : t("agents.empty.none_title")}
      </h2>
      <p className="mt-3 text-[15px] leading-relaxed text-muted-foreground">
        {state === "ready"
          ? t("agents.empty.ready_body")
          : state === "setup"
            ? t("agents.empty.setup_body", {
                count: todo.length,
                names: nameList(
                  todo.map((r) => r.name),
                  t,
                ),
                computer: thisComputerText(),
              })
            : t("agents.empty.none_body")}
      </p>
      {state === "setup" ? (
        <>
          <div className="mt-6 flex items-center gap-2" data-agents-setup-marks="">
            {todo.slice(0, 5).map((r) => (
              <HarnessMark key={r.agent} agent={r.agent} name={r.name} />
            ))}
          </div>
          <Button size="lg" className="mt-4" onClick={() => openConnectors(todo[0]?.agent)} data-agents-setup>
            {t("agents.empty.open_connectors")}
          </Button>
        </>
      ) : null}
      {state !== "none" ? (
        <>
          <div className="mt-8 w-full">
            {state === "setup" ? <p className="mb-3 text-[13px] text-muted-foreground">{t("agents.empty.then_try")}</p> : null}
            <CopyPrompt text={mainPrompt} large={state === "ready"} />
          </div>
          {state === "ready" ? (
            <div className="mt-6 flex w-full flex-col gap-3">
              <p className="text-[13px] text-muted-foreground">{t("agents.empty.or_try")}</p>
              {morePrompts.map((p) => (
                <CopyPrompt key={p} text={p} />
              ))}
            </div>
          ) : null}
          <p className="mt-8 max-w-sm text-[13px] text-muted-foreground">
            {state === "ready" ? (
              <Trans
                i18nKey="agents.empty.ready_footer"
                ns="agents"
                values={{
                  names: nameList(
                    ready.map((r) => r.name),
                    t,
                  ),
                }}
                components={{ action: <button type="button" className="text-brand-strong hover:underline" onClick={() => openConnectors()} /> }}
              />
            ) : (
              t("agents.empty.setup_footer")
            )}
          </p>
        </>
      ) : null}
    </div>
  );
}

function CopyPrompt({ text, large }: { text: string; large?: boolean }) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  return (
    <div data-agent-prompt="" className="flex min-h-12 items-center gap-3 rounded-xl border bg-card px-4 py-3 text-left shadow-xs">
      <p className={large ? "min-w-0 flex-1 text-[15px] leading-relaxed" : "min-w-0 flex-1 text-[13px] text-muted-foreground"}>{text}</p>
      <Button
        size="icon"
        variant="ghost"
        aria-label={copied ? t("agents.empty.copied") : t("agents.empty.copy_prompt")}
        onClick={() => {
          void navigator.clipboard?.writeText(text).then(() => {
            setCopied(true);
            setTimeout(() => setCopied(false), 1500);
          });
        }}
      >
        {copied ? <CheckIcon /> : <CopyIcon />}
      </Button>
    </div>
  );
}
