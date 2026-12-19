// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Who an agent in the thread is (CUA-2262): the quiet AI tag after its
 * name, its owner after the tag when another agent uses the same name, and
 * the card that hovering or clicking the name opens. The agent sets its
 * name, icon and the harness it reports; the owner, the machine it posts
 * from and how it joined come from its member record, so the card marks
 * those two as checked by Cua.
 */

import { ShieldCheckIcon } from "lucide-react";
import { useState, type ReactNode } from "react";
import { Trans } from "react-i18next";

import type { MemberEvent, MemberIdentity, RightHolders } from "@/bridge";
import { Button } from "@/components/ui/button";
import { toast } from "@/components/ui/toast";
import { currentLocale, PSEUDO_LOCALE, t as tr, useT } from "@/i18n";
import { cn } from "@/lib/utils";

import { AgentTile, PersonDot, type AvatarSurface } from "./avatar";
import { harnessLabel } from "./harness-marks";
import { ProfileTrigger } from "./profile-card";
import { holdersLabel, RIGHT_ROWS } from "./rights";
import type { Roster, RosterAgent, RosterAuthor } from "./roster";

/** The look of the quiet tags after a name (AI, JOB): a 15 px fill, no outline, the one 4 px radius. */
const QUIET_TAG =
  "inline-flex h-[15px] shrink-0 items-center rounded-[4px] bg-foreground/[0.08] px-1 text-[9.5px] font-bold tracking-[0.04em] text-foreground/60";

/** After an agent's name: says it is an AI. Quiet: a 15 px fill, no outline, the one 4 px radius. */
export function AiTag({ className }: { className?: string }) {
  const t = useT();
  return (
    <span data-ai-tag="" aria-label={t("thread.identity.ai_tag_label")} className={cn(QUIET_TAG, className)}>
      {t("thread.identity.ai_tag")}
    </span>
  );
}

/** After a job's name in the child Spaces list: says it is a job. Exactly the AI tag's look. */
export function JobTag({ className }: { className?: string }) {
  const t = useT();
  return (
    <span data-job-tag="" aria-label={t("thread.identity.job_tag_label")} className={cn(QUIET_TAG, className)}>
      {t("thread.identity.job_tag")}
    </span>
  );
}

/** One agent across Spaces (the Agents tab's row): the same owner, harness and name (`chatKey` in the bridge). */
export const identityKey = (i: MemberIdentity) => `${i.owner.id}/${i.harness.id || "other"}/${i.displayName.trim().toLowerCase()}`;

/** "(Grace)" after the tag: two agents here use the same name. */
export function OwnerSuffix({ identity }: { identity: MemberIdentity }) {
  return (
    <span data-owner-suffix={identity.owner.id} className="shrink-0 text-[12px] text-muted-foreground">
      ({identity.owner.name})
    </span>
  );
}

/** When it joined: "3 minutes ago", "Today 08:12", "Yesterday 16:05", "Tuesday 09:40", "Oct 3". */
export function joinedWhen(atMs: number, now = Date.now()): string {
  const mins = Math.round((now - atMs) / 60_000);
  if (mins < 1) return tr("thread.identity.just_now");
  if (mins < 60) return tr("thread.identity.minutes_ago", { count: mins });
  const d = new Date(atMs);
  const day = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const days = Math.round((day(new Date(now)) - day(d)) / 86_400_000);
  const locale = currentLocale();
  const fmtLocale = locale === "en" || locale === PSEUDO_LOCALE ? [] : locale;
  const time = d.toLocaleTimeString(fmtLocale, { hour: "2-digit", minute: "2-digit", hour12: false });
  if (days <= 0) return tr("thread.identity.today_time", { time });
  if (days === 1) return tr("thread.identity.yesterday_time", { time });
  if (days < 7) return tr("thread.identity.weekday_time", { weekday: d.toLocaleDateString(fmtLocale, { weekday: "long" }), time });
  return d.toLocaleDateString(fmtLocale, { month: "short", day: "numeric" });
}

/** How it joined, in words. */
export function joinedHow(i: MemberIdentity): string {
  const by = i.joined.by?.name ?? i.owner.name;
  if (i.joined.method === "prompt") return tr("thread.identity.joined_prompt", { name: by });
  if (i.joined.method === "setup") return tr("thread.identity.joined_setup", { name: by });
  return tr("thread.identity.joined_space");
}

/** The harness ("Codex CLI 0.61.0"): as a connected agent reported it, or as Cua started it; null when a connected agent didn't say. */
export function reportedHarness(i: MemberIdentity): string | null {
  const known = i.origin === "space" || i.harness.reported;
  if (!known || !i.harness.id || i.harness.id === "other") return null;
  const name = harnessLabel(i.harness.id) ?? i.harness.id.charAt(0).toUpperCase() + i.harness.id.slice(1);
  return i.harness.version ? `${name} ${i.harness.version}` : name;
}

/** Named holders by name (the agent's owner, people the roster knows), or null when one isn't known. */
export function holderNames(ids: readonly string[], i: MemberIdentity | null, roster: Pick<Roster, "people">): string | null {
  const names = ids.map((id) => (i && id === i.owner.id ? i.owner.name : roster.people.find((p) => p.id === id)?.label));
  return names.length && names.every(Boolean) ? names.join(", ") : null;
}

/** Who holds a right, in words: a group, or the people by name. */
export function holdersName(h: RightHolders, i: MemberIdentity | null, roster: Pick<Roster, "people">): string {
  if (!Array.isArray(h)) return holdersLabel(h);
  return holderNames(h, i, roster) ?? holdersLabel(h);
}

function Checked() {
  const t = useT();
  return <ShieldCheckIcon role="img" aria-label={t("thread.identity.checked_by_cua")} className="size-3.5 shrink-0 text-success" />;
}

function Fact({ label, children, title }: { label: string; children: ReactNode; title?: string }) {
  return (
    <div data-card-fact={label} className="flex min-h-7 items-center justify-between gap-3 text-[12.5px]">
      <span className="shrink-0 text-muted-foreground">{label}</span>
      <span className="flex min-w-0 items-center gap-1.5 text-right" title={title}>
        {children}
      </span>
    </div>
  );
}

/**
 * The agent's card: the owner and the machine (checked by Cua), how and
 * when it joined, its harness as it reported it, who can task, stop and
 * approve it, and Remove from Space for whoever may.
 */
export function ProvenanceCard({
  identity: i,
  agent,
  roster,
  onRemove,
  onActivity,
}: {
  identity: MemberIdentity;
  /** The member, while it is in the Space (its rights and status). */
  agent?: RosterAgent;
  roster: Roster;
  /** Removes it; absent when you can't. */
  onRemove?: () => Promise<void>;
  /** Opens its DM in the Agents tab (its tasks and posts with you). */
  onActivity?: () => void;
}) {
  const t = useT();
  const [busy, setBusy] = useState(false);
  const harness = reportedHarness(i);
  const you = roster.me !== null && i.owner.id === roster.me;
  const remove = () => {
    if (!onRemove) return;
    setBusy(true);
    onRemove().then(
      () => setBusy(false),
      (e: unknown) => {
        setBusy(false);
        toast(t("thread.identity.remove_failed", { name: i.displayName }), { description: e instanceof Error ? e.message : String(e), type: "error" });
      },
    );
  };
  return (
    <div data-provenance={i.handle} className="p-3.5">
      <div className="flex items-center gap-3">
        <AgentTile harness={i.harness.id} icon={i.icon} owner={i.owner} name={i.handle} px={36} surface="popover" />
        <span className="min-w-0">
          <span className="flex items-center gap-1.5">
            <span className="truncate text-[14px] font-semibold">{i.displayName}</span>
            <AiTag />
          </span>
          <span className="block truncate text-xs text-muted-foreground">@{i.handle}</span>
        </span>
      </div>
      <div className="mt-3">
        <Fact label={t("thread.identity.fact_owner")}>
          <PersonDot name={i.owner.name} px={16} />
          <span className="truncate">{you ? t("thread.identity.owner_you", { name: i.owner.name }) : i.owner.name}</span>
          <Checked />
        </Fact>
        <Fact label={t("thread.identity.fact_posts_from")}>
          <span className="truncate">{i.device?.name ?? (i.origin === "space" ? t("thread.identity.this_space") : t("thread.identity.not_known"))}</span>
          <Checked />
        </Fact>
        <Fact label={t("thread.identity.fact_joined")}>
          <span className="truncate">{joinedHow(i)}</span>
        </Fact>
        {i.joined.atMs !== null ? (
          <Fact label={t("thread.identity.fact_when")} title={new Date(i.joined.atMs).toLocaleString()}>
            {joinedWhen(i.joined.atMs)}
          </Fact>
        ) : null}
        <Fact
          label={t("thread.identity.fact_runs_in")}
          title={
            !harness
              ? t("thread.identity.runs_in_unknown", { name: i.displayName })
              : i.origin === "external"
                ? t("thread.identity.runs_in_reported", { name: i.displayName })
                : t("thread.identity.runs_in_started")
          }
        >
          {harness ? <span className="truncate">{harness}</span> : <span className="text-muted-foreground">{t("thread.identity.not_reported")}</span>}
        </Fact>
      </div>
      {agent ? (
        <div className="mt-2.5">
          {RIGHT_ROWS.map(({ right, label }) => (
            <Fact key={right} label={label}>
              {holdersName(agent.rights[right], i, roster)}
            </Fact>
          ))}
        </div>
      ) : null}
      <p className="mt-2.5 text-[11.5px] leading-snug text-muted-foreground">{t("thread.identity.provenance_note")}</p>
      {onRemove || onActivity ? (
        <div className="mt-3 flex items-center">
          {onActivity ? (
            <Button size="sm" variant="ghost" className="-ml-2" data-agent-activity={i.handle} onClick={onActivity}>
              {t("thread.identity.activity")}
            </Button>
          ) : null}
          <span className="flex-1" />
          {onRemove ? (
            <Button
              size="sm"
              variant="ghost"
              className="-mr-2 text-destructive hover:text-destructive"
              disabled={busy}
              data-remove-agent={i.handle}
              onClick={remove}
            >
              {busy ? t("thread.identity.removing") : t("thread.identity.remove_from_space")}
            </Button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/**
 * An agent's name in the thread: the name it chose, the AI tag, and its
 * owner when another agent shares the name. Hover or click the name for
 * its card. Without an identity (an older daemon) it is the name and tag.
 */
export function AgentName({
  who,
  roster,
  onRemove,
  size = "md",
}: {
  who: RosterAuthor;
  roster: Roster;
  onRemove?: (handle: string) => Promise<void>;
  size?: "md" | "sm";
}) {
  const i = who.identity;
  const text = cn("min-w-0 truncate font-semibold", size === "md" ? "text-[13px]" : "text-[12.5px]");
  return (
    <span className="flex min-w-0 items-center gap-1.5">
      {i ? (
        <ProfileTrigger
          identity={i}
          agent={who.agent}
          roster={roster}
          onRemove={onRemove}
          className={cn(text, "hover:underline")}
          data={{ "data-author-name": who.handle ?? i.handle }}
        >
          {who.label}
        </ProfileTrigger>
      ) : (
        <span className={text}>{who.label}</span>
      )}
      <AiTag />
      {who.collides && i ? <OwnerSuffix identity={i} /> : null}
    </span>
  );
}

/** A member joined or left, as the thread shows it. Null for events it doesn't draw (the text shows instead). */
export function MemberEventNote({ event, text, tsMs, surface = "background" }: { event: MemberEvent; text: string; tsMs: number; surface?: AvatarSurface }) {
  const t = useT();
  const i = event.member;
  if (!i) return null;
  const time = <span className="shrink-0 tabular-nums">{new Date(tsMs).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}</span>;
  if (event.kind === "member_joined") {
    const by = i.joined.by ?? i.owner;
    const key =
      i.joined.method === "started" ? "thread.event.joined_started" : i.device ? "thread.event.joined_connected_from" : "thread.event.joined_connected";
    return (
      <div data-member-note="joined" data-member-handle={i.handle} className="my-1 flex items-center justify-center gap-2 text-xs text-muted-foreground">
        <AgentTile harness={i.harness.id} icon={i.icon} name={i.handle} px={16} surface={surface} />
        <span className="min-w-0 truncate">
          <Trans
            i18nKey={key}
            ns="thread"
            values={{ name: i.displayName, by: by.name, ...(i.device ? { device: i.device.name } : {}) }}
            components={{ name: <span className="font-medium text-foreground" /> }}
          />
        </span>
        {time}
      </div>
    );
  }
  if (event.kind === "member_removed") {
    const by = event.by;
    const noteText = by
      ? i.origin === "external"
        ? t("thread.event.removed_external", { by: by.name, name: i.displayName })
        : t("thread.event.removed", { by: by.name, name: i.displayName })
      : i.origin === "external"
        ? t("thread.event.left_external", { name: i.displayName })
        : t("thread.event.left", { name: i.displayName });
    return (
      <p data-member-note="removed" data-member-handle={i.handle} className="my-1 truncate text-center text-xs text-muted-foreground">
        {noteText} {time}
      </p>
    );
  }
  return (
    <p data-member-note={event.kind} className="my-1 truncate text-center text-xs text-muted-foreground">
      {text} {time}
    </p>
  );
}
