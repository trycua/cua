// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { ArrowLeftIcon, BotIcon, KeyRoundIcon, SettingsIcon } from "lucide-react";
import { useEffect, useState } from "react";

import {
  isUnsupported,
  useAgentDetail,
  useAgents,
  useConnections,
  useAgentTimeline,
  useFeatureRecorded,
  useSession,
  type AgentRunStatus,
  type AgentRunSummary,
  type AgentState,
  type AgentsData,
  type AgentSummary,
  type AgentTab,
  type AgentTimeline,
  type ConnectionRowView,
  type ConnectionsHook,
} from "@/bridge";
import { AgentPanel } from "@/components/agents/agent-panels";
import { AgentsEmpty } from "@/components/agents/agents-empty";
import { HarnessMark } from "@/components/agents/harness-mark";
import { Timeline } from "@/components/agents/timeline";
import { EmptyState, PageHeader } from "@/components/page";
import { Button } from "@/components/ui/button";
import { toast } from "@/components/ui/toast";
import { t as tr, useT } from "@/i18n";
import { agentTone, isWaiting, resolveSelection, runTone, spaceLabel, type AgentsSelection, type Tone } from "@/lib/agents";
import { needsAgentKey } from "@/lib/agent-keys";
import { relativeTime, cn } from "@/lib/utils";
import { thisComputerLabel } from "@/lib/host-labels";

const agentStateLabel = (t: typeof tr, state: AgentState): string =>
  ({
    running: t("agents.state.running"),
    paused: t("agents.state.paused"),
    idle: t("agents.state.idle"),
  })[state];

const runStatusLabel = (t: typeof tr, status: AgentRunStatus): string =>
  ({
    running: t("agents.run_status.running"),
    idle: t("agents.run_status.idle"),
    failed: t("agents.run_status.failed"),
    crashed: t("agents.run_status.crashed"),
    unknown: t("agents.run_status.unknown"),
  })[status];

export const Route = createFileRoute("/agents/all")({
  component: AgentsPage,
  validateSearch: (s: Record<string, unknown>): AgentsSelection => ({
    agent: typeof s.agent === "string" ? s.agent : undefined,
    space: typeof s.space === "string" ? s.space : undefined,
    run: typeof s.run === "string" ? s.run : undefined,
  }),
});

/** Settings → Connections, where agents get their provider keys. */
function AgentKeysLink({ size }: { size?: "sm" }) {
  const t = useT();
  return (
    <Button variant="outline" size={size} render={<Link to="/settings/connections" />} data-agent-keys-link>
      <KeyRoundIcon /> {t("agents.all.add_provider_key")}
    </Button>
  );
}

/** Re-renders every `ms` so ages stay current. */
function useNow(ms = 30_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), ms);
    return () => clearInterval(t);
  }, [ms]);
  return now;
}

/** Settings, Connections: where Cua is switched on for each coding app. */
function ConnectedAppsLink() {
  const t = useT();
  const navigate = useNavigate();
  return (
    <Button variant="outline" onClick={() => void navigate({ to: "/settings/connections" as "/settings" })} data-connected-apps-link>
      <SettingsIcon /> {t("agents.all.connectors")}
    </Button>
  );
}

function AgentsPage() {
  const t = useT();
  const search = Route.useSearch();
  const navigate = useNavigate({ from: "/agents/all" });
  const { data, isLoading, error } = useAgents();
  const connections = useConnections();
  useFeatureRecorded("agents_page_open");
  // The page opens on the overview; a run or an agent opens its own view.
  const opened = Boolean(search.agent || (search.run && search.space));
  const selected = resolveSelection(data, search);
  const select = (next: AgentsSelection) => void navigate({ search: next, replace: false });
  const empty = data !== undefined && data.agents.length === 0 && data.runs.length === 0;
  const detail = opened && (selected.ref || selected.agent);

  return (
    <div className="h-full scroll-y-stable">
      <div className="mx-auto flex min-h-full w-full max-w-5xl flex-col px-8 pt-8 pb-16">
        {detail ? (
          <div className="flex min-h-0 flex-1 flex-col" data-agent-view>
            <Button variant="ghost" size="sm" className="mb-4 -ml-2 self-start" onClick={() => select({})} data-agents-back>
              <ArrowLeftIcon /> {t("agents.all.back")}
            </Button>
            <div className="flex min-h-[28rem] flex-1 flex-col overflow-hidden rounded-xl border bg-card shadow-xs">
              <AgentDetail
                key={selected.ref ? `${selected.ref.spaceId}/${selected.ref.runId}` : selected.agent?.name}
                agent={selected.agent}
                run={selected.run}
                runRef={selected.ref}
              />
            </div>
          </div>
        ) : (
          <>
            <PageHeader title={t("agents.all.title")} description={t("agents.all.description")} actions={<ConnectedAppsLink />} />
            {error ? (
              <EmptyState
                icon={<BotIcon />}
                title={isUnsupported(error) ? t("agents.all.unsupported_title") : t("agents.all.load_failed_title")}
                action={<AgentKeysLink />}
              >
                {isUnsupported(error) ? t("agents.all.unsupported_body") : error.message}
              </EmptyState>
            ) : isLoading && !data ? null : empty ? (
              <AgentsEmpty />
            ) : data ? (
              <Overview data={data} onSelect={select} connections={connections} />
            ) : null}
          </>
        )}
      </div>
    </div>
  );
}

/* ---- The overview ---------------------------------------------------------- */

function Overview({ data, onSelect, connections }: { data: AgentsData; onSelect: (s: AgentsSelection) => void; connections: ConnectionsHook }) {
  const t = useT();
  const now = useNow();
  const navigate = useNavigate();
  const waiting = data.runs.filter(isWaiting);
  const openSpace = (spaceId: string) => void navigate({ to: "/spaces/$spaceId", params: { spaceId } });
  return (
    <div className="flex flex-col gap-8">
      {waiting.length > 0 ? (
        <Block title={t("agents.all.section_waiting")} count={waiting.length} id="waiting">
          {waiting.map((r) => (
            <div key={`${r.spaceId}/${r.runId}`} data-waiting-run={r.runId} className="flex min-h-12 items-center gap-3 px-4 py-3">
              <HarnessMark agent={r.agent} name={r.harnessName} />
              <div className="min-w-0 flex-1">
                <div className="truncate text-[14px] font-medium">{r.needsYou!.title}</div>
                <div className="truncate text-[13px] text-muted-foreground">{r.needsYou!.detail}</div>
              </div>
              <Button onClick={() => openSpace(r.spaceId)} data-waiting-open>
                {t("agents.all.open_space")}
              </Button>
            </div>
          ))}
        </Block>
      ) : null}

      {connections.rows.length > 0 ? (
        <Block title={t("agents.all.section_on_computer", { computer: thisComputerLabel() })} count={connections.rows.length} id="connections">
          {connections.rows.map((c) => (
            <ConnectionListRow
              key={c.id}
              row={c}
              busy={connections.busy === c.id}
              note={connections.notes[c.id] ?? null}
              onAct={(a) => (a === "connect" ? void navigate({ to: "/settings/connections", search: { app: c.id } }) : void connections.act(c.id, a))}
            />
          ))}
        </Block>
      ) : null}

      {data.canList && data.agents.length > 0 ? (
        <Block title={t("agents.all.section_running")} count={data.agents.length} id="running">
          {data.agents.map((a) => (
            <button
              key={a.name}
              type="button"
              data-agent-row={a.name}
              onClick={() => onSelect({ agent: a.name })}
              className="flex min-h-12 w-full cursor-default items-center gap-3 px-4 py-3 text-left outline-none transition-colors hover:bg-foreground/[0.04] focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:ring-inset"
            >
              <HarnessMark agent={a.harness} name={a.harnessName} />
              <span className="min-w-0 flex-1">
                <span data-row-title className="block truncate text-[14px] font-medium">
                  {a.name}
                </span>
                <span data-row-detail className="block truncate text-[13px] text-muted-foreground">
                  {a.detail}
                </span>
              </span>
              <span data-row-state className="inline-flex shrink-0 items-center gap-1.5 text-[13px] text-muted-foreground">
                <StatusDot tone={agentTone(a.state)} />
                {agentStateLabel(t, a.state)}
              </span>
              <span
                className="w-24 shrink-0 text-right text-[13px] text-muted-foreground"
                title={a.lastActivityMs ? t("agents.all.last_saved", { when: relativeTime(a.lastActivityMs, now) }) : undefined}
              >
                {a.state === "running" ? t("agents.all.now") : a.lastActivityMs ? relativeTime(a.lastActivityMs, now) : ""}
              </span>
            </button>
          ))}
        </Block>
      ) : null}

      <Block title={t("agents.all.section_recent_runs")} count={data.runs.length} id="runs" empty={data.runs.length === 0 ? t("agents.all.no_runs") : null}>
        {data.runs.length > 0 ? (
          <div role="table" aria-label={t("agents.all.section_recent_runs")}>
            <div
              role="row"
              className="grid min-h-12 grid-cols-[minmax(0,3fr)_minmax(0,2fr)_8rem_7rem_6rem] items-center gap-4 px-4 text-[13px] text-muted-foreground"
            >
              <span role="columnheader">{t("agents.all.col_what")}</span>
              <span role="columnheader">{t("agents.all.col_space")}</span>
              <span role="columnheader">{t("agents.all.col_status")}</span>
              <span role="columnheader">{t("agents.all.col_started")}</span>
              <span role="columnheader" />
            </div>
            {data.runs.map((r) => {
              const live = r.status === "running";
              const needs = isWaiting(r);
              return (
                <div
                  key={`${r.spaceId}/${r.runId}`}
                  role="row"
                  data-run-row={r.runId}
                  className="grid min-h-12 grid-cols-[minmax(0,3fr)_minmax(0,2fr)_8rem_7rem_6rem] items-center gap-4 border-t px-4 py-2"
                >
                  <div role="cell" className="flex min-w-0 items-center gap-3">
                    <HarnessMark agent={r.agent} name={r.harnessName} />
                    <span className="min-w-0">
                      <span data-row-title className="block truncate text-[14px] font-medium">
                        {r.summary || r.harnessName}
                      </span>
                      <span data-row-detail className="block truncate text-[13px] text-muted-foreground">
                        {r.agentName ? t("agents.all.agent_and_harness", { agent: r.agentName, harness: r.harnessName }) : r.harnessName}
                      </span>
                    </span>
                  </div>
                  <div role="cell" className="min-w-0 truncate text-[13px]">
                    {spaceLabel(r.spaceName)}
                  </div>
                  <div role="cell" data-row-state className="inline-flex items-center gap-1.5 text-[13px]">
                    <StatusDot tone={needs ? "paused" : runTone(r.status)} />
                    {needs ? t("agents.all.needs_you") : runStatusLabel(t, r.status)}
                  </div>
                  <div role="cell" className="text-[13px] text-muted-foreground" title={r.startedMs ? relativeTime(r.startedMs, now) : undefined}>
                    {live ? t("agents.all.now") : r.startedMs ? relativeTime(r.startedMs, now) : ""}
                  </div>
                  <div role="cell" className="flex justify-end">
                    {needs ? (
                      <Button size="sm" onClick={() => openSpace(r.spaceId)}>
                        {t("agents.all.open_space")}
                      </Button>
                    ) : (
                      <Button size="sm" variant="outline" data-run-open onClick={() => onSelect({ space: r.spaceId, run: r.runId })}>
                        {live ? t("agents.all.watch") : t("agents.all.replay")}
                      </Button>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        ) : null}
      </Block>
      {data.unread.length ? (
        <div className="space-y-1">
          {data.unread.map((u) => (
            <p key={u.spaceId} className="text-xs text-muted-foreground">
              {t("agents.all.unread_space", { space: spaceLabel(u.spaceName), message: u.message })}
            </p>
          ))}
        </div>
      ) : null}
    </div>
  );
}

/** A titled card: 32px between blocks, rows of at least 48px inside. */
/** An agent on This Mac: whether it is really connected, and its one button. */
function ConnectionListRow({ row, busy, note, onAct }: { row: ConnectionRowView; busy: boolean; note: string | null; onAct: (action: string) => void }) {
  const tone: Tone = row.state === "connected" ? "live" : row.problem ? "problem" : "quiet";
  return (
    <div data-connection-row={row.id} data-connection-state={row.state} className="flex min-h-12 items-center gap-3 px-4 py-3">
      <HarnessMark agent={row.id} name={row.name} />
      <div className="min-w-0 flex-1">
        <div className="flex items-baseline gap-2">
          <span className="min-w-0 flex-1 truncate text-[14px] font-medium">{row.name}</span>
          {row.detail ? <span className="shrink-0 text-xs tabular-nums text-muted-foreground">{row.detail}</span> : null}
        </div>
        <div className={cn("mt-0.5 flex items-center gap-1.5 text-[13px]", row.problem ? "text-destructive" : "text-muted-foreground")} data-connection-label>
          {row.problem ? null : <StatusDot tone={tone} />}
          <span className="min-w-0 truncate">{row.label}</span>
        </div>
        {row.signIn ? <div className="mt-0.5 text-xs text-muted-foreground">{row.signIn}</div> : null}
        {note ? (
          <div className="mt-0.5 text-xs text-muted-foreground" data-connection-note>
            {note}
          </div>
        ) : null}
      </div>
      {row.action ? (
        <Button size="sm" variant="outline" className="shrink-0" disabled={busy} onClick={() => onAct(row.action!.id)} data-connection-action={row.action.id}>
          {busy ? "…" : row.action.label}
        </Button>
      ) : null}
    </div>
  );
}

function Block({ title, count, id, children, empty }: { title: string; count: number; id: string; children?: React.ReactNode; empty?: string | null }) {
  return (
    <section data-agents-section={id}>
      <h2 className="mb-3 flex items-center gap-2 text-[15px] font-semibold">
        {title}
        <span className="text-[13px] font-normal tabular-nums text-muted-foreground">{count}</span>
      </h2>
      <div className="divide-y overflow-hidden rounded-xl border bg-card shadow-xs">
        {empty ? <p className="px-4 py-3 text-[13px] text-muted-foreground">{empty}</p> : children}
      </div>
    </section>
  );
}

const TONE_DOT: Record<Tone, string> = {
  live: "bg-success",
  quiet: "bg-muted-foreground/40",
  paused: "bg-warning",
  problem: "bg-destructive",
};

function StatusDot({ tone, className }: { tone: Tone; className?: string }) {
  return (
    <span className={cn("relative inline-flex size-1.5 shrink-0 rounded-full", TONE_DOT[tone], className)} aria-hidden>
      {tone === "live" ? <span className="absolute inset-0 animate-ping rounded-full bg-success/60" /> : null}
    </span>
  );
}

/* ---- The detail ------------------------------------------------------------- */

function AgentDetail({ agent, run, runRef }: { agent: AgentSummary | null; run: AgentRunSummary | null; runRef: { spaceId: string; runId: string } | null }) {
  const t = useT();
  const { pauseAgent, resumeAgent } = useAgents();
  const { openExternal } = useSession();
  const timeline = useAgentTimeline(runRef);
  const detail = useAgentDetail(agent?.record ?? null);
  const now = useNow();
  const [busy, setBusy] = useState(false);
  // The run's conversation, or one of the core's tabs (Memory, Routines, Access).
  const [pane, setPane] = useState<"run" | AgentTab>("run");

  const harness = agent?.harnessName ?? run?.harnessName ?? "";
  const space = spaceLabel(agent?.spaceName ?? run?.spaceName ?? "");
  const status = timeline.status ?? run?.status ?? null;
  const title = agent?.name ?? run?.summary ?? harness;
  const turn = Math.max(run?.turn ?? 0, timeline.items[timeline.items.length - 1]?.turn ?? 0);
  const subtitle = [
    t("agents.detail.harness_in_space", { harness, space }),
    agent && run?.summary ? run.summary : null,
    turn ? t("agents.detail.turn", { turn }) : null,
    run?.startedMs ? t("agents.detail.started", { when: relativeTime(run.startedMs, now) }) : null,
  ]
    .filter(Boolean)
    .join(" · ");

  const act = () => {
    if (!agent) return;
    setBusy(true);
    (agent.state === "paused" ? resumeAgent(agent.name) : pauseAgent(agent.name))
      .catch((e: unknown) =>
        toast(agent.state === "paused" ? t("agents.detail.resume_failed", { name: agent.name }) : t("agents.detail.pause_failed", { name: agent.name }), {
          description: e instanceof Error ? e.message : String(e),
        }),
      )
      .finally(() => setBusy(false));
  };

  return (
    <>
      <header className="flex items-center gap-3 border-b bg-card px-5 py-3">
        <HarnessMark agent={agent?.harness ?? run?.agent ?? ""} name={harness} large />
        <div className="min-w-0 flex-1">
          <h2 className="truncate text-[14px] font-semibold">{title}</h2>
          <p className="truncate text-xs text-muted-foreground" title={subtitle}>
            {subtitle}
          </p>
        </div>
        {agent ? (
          <span className="inline-flex shrink-0 items-center gap-1.5 text-xs text-muted-foreground">
            <StatusDot tone={agentTone(agent.state)} />
            {agentStateLabel(t, agent.state)}
          </span>
        ) : status ? (
          <span className="inline-flex shrink-0 items-center gap-1.5 text-xs text-muted-foreground">
            <StatusDot tone={runTone(status)} />
            {runStatusLabel(t, status)}
          </span>
        ) : null}
        {agent ? (
          <Button size="sm" variant="outline" disabled={busy} onClick={act}>
            {busy
              ? agent.state === "paused"
                ? t("agents.detail.resuming")
                : t("agents.detail.pausing")
              : agent.state === "paused"
                ? t("agents.detail.resume")
                : t("agents.detail.pause")}
          </Button>
        ) : null}
      </header>
      {agent?.lastError ? (
        <div className="flex items-center gap-3 border-b bg-destructive/5 px-5 py-2" data-agent-last-error>
          <p className="min-w-0 flex-1 text-xs text-destructive">{agent.lastError}</p>
          {needsAgentKey(agent.lastError) ? <AgentKeysLink size="sm" /> : null}
        </div>
      ) : null}
      {detail.view ? (
        <AgentTabs
          tabs={[{ tab: "run", label: t("agents.detail.tab_conversation") }, ...detail.view.tabs]}
          selected={pane}
          onSelect={(tab) => {
            setPane(tab);
            if (tab !== "run") detail.act({ type: "set-tab", tab });
          }}
        />
      ) : null}
      {pane !== "run" && detail.view ? (
        <AgentPanel tab={pane} detail={detail} />
      ) : (
        <DetailBody agent={agent} run={run} hasRun={runRef !== null} timeline={timeline} onOpenLink={(url) => void openExternal(url)} />
      )}
    </>
  );
}

function AgentTabs({
  tabs,
  selected,
  onSelect,
}: {
  tabs: { tab: "run" | AgentTab; label: string }[];
  selected: "run" | AgentTab;
  onSelect: (tab: "run" | AgentTab) => void;
}) {
  const t = useT();
  return (
    <div role="tablist" aria-label={t("agents.detail.tabs_label")} className="flex shrink-0 gap-1 border-b bg-card px-4">
      {tabs.map((item) => (
        <button
          key={item.tab}
          type="button"
          role="tab"
          aria-selected={selected === item.tab}
          onClick={() => onSelect(item.tab)}
          data-agent-tab={item.tab}
          className={cn(
            "-mb-px cursor-default border-b-2 border-transparent px-2 py-2 text-xs font-medium text-muted-foreground outline-none transition-colors hover:text-foreground focus-visible:text-foreground",
            selected === item.tab && "border-foreground text-foreground",
          )}
        >
          {item.label}
        </button>
      ))}
    </div>
  );
}

function DetailBody({
  agent,
  run,
  hasRun,
  timeline,
  onOpenLink,
}: {
  agent: AgentSummary | null;
  run: AgentRunSummary | null;
  hasRun: boolean;
  timeline: AgentTimeline;
  onOpenLink: (url: string) => void;
}) {
  const t = useT();
  if (!hasRun) {
    return (
      <Centered title={agent?.state === "paused" ? t("agents.detail.paused_title", { name: agent.name }) : t("agents.detail.no_runs_title")}>
        {agent?.state === "paused"
          ? t("agents.detail.paused_body", { space: spaceLabel(agent.spaceName) })
          : agent?.name
            ? t("agents.detail.no_runs_body_named", { name: agent.name })
            : t("agents.detail.no_runs_body")}
      </Centered>
    );
  }
  if (timeline.unsupported) {
    return (
      <Centered title={t("agents.detail.unsupported_title")}>
        {run?.reason ? t("agents.detail.unsupported_body_reason", { status: run.status, reason: run.reason }) : t("agents.detail.unsupported_body")}
      </Centered>
    );
  }
  if (timeline.error && timeline.items.length === 0) {
    return <Centered title={t("agents.detail.read_failed_title")}>{timeline.error.message}</Centered>;
  }
  if (timeline.isLoading && timeline.items.length === 0) return <div className="flex-1" />;
  return <Timeline className="flex-1" timeline={timeline} onOpenLink={onOpenLink} footer={<RunFooter timeline={timeline} run={run} />} />;
}

function RunFooter({ timeline, run }: { timeline: AgentTimeline; run: AgentRunSummary | null }) {
  const t = useT();
  const status = timeline.status ?? run?.status;
  if (status === "running") {
    const doing =
      timeline.phase === "responding"
        ? t("agents.detail.phase_writing")
        : timeline.phase === "tool"
          ? t("agents.detail.phase_using_tools")
          : t("agents.detail.phase_working");
    return (
      <p className="flex items-center gap-2 text-xs text-muted-foreground" role="status">
        <StatusDot tone="live" />
        {doing}
      </p>
    );
  }
  if (status === "failed" || status === "crashed") {
    const statusLabel = runStatusLabel(t, status);
    return (
      <p className="text-xs text-destructive" role="status">
        {run?.reason ? t("agents.detail.status_with_reason", { status: statusLabel, reason: run.reason }) : statusLabel}
      </p>
    );
  }
  if (status === "idle") {
    return <p className="text-xs text-muted-foreground">{t("agents.detail.waiting_followup")}</p>;
  }
  return null;
}

function Centered({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <div className="flex flex-1 flex-col items-center justify-center px-8 text-center">
      <h3 className="text-[14px] font-semibold">{title}</h3>
      <p className="mt-1.5 max-w-sm text-[13px] text-muted-foreground">{children}</p>
    </div>
  );
}
