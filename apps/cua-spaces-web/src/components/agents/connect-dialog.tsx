// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { CheckIcon, ChevronRightIcon, CopyIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { Trans } from "react-i18next";

import { isUnsupported, useAgents, type AgentSetupRow } from "@/bridge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogDescription, DialogPopup, DialogTitle } from "@/components/ui/dialog";
import { Segmented } from "@/components/ui/segmented";
import { toast } from "@/components/ui/toast";
import { useT } from "@/i18n";
import { cn } from "@/lib/utils";

import { OtherMachineBlock, useThisAndOthers } from "./other-machine-block";

/**
 * What the cua MCP server is and how an agent gets it: the agents on this
 * machine (`agents.setup`, the SDK's agent setup), one button that sets up
 * every installed one (`agents.configure`, the same as `cua agents setup`),
 * which machine that was and the others it did not touch, "On another
 * machine" (the host to name, the exact commands, the permissions and the
 * reload note for an agent that runs somewhere else), and, under a closed
 * "Advanced", the config entry for doing it by hand. Rows show the agent and
 * its state only; file paths stay in Advanced.
 */

type Manual = "claude-code" | "codex" | "hermes" | "openclaw";

const MANUAL: Record<Manual, { name: string; file: string | null; snippet: string }> = {
  "claude-code": {
    name: "Claude Code",
    file: null,
    snippet: "claude mcp add --scope user cua -- cua mcp",
  },
  codex: {
    name: "Codex",
    file: "~/.codex/config.toml",
    snippet: '[mcp_servers.cua]\ncommand = "cua"\nargs = ["mcp"]',
  },
  hermes: {
    name: "Hermes",
    file: "~/.hermes/config.yaml",
    snippet: "mcp_servers:\n  cua:\n    command: cua\n    args: [mcp]",
  },
  openclaw: {
    name: "OpenClaw",
    file: "~/.openclaw/openclaw.json",
    snippet: '{\n  "mcp": {\n    "servers": {\n      "cua": { "command": "cua", "args": ["mcp"] }\n    }\n  }\n}',
  },
};

const MANUAL_OPTIONS = (Object.keys(MANUAL) as Manual[]).map((value) => ({ value, label: MANUAL[value].name }));

export function ConnectAgentDialog({ open, onOpenChange }: { open: boolean; onOpenChange: (open: boolean) => void }) {
  const t = useT();
  const { agentSetup, configureAgents } = useAgents();
  // Which machine this edits, and the others: Connect never reaches them.
  const { here, hereName, others } = useThisAndOthers();
  const [doneOn, setDoneOn] = useState<string | null>(null);
  const [rows, setRows] = useState<AgentSetupRow[] | null>(null);
  const [detectError, setDetectError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [manual, setManual] = useState<Manual>("claude-code");

  useEffect(() => {
    if (!open) return;
    let live = true;
    setDetectError(null);
    setDoneOn(null);
    agentSetup().then(
      (r) => live && setRows(r),
      (e: unknown) => {
        if (!live) return;
        setRows([]);
        setDetectError(isUnsupported(e) ? null : e instanceof Error ? e.message : String(e));
      },
    );
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  const installed = (rows ?? []).filter((r) => r.installed);
  const pending = installed.filter((r) => !r.configured);
  const setUpAll = () => {
    setBusy(true);
    configureAgents()
      .then((r) => {
        setRows(r);
        setDoneOn(hereName);
        toast(t("agents.connect.setup_done_toast", { computer: hereName }), { description: t("agents.connect.setup_done_description") });
      })
      .catch((e: unknown) => toast(t("agents.connect.setup_failed_toast"), { description: e instanceof Error ? e.message : String(e) }))
      .finally(() => setBusy(false));
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogPopup className="top-[8vh] w-[min(600px,calc(100vw-2rem))] bg-popover">
        <div className="max-h-[84vh] overflow-y-auto px-6 pt-5 pb-6">
          <DialogTitle className="text-[15px] font-semibold">{t("agents.connect.title")}</DialogTitle>
          <DialogDescription className="mt-1.5 text-[13px] leading-relaxed text-muted-foreground">
            <Trans i18nKey="agents.connect.description" ns="agents" components={{ cmd: <code className="font-mono text-xs" /> }} />
          </DialogDescription>

          <section className="mt-5">
            <div className="mb-2 flex items-center justify-between gap-3">
              <h3 className="text-xs font-semibold" data-connect-here="">
                {t("agents.connect.on_computer", { computer: hereName })}
                {here ? <span className="ml-1.5 font-normal text-muted-foreground">{t("agents.connect.this_computer")}</span> : null}
              </h3>
              {rows && rows.length > 0 ? (
                <Button size="sm" variant={pending.length ? "default" : "outline"} disabled={busy || pending.length === 0} onClick={setUpAll}>
                  {busy
                    ? t("agents.connect.setting_up")
                    : pending.length
                      ? t("agents.connect.set_up_count", { count: pending.length })
                      : t("agents.connect.all_set_up")}
                </Button>
              ) : null}
            </div>
            <div className="overflow-hidden rounded-lg border">
              {rows === null ? (
                <p className="px-3 py-3 text-xs text-muted-foreground">{t("agents.connect.looking_for_agents")}</p>
              ) : rows.length === 0 ? (
                <p className="px-3 py-3 text-xs text-muted-foreground">{detectError ?? t("agents.connect.cannot_detect")}</p>
              ) : (
                <ul className="divide-y">
                  {rows.map((r) => (
                    <SetupRow key={r.agent} row={r} />
                  ))}
                </ul>
              )}
            </div>
            {doneOn ? (
              <p className="mt-2 text-xs" data-connect-done="">
                {t("agents.connect.done_on", { computer: doneOn })}{" "}
                {others.length > 0 ? (
                  <span className="text-muted-foreground" data-connect-others="">
                    {t("agents.connect.done_others", { count: others.length, others: others.join(t("agents.connect.list_separator")) })}
                  </span>
                ) : null}
              </p>
            ) : null}
            <p className="mt-2 text-xs text-muted-foreground">
              <Trans
                i18nKey="agents.connect.setup_note"
                ns="agents"
                components={{ setup: <code className="font-mono" />, remove: <code className="font-mono" /> }}
              />
            </p>
          </section>

          <section className="mt-6">
            <h3 className="mb-1 text-xs font-semibold">{t("agents.connect.other_computer_heading")}</h3>
            <div className="-mx-4">
              <OtherMachineBlock />
            </div>
          </section>

          <details className="group mt-6" data-connect-advanced="">
            <summary className="flex cursor-default list-none items-center gap-1 text-[13px] text-muted-foreground outline-none hover:text-foreground focus-visible:text-foreground [&::-webkit-details-marker]:hidden">
              <ChevronRightIcon className="size-3.5 transition-transform group-open:rotate-90" aria-hidden /> {t("agents.connect.advanced")}
            </summary>
            <h3 className="mt-3 mb-2 text-xs font-semibold">{t("agents.connect.add_by_hand")}</h3>
            <Segmented aria-label={t("agents.connect.agent_label")} value={manual} options={MANUAL_OPTIONS} onValueChange={setManual} />
            <Snippet file={MANUAL[manual].file ?? t("agents.connect.manual_terminal_claude")} text={MANUAL[manual].snippet} />
            <p className="mt-2 text-xs text-muted-foreground">
              <Trans i18nKey="agents.connect.full_path_note" ns="agents" components={{ cmd: <code className="font-mono" /> }} />
            </p>
          </details>

          <div className="mt-6 flex justify-end">
            <Button variant="outline" onClick={() => onOpenChange(false)}>
              {t("agents.connect.done")}
            </Button>
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}

function SetupRow({ row }: { row: AgentSetupRow }) {
  const t = useT();
  return (
    <li className="flex items-center gap-3 px-3 py-2">
      <div className="min-w-0 flex-1">
        <div className={cn("text-[13px]", !row.installed && "text-muted-foreground")}>{row.name}</div>
      </div>
      <span className={cn("inline-flex shrink-0 items-center gap-1 text-xs", row.configured ? "text-foreground" : "text-muted-foreground")}>
        {row.configured ? <CheckIcon className="size-3.5 text-success" aria-hidden /> : null}
        {row.configured ? t("agents.connect.status_set_up") : !row.installed ? t("agents.connect.status_not_installed") : t("agents.connect.status_not_set_up")}
      </span>
    </li>
  );
}

function Snippet({ file, text }: { file: string; text: string }) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  const copy = () => {
    void navigator.clipboard?.writeText(text).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    });
  };
  return (
    <div className="mt-2.5 overflow-hidden rounded-lg border bg-muted/40">
      <div className="flex h-8 items-center justify-between border-b pr-1 pl-3">
        <span className="font-mono text-2xs text-muted-foreground">{file}</span>
        <Button size="icon-sm" variant="ghost" aria-label={t("agents.connect.copy")} onClick={copy}>
          {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
        </Button>
      </div>
      <pre className="overflow-x-auto px-3 py-2.5 font-mono text-xs leading-[1.55]">{text}</pre>
    </div>
  );
}
