// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The Agents tab as a chat (CUA-2266, agents-tab storyboard pp. 15–25).
 * Left: Needs you pinned, then every agent with its live status line,
 * owner badge and unread count. Middle: the DM, the part of the agent's
 * Space thread(s) between you and it; sending is an @mention task in that
 * Space, and the composer says which Space and that members see it.
 */

import { Link, useNavigate } from "@tanstack/react-router";
import { ArrowUpRightIcon, EyeIcon, InfoIcon, LockIcon, MonitorPlayIcon, PlusIcon, XIcon } from "lucide-react";
import { useEffect, useLayoutEffect, useMemo, useRef, type ReactNode } from "react";
import { Trans } from "react-i18next";

import { useAgentDm, useBridge, type AgentChat, type AgentChatSpace, type ChatNeed, type DmItem, type ThreadAttachment, type ThreadEntry } from "@/bridge";
import { AskComposer } from "@/components/ask-first/use-ask-composer";
import { OsIcon } from "@/components/os-icon";
import { AgentTile } from "@/components/space-thread/avatar";
import { Composer } from "@/components/space-thread/composer";
import { AiTag, holdersName, ProvenanceCard } from "@/components/space-thread/identity";
import { HARNESSES } from "@/components/space-thread/harness-marks";
import { buildRoster, type Roster } from "@/components/space-thread/roster";
import { ThreadItemView } from "@/components/space-thread/thread-view";
import { Button } from "@/components/ui/button";
import { Dialog, DialogPopup, DialogTitle } from "@/components/ui/dialog";
import { toast } from "@/components/ui/toast";
import { t as tr, useT } from "@/i18n";
import { cn } from "@/lib/utils";

const TONE: Record<AgentChat["tone"], string> = {
  you: "bg-warning",
  working: "bg-success",
  failed: "bg-destructive",
  idle: "bg-muted-foreground/40",
  asleep: "bg-muted-foreground/40",
  "not-connected": "bg-warning",
  creating: "bg-brand",
  stopped: "bg-muted-foreground/40",
};

/** The owner as the list says it: nothing for your own agents, "Grace's" for a teammate's. */
export function ownerWord(chat: AgentChat, me: string | null, translate: typeof tr = tr): string | null {
  const o = chat.identity?.owner;
  if (!o) return null;
  return me && o.id === me ? null : translate("agents.chat.owner_possessive", { name: o.name });
}

const ago = (ms: number, now: number, translate: typeof tr = tr) => {
  if (!ms) return "";
  const m = Math.max(0, Math.round((now - ms) / 60_000));
  if (m < 60) return translate("agents.chat.ago_minutes", { count: Math.max(1, m) });
  const h = Math.round(m / 60);
  return h < 24 ? translate("agents.chat.ago_hours", { count: h }) : translate("agents.chat.ago_days", { count: Math.round(h / 24) });
};

/* ------------------------------------------------------------------ list */

/** "@ada which branch…" reads "Which branch…" in Needs you: the mention is you. */
export function needText(t: string): string {
  const s = t.replace(/^(\s*@[\w.-]+[,:]?\s+)+/, "").replace(/`/g, "");
  return s.charAt(0).toUpperCase() + s.slice(1);
}

export function AgentList({
  chats: known,
  me,
  selected,
  onSelect,
  onOpenRun,
  onAction,
  onRemove,
  onClearRuns,
  onNew,
  now,
  loading = 0,
}: {
  /** null while nothing is known yet: the list says nothing rather than "No agents yet". */
  chats: AgentChat[] | null;
  me: string | null;
  selected: string | null;
  onSelect: (key: string) => void;
  /** A run that hasn't started: its Space's thread. */
  onOpenRun?: (chat: AgentChat) => void;
  /** Its Connect or Try again. */
  onAction?: (chat: AgentChat) => void;
  /** Takes a run that hasn't started out of the list (only its record; no agent or thread is touched). */
  onRemove?: (chat: AgentChat) => void;
  /** Takes all of them out. */
  onClearRuns?: () => void;
  onNew: () => void;
  now: number;
  /** Spaces still answering: the list draws what is known and says so quietly. */
  loading?: number;
}) {
  const t = useT();
  const chats = known ?? [];
  const needs = chats.flatMap((c) => c.needsYou.map((n) => ({ n, c }))).sort((a, b) => b.n.tsMs - a.n.tsMs);
  // Runs that haven't started (being made, not connected, failed): their own section, in the core's order.
  const runs = chats.filter((c) => c.kind === "attempt");
  const running = chats.filter((c) => c.kind === "agent" && (c.tone === "you" || c.tone === "working"));
  const others = chats.filter((c) => c.kind === "agent" && c.tone !== "you" && c.tone !== "working");
  return (
    <aside data-agent-list="" className="flex w-72 shrink-0 flex-col bg-chrome">
      <div className="flex h-14 items-center justify-between pr-3 pl-5">
        <h1 className="text-[17px] font-semibold">{t("agents.chat.title")}</h1>
        <Button size="sm" variant="outline" data-new-agent="" onClick={onNew}>
          <PlusIcon className="size-3.5" />
          {t("agents.chat.new_agent")}
        </Button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-3 pb-3">
        {known !== null && chats.length === 0 ? <p className="px-2 text-xs text-muted-foreground">{t("agents.chat.empty")}</p> : null}
        {needs.length ? (
          <Section id="Needs you" title={t("agents.chat.section_needs_you")} count={needs.length}>
            {needs.map(({ n, c }) => (
              <button
                key={`${n.spaceId}#${n.seq}`}
                type="button"
                data-needs-you={n.kind}
                onClick={() => onSelect(c.key)}
                className="flex w-full cursor-default items-center gap-2.5 rounded-lg px-2 py-1.5 text-left outline-none hover:bg-accent focus-visible:bg-accent"
              >
                <span aria-hidden className="size-1.5 shrink-0 rounded-full bg-warning" />
                <span className="min-w-0 flex-1">
                  <span className="block truncate text-[13px]">{needText(n.text)}</span>
                  <span className="block truncate text-[11px] text-muted-foreground">{c.label}</span>
                </span>
                <span className="shrink-0 text-[11px] text-muted-foreground tabular-nums">{ago(n.tsMs, now, t)}</span>
              </button>
            ))}
          </Section>
        ) : null}
        {runs.length ? (
          <Section
            id="Not started"
            title={t("agents.chat.section_not_started")}
            count={runs.length}
            action={
              onClearRuns ? (
                <button
                  type="button"
                  data-runs-clear=""
                  aria-label={t("agents.chat.clear_not_started_aria")}
                  onClick={onClearRuns}
                  className="ml-auto cursor-default rounded-lg px-1 text-xs font-normal text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60"
                >
                  {t("agents.chat.clear_all")}
                </button>
              ) : null
            }
          >
            {runs.map((c) => (
              <AgentRow
                key={c.key}
                chat={c}
                me={me}
                selected={false}
                onSelect={() => onOpenRun?.(c)}
                onAction={onAction ? () => onAction(c) : undefined}
                onRemove={onRemove ? () => onRemove(c) : undefined}
                now={now}
              />
            ))}
          </Section>
        ) : null}
        {running.length ? (
          <Section id="Running" title={t("agents.chat.section_running")} count={running.length}>
            {running.map((c) => (
              <AgentRow
                key={c.key}
                chat={c}
                me={me}
                selected={selected === c.key}
                onSelect={() => (c.kind === "attempt" ? onOpenRun?.(c) : onSelect(c.key))}
                onAction={onAction ? () => onAction(c) : undefined}
                now={now}
              />
            ))}
          </Section>
        ) : null}
        {others.length ? (
          <Section
            id={running.length ? "Others" : "Agents"}
            title={running.length ? t("agents.chat.section_others") : t("agents.chat.section_agents")}
            count={others.length}
          >
            {others.map((c) => (
              <AgentRow
                key={c.key}
                chat={c}
                me={me}
                selected={selected === c.key}
                onSelect={() => (c.kind === "attempt" ? onOpenRun?.(c) : onSelect(c.key))}
                onAction={onAction ? () => onAction(c) : undefined}
                now={now}
              />
            ))}
          </Section>
        ) : null}
        {loading > 0 ? (
          <p data-agents-loading={loading} role="status" className="px-2 pt-3 text-xs text-muted-foreground">
            {t("agents.chat.checking_spaces", { count: loading })}
          </p>
        ) : null}
      </div>
      <div className="shrink-0 px-5 pb-3">
        <Link to="/agents/all" data-agents-show-all="" className="text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:underline">
          {t("agents.chat.all_agents_and_runs")}
        </Link>
      </div>
    </aside>
  );
}

function Section({ id, title, count, action, children }: { id: string; title: string; count: number; action?: ReactNode; children: ReactNode }) {
  return (
    <section className="mt-2 first:mt-0" data-agent-section={id}>
      <h2 className="flex items-center gap-2 px-2 pt-2 pb-1 text-xs font-medium text-muted-foreground">
        {title} <span className="tabular-nums">{count}</span>
        {action}
      </h2>
      {children}
    </section>
  );
}

function AgentRow({
  chat: c,
  me,
  selected,
  onSelect,
  onAction,
  onRemove,
  now,
}: {
  chat: AgentChat;
  me: string | null;
  selected: boolean;
  onSelect: () => void;
  onAction?: () => void;
  onRemove?: () => void;
  now: number;
}) {
  const t = useT();
  const owner = ownerWord(c, me, t);
  if (c.kind === "attempt") {
    // A run that hasn't started: its job and why, the step that moves it on, and its Space's thread on click.
    return (
      <div data-chat={c.key} data-chat-tone={c.tone} data-chat-run="" className="group flex w-full items-center gap-2 rounded-lg px-2 py-2 hover:bg-accent">
        <button
          type="button"
          onClick={onSelect}
          className="flex min-w-0 flex-1 cursor-default items-center gap-2.5 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring/60"
        >
          <AgentTile harness={c.harness} name={c.label} px={28} surface="chrome" />
          <span className="min-w-0 flex-1">
            <span className="flex items-center gap-1.5">
              <span className="truncate text-[13px] font-semibold">{c.job ?? c.label}</span>
              <span className="ml-auto shrink-0 text-[11px] text-muted-foreground tabular-nums">{ago(c.lastMs, now, t)}</span>
            </span>
            <span className="flex items-center gap-1.5">
              <span aria-hidden className={cn("size-1.5 shrink-0 rounded-full", TONE[c.tone])} />
              <span data-chat-line="" className="min-w-0 flex-1 truncate text-[11.5px] text-muted-foreground">
                {c.line}
              </span>
            </span>
          </span>
        </button>
        {c.action && onAction ? (
          <Button size="sm" variant="outline" className="h-7 shrink-0 px-2 text-xs" data-chat-action={c.action.id} onClick={onAction}>
            {c.action.id === "connect" ? t("agents.chat.connect") : c.action.label}
          </Button>
        ) : null}
        {onRemove ? (
          <button
            type="button"
            data-chat-remove=""
            aria-label={t("agents.chat.remove_from_list_aria", { name: c.job ?? c.label })}
            title={t("agents.chat.remove_from_list")}
            onClick={onRemove}
            className="inline-flex size-6 shrink-0 cursor-default items-center justify-center rounded-lg text-muted-foreground opacity-0 outline-none group-focus-within:opacity-100 group-hover:opacity-100 hover:bg-foreground/[0.08] hover:text-foreground focus-visible:opacity-100 focus-visible:ring-2 focus-visible:ring-ring/60"
          >
            <XIcon className="size-3.5" />
          </button>
        ) : null}
      </div>
    );
  }
  return (
    <button
      type="button"
      data-chat={c.key}
      data-chat-tone={c.tone}
      aria-current={selected ? "true" : undefined}
      onClick={onSelect}
      className={cn(
        "flex w-full cursor-default items-center gap-2.5 rounded-lg px-2 py-2 text-left outline-none hover:bg-accent focus-visible:bg-accent",
        selected && "bg-accent",
      )}
    >
      <AgentTile harness={c.harness} icon={c.identity?.icon} owner={c.identity?.owner} name={c.label} px={28} dim={c.tone === "asleep"} surface="chrome" />
      <span className="min-w-0 flex-1">
        <span className="flex items-center gap-1.5">
          <span className="truncate text-[13px] font-semibold">{c.label}</span>
          <AiTag />
          {owner ? <span className="shrink-0 truncate text-[11.5px] text-muted-foreground">{owner}</span> : null}
          <span className="ml-auto shrink-0 text-[11px] text-muted-foreground tabular-nums">{ago(c.lastMs, now, t)}</span>
        </span>
        <span className="flex items-center gap-1.5">
          <span aria-hidden className={cn("size-1.5 shrink-0 rounded-full", TONE[c.tone])} />
          <span data-chat-line="" className="min-w-0 flex-1 truncate text-[11.5px] text-muted-foreground">
            {c.line}
          </span>
          {c.unread ? (
            <span
              data-chat-unread={c.unread}
              className="inline-flex h-4 min-w-4 shrink-0 items-center justify-center rounded-full bg-brand px-1 text-[10px] font-semibold text-white tabular-nums"
            >
              {c.unread}
            </span>
          ) : null}
        </span>
      </span>
    </button>
  );
}

/* -------------------------------------------------------------------- DM */

/** The roster of one Space's DM (its authors and @handles). */
function useRosters(chat: AgentChat, entries: Record<string, ThreadEntry[]>, me: string | null, identity: string | null) {
  const t = useT();
  return useMemo(() => {
    const out: Record<string, Roster> = {};
    for (const s of chat.spaces)
      out[s.spaceId] = buildRoster({
        members: [s.member],
        shares: [],
        entries: entries[s.spaceId] ?? [],
        me,
        identity,
        role: s.role,
        harnessName: (h) => HARNESSES.find((x) => x.id === h)?.name ?? h,
        t,
      });
    return out;
  }, [chat, entries, me, identity, t]);
}

export function AgentDmView({ chat, identity, onInfo, me }: { chat: AgentChat; identity: string | null; onInfo: () => void; me: string | null }) {
  const t = useT();
  const { data } = useBridge();
  const navigate = useNavigate();
  const dm = useAgentDm(chat, null);
  const rosters = useRosters(chat, dm.entries, dm.me ?? me, identity);
  // Each agent in each Space is its own entry: it has one place, and a message goes there.
  const shown = chat.spaces;
  const to = chat.spaces[0]!;
  const working = shown.find((s) => s.member.status === "working" || s.member.status === "claimed");
  const owner = ownerWord(chat, dm.me ?? me, t);
  const openSpace = (id: string) => void navigate({ to: "/spaces/$spaceId", params: { spaceId: id } });
  const openAttachment = (a: ThreadAttachment) =>
    void data
      ?.call("volume.reveal", { path: a.path })
      .catch((e: unknown) =>
        toast(t("agents.chat.reveal_failed", { name: a.name }), { description: e instanceof Error ? e.message : String(e), type: "error" }),
      );
  const ref = useRef<HTMLDivElement | null>(null);
  const lastKey = dm.items.length ? `${dm.items[dm.items.length - 1]!.spaceId}${dm.items[dm.items.length - 1]!.item.key}` : "";
  useEffect(() => {
    const el = ref.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [lastKey, chat.key]);
  // Earlier messages come in above: the log keeps what was in view where it was.
  const keep = useRef<number | null>(null);
  const older = async () => {
    keep.current = ref.current ? ref.current.scrollHeight - ref.current.scrollTop : null;
    await dm.loadOlder();
  };
  useLayoutEffect(() => {
    const el = ref.current;
    if (el && keep.current !== null) {
      el.scrollTop = el.scrollHeight - keep.current;
      keep.current = null;
    }
  }, [dm.items.length]);
  const asleepHere = shown[0]?.member.status === "asleep";
  return (
    <section data-dm={chat.key} data-dm-space={to.spaceId} className="flex min-w-0 flex-1 flex-col">
      <header className="flex h-16 shrink-0 items-center gap-3 px-6">
        <AgentTile harness={chat.harness} icon={chat.identity?.icon} owner={chat.identity?.owner} name={chat.label} px={32} />
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5">
            <span className="truncate text-[15px] font-semibold">{chat.label}</span>
            <AiTag />
            <span className="text-[12px] text-muted-foreground">{owner ?? t("agents.chat.yours")}</span>
          </div>
          <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <span aria-hidden className={cn("size-1.5 rounded-full", TONE[chat.tone])} />
            <span className="truncate">{chat.line}</span>
          </div>
        </div>
        <Button size="sm" variant="outline" data-dm-open-space="" onClick={() => openSpace(to.spaceId)}>
          {to.spaceName}
          <ArrowUpRightIcon className="size-3.5" />
        </Button>
        <button
          type="button"
          aria-label={t("agents.chat.about_agent", { name: chat.label })}
          data-dm-info=""
          onClick={onInfo}
          className="inline-flex size-7 cursor-default items-center justify-center rounded-lg text-muted-foreground outline-none hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60"
        >
          <InfoIcon className="size-4" />
        </button>
      </header>
      <div ref={ref} data-dm-log="" role="log" aria-label={t("agents.chat.messages_with", { name: chat.label })} className="min-h-0 flex-1 overflow-y-auto">
        <div className="flex min-h-full flex-col justify-end gap-1 px-6 pt-4 pb-3">
          {dm.status === "loading" && !dm.items.length ? null : dm.items.length === 0 ? (
            <p data-dm-empty="" className="text-center text-xs text-muted-foreground">
              {t("agents.chat.dm_empty", { agent: chat.label, space: to.spaceName })}
            </p>
          ) : (
            <>
              {dm.hasMore ? (
                <button
                  type="button"
                  data-dm-older=""
                  onClick={() => void older()}
                  className="mx-auto mb-1 cursor-default rounded-lg px-2 py-1 text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:underline"
                >
                  {t("agents.chat.show_earlier")}
                </button>
              ) : null}
              {asleepHere ? <p className="my-1 text-center text-xs text-muted-foreground">{t("agents.chat.asleep_here", { agent: chat.label })}</p> : null}
              {dm.items.map((d, i) => (
                <DmRow
                  key={`${d.spaceId}${d.item.key}`}
                  d={d}
                  above={dmAbove(dm.items, i)}
                  roster={rosters[d.spaceId]!}
                  onAnswer={(seq, ok) => dm.answer(d.spaceId, seq, ok)}
                  onOpenAttachment={openAttachment}
                  onRetry={(text) => dm.send(d.spaceId, text)}
                />
              ))}
            </>
          )}
          {dm.error ? <p className="text-center text-xs text-destructive">{t("agents.chat.read_messages_failed", { error: dm.error })}</p> : null}
        </div>
      </div>
      <div className="shrink-0 px-6 pb-4">
        {working ? (
          <div data-dm-working="" className="mb-2 flex items-center gap-2 px-1 text-xs">
            <span aria-hidden className="size-1.5 rounded-full bg-success" />
            <span className="min-w-0 flex-1 truncate">
              <Trans
                i18nKey="agents.chat.activity_in_space"
                ns="agents"
                values={{ activity: working.member.activity ? needText(working.member.activity) : t("agents.chat.working"), space: working.spaceName }}
                components={{ place: <span className="text-muted-foreground" /> }}
              />
            </span>
            <Button size="sm" variant="ghost" data-dm-watch="" onClick={() => openSpace(working.spaceId)}>
              <MonitorPlayIcon className="size-3.5" />
              {t("agents.chat.watch")}
            </Button>
          </div>
        ) : null}
        <DmComposer chat={chat} to={to} onSend={(text) => dm.send(to.spaceId, text)} onOpenSpace={() => openSpace(to.spaceId)} rosters={rosters} />
      </div>
    </section>
  );
}

/** The seq of the entry above `items[i]` in the same Space (a reply quotes only what is not right above it). */
function dmAbove(items: readonly DmItem[], i: number): number | null {
  const mine = items[i]!;
  for (let j = i - 1; j >= 0; j--) {
    const it = items[j]!;
    if (it.spaceId !== mine.spaceId) continue;
    if (it.item.type === "system" || it.item.type === "unread") continue;
    return it.item.entry.seq;
  }
  return null;
}

function DmRow({
  d,
  above,
  roster,
  onAnswer,
  onOpenAttachment,
  onRetry,
}: {
  d: DmItem;
  above: number | null;
  roster: Roster;
  onAnswer: (seq: number, ok: boolean) => Promise<void>;
  onOpenAttachment: (a: ThreadAttachment) => void;
  onRetry: (text: string) => Promise<void>;
}) {
  return <ThreadItemView item={d.item} above={above} roster={roster} onAnswer={onAnswer} onOpenAttachment={onOpenAttachment} onRetry={onRetry} />;
}

function SpaceLabel({ name, os }: { name: string; os: AgentChatSpace["os"] }) {
  return (
    <span data-dm-space-label={name} className="inline-flex items-center gap-1 text-[11px] text-muted-foreground">
      <OsIcon os={os} className="size-3" />
      {name}
    </span>
  );
}

/** Sending is posting: an @mention task for the agent in the Space chosen here. Members of that Space see it. */
function DmComposer({
  chat,
  to,
  onSend,
  onOpenSpace,
  rosters,
}: {
  chat: AgentChat;
  to: AgentChatSpace;
  onSend: (text: string) => Promise<void>;
  onOpenSpace: () => void;
  rosters: Record<string, Roster>;
}) {
  const t = useT();
  const youCan = to.member.youCan;
  const guest = to.role === "guest";
  if (guest || (youCan && !youCan.task)) {
    const taskRights = to.member.rights?.task ?? "members";
    const who = guest ? null : holdersName(taskRights, to.member.identity, rosters[to.spaceId] ?? { people: [] });
    return (
      <div data-dm-locked="" className="flex items-center gap-2.5 rounded-lg bg-muted py-1.5 pr-1.5 pl-3 text-[13px] text-muted-foreground">
        <LockIcon className="size-3.5 shrink-0" />
        <span className="min-w-0 flex-1 truncate">
          {guest
            ? t("agents.chat.locked_guest", { space: to.spaceName })
            : taskRights === "owner"
              ? t("agents.chat.locked_owner_only", { agent: chat.label })
              : t("agents.chat.locked_who_only", { who: who!, agent: chat.label })}
        </span>
        <Button size="sm" variant="ghost" data-dm-open-space="" onClick={onOpenSpace}>
          {t("agents.chat.open_space", { space: to.spaceName })}
        </Button>
      </div>
    );
  }
  return (
    <Composer
      placeholder={t("agents.chat.composer_placeholder", { agent: chat.label, space: to.spaceName })}
      candidates={[]}
      handles={new Set([to.handle])}
      agentHarness={() => chat.harness}
      onSend={onSend}
      footer={
        <span className="flex items-center gap-2 text-xs text-muted-foreground">
          <span className="inline-flex items-center gap-1.5">
            {t("agents.chat.composer_in")}
            <span
              data-dm-target={to.spaceId}
              className="inline-flex h-6 items-center gap-1 rounded-lg bg-background/60 px-2 text-foreground dark:bg-background/40"
            >
              <OsIcon os={to.os} className="size-3" />
              {to.spaceName}
            </span>
          </span>
          <span className="inline-flex items-center gap-1" data-dm-members-see="">
            <EyeIcon className="size-3.5" />
            {t("agents.chat.members_see_it")}
          </span>
        </span>
      }
    />
  );
}

/* --------------------------------------------------------------- unset */

/** No agent picked: the same box as Home's, at the bottom of the pane, to start one. */
export function AgentsUnset() {
  return (
    <section data-agents-unset="" className="flex min-w-0 flex-1 flex-col">
      <div className="flex-1" />
      <div className="shrink-0 px-6 pb-4">
        <AskComposer />
      </div>
    </section>
  );
}

/* ---------------------------------------------------------- agent page */

/** ⓘ: who the agent is in each of its Spaces, what it may do, and where to go for more. */
export function AgentPage({
  chat,
  open,
  onOpenChange,
  me,
  identity,
}: {
  chat: AgentChat;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  me: string | null;
  identity: string | null;
}) {
  const t = useT();
  const navigate = useNavigate();
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogPopup data-agent-page={chat.key} className="top-[10vh] flex max-h-[80vh] w-[min(420px,calc(100vw-2rem))] flex-col bg-popover">
        <DialogTitle className="sr-only">{t("agents.chat.about_agent", { name: chat.label })}</DialogTitle>
        <div className="min-h-0 overflow-y-auto">
          {chat.spaces.map((s) => {
            const roster = buildRoster({ members: [s.member], shares: [], entries: [], me, identity, role: s.role, harnessName: (h) => h });
            return (
              <div key={s.spaceId} data-agent-page-space={s.spaceId}>
                {chat.spaces.length > 1 ? (
                  <p className="px-3.5 pt-3 text-xs text-muted-foreground">
                    <SpaceLabel name={s.spaceName} os={s.os} />
                  </p>
                ) : null}
                {s.member.identity ? (
                  <ProvenanceCard identity={s.member.identity} agent={roster.agents[0]} roster={roster} />
                ) : (
                  <p className="p-3.5 text-[13px]">{t("agents.chat.handle_in_space", { handle: s.member.handle ?? s.handle, space: s.spaceName })}</p>
                )}
              </div>
            );
          })}
        </div>
        <div className="flex shrink-0 items-center justify-end gap-2 px-3.5 pt-1 pb-3.5">
          <Button
            size="sm"
            variant="outline"
            data-agent-page-all=""
            onClick={() => {
              onOpenChange(false);
              void navigate({ to: "/agents/all", search: { agent: chat.spaces[0]!.handle } });
            }}
          >
            {t("agents.chat.memory_routines_access")}
          </Button>
          <Button size="sm" variant="outline" onClick={() => onOpenChange(false)}>
            {t("agents.chat.done")}
          </Button>
        </div>
      </DialogPopup>
    </Dialog>
  );
}

export type { ChatNeed };
