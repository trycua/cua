// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { CheckIcon, CopyIcon } from "lucide-react";
import { useState } from "react";
import { Trans } from "react-i18next";

import { useMachines, type Machine } from "@/bridge";
import { Button } from "@/components/ui/button";
import { Segmented } from "@/components/ui/segmented";
import { useT } from "@/i18n";
import { otherMachineCommand, otherMachinePermissions, otherMachinePrompt, otherMachineReload } from "@/lib/other-machine";

type Agent = "claude-code" | "codex" | "hermes" | "openclaw";
const AGENT_NAMES: Record<Agent, string> = {
  "claude-code": "Claude Code",
  codex: "Codex",
  hermes: "Hermes",
  openclaw: "OpenClaw",
};
const AGENTS: { value: Agent; label: string }[] = (Object.keys(AGENT_NAMES) as Agent[]).map((value) => ({ value, label: AGENT_NAMES[value] }));

/** This machine, and the other machines of the account: what Connect names and what it did not touch. */
export function useThisAndOthers(): { here: Machine | undefined; hereName: string; others: string[] } {
  const t = useT();
  const { data: machines } = useMachines();
  const here = machines?.find((m) => m.current);
  return {
    here,
    hereName: here?.name ?? t("agents.other_machine.this_computer"),
    others: (machines ?? []).filter((m) => !m.current && !m.device).map((m) => m.name),
  };
}

/**
 * An agent that runs on another machine uses this one: the host to name, the exact commands to run on
 * that machine, what this machine has to allow, and the reload note (CUA-2644).
 */
export function OtherMachineBlock() {
  const t = useT();
  const { here, hereName } = useThisAndOthers();
  const [agent, setAgent] = useState<Agent>("hermes");
  return (
    <div data-connect-other-machine="" className="px-4 py-3.5">
      <p className="text-xs text-muted-foreground">
        {here?.relayId ? (
          <Trans
            i18nKey="agents.other_machine.intro_with_relay"
            ns="agents"
            values={{ name: hereName, relayId: here.relayId }}
            components={{
              host: <span className="font-medium text-foreground select-text" />,
              space: <code className="font-mono select-text" />,
            }}
          />
        ) : (
          <Trans
            i18nKey="agents.other_machine.intro_setup_first"
            ns="agents"
            values={{ name: hereName }}
            components={{
              host: <span className="font-medium text-foreground select-text" />,
            }}
          />
        )}
      </p>
      <p className="mt-3 mb-2 text-xs font-semibold">{t("agents.other_machine.run_heading")}</p>
      <Segmented aria-label={t("agents.other_machine.agent_label")} value={agent} options={AGENTS} onValueChange={setAgent} />
      <Snippet file={t("agents.other_machine.terminal_label")} text={otherMachineCommand(agent)} />
      <p className="mt-3 mb-2 text-xs font-semibold">{t("agents.other_machine.prompt_heading")}</p>
      <Snippet file={t("agents.other_machine.message_label")} text={otherMachinePrompt(hereName, here?.relayId)} />
      <p className="mt-2 text-xs text-muted-foreground" data-connect-other-permissions="">
        {otherMachinePermissions()}
      </p>
      <p className="mt-1 text-xs text-muted-foreground" data-connect-other-reload="">
        {otherMachineReload()}
      </p>
    </div>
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
        <span className="text-2xs text-muted-foreground">{file}</span>
        <Button size="icon-sm" variant="ghost" aria-label={t("agents.other_machine.copy")} onClick={copy}>
          {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
        </Button>
      </div>
      <pre className="overflow-x-auto px-3 py-2.5 font-mono text-xs leading-[1.55] select-text">{text}</pre>
    </div>
  );
}
