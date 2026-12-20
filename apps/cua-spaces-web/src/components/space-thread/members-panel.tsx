// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { ChevronRightIcon, PanelRightCloseIcon, PanelRightOpenIcon, PictureInPicture2Icon, PlusIcon } from "lucide-react";
import { useState, type ReactNode } from "react";

import type { AgentRight, AgentRights, SpaceFact, StreamRow } from "@/bridge";
import { OsIcon } from "@/components/os-icon";
import { Select } from "@/components/ui/select";
import { toast } from "@/components/ui/toast";
import { Tooltip } from "@/components/ui/tooltip";
import { useT } from "@/i18n";
import { cn } from "@/lib/utils";
import { useSpaceLayoutStore } from "@/stores/space-layout";

import { SectionHeading } from "./section-heading";

import { MemberAvatar } from "./avatar";
import { FailureDetails } from "./failure-note";
import { AiTag, OwnerSuffix } from "./identity";
import { ProfileTrigger } from "./profile-card";
import { RAIL_WINDOWS, railStreams } from "./rail";
import { holderChoice, holdersLabel, rightRows, type HolderChoice } from "./rights";
import type { Roster, RosterAgent, RosterPerson } from "./roster";

/** Who is here right now (P2: relay presence and session states). Without
 * it no dot is drawn: P1 never guesses. */
export type MemberPresence = Record<string, "online">;

/**
 * The right side of the call layout: "In this Space" (people, then agents
 * with what they are doing) and the Space's details below. Folded, it is a
 * narrow rail of marks.
 */
export function MembersPanel({
  roster,
  presence,
  facts,
  extra,
  onMore,
  windows,
  desktop,
  selected,
  onSelect,
  streamHidden = false,
  onToggleStream,
  onStream,
  folded,
  onFold,
  onAddAgent,
  childSpaces,
}: {
  roster: Roster;
  /** The Space's child Spaces section (absent when it has none). */
  childSpaces?: ReactNode;
  /** Opens Add an agent (absent for guests). */
  onAddAgent?: () => void;
  presence?: MemberPresence;
  /** The first few of the core's facts; More opens the rest. */
  facts: SpaceFact[];
  /** Rows after the facts, before More. */
  extra?: ReactNode;
  onMore: () => void;
  /** The Space's windows (the core's Stream rows without the desktop); the first few show here. */
  windows: StreamRow[];
  /** The Desktop row, first in the list (the default view). */
  desktop?: StreamRow | null;
  /** The row the main view shows (the desktop when none). */
  selected?: string | null;
  /** Shows that row in the main view. */
  onSelect?: (row: StreamRow) => void;
  /** The stream view is hidden (only the thread shows): the selected row looks unselected. */
  streamHidden?: boolean;
  /** Hides the stream view, or shows it again: the selected row is the toggle. */
  onToggleStream?: () => void;
  /** Opens that row in its own window (picture in picture where the host has it). */
  onStream: (row: StreamRow) => void;
  folded: boolean;
  onFold: (folded: boolean) => void;
}) {
  const t = useT();
  const shut = useSpaceLayoutStore((st) => st.folded);
  if (folded) {
    return (
      <aside data-members-panel="folded" className="flex w-12 shrink-0 flex-col items-center gap-2.5 bg-chrome py-3">
        <FoldButton folded onFold={onFold} />
        {roster.people.map((p) => (
          <Tooltip key={p.id} content={p.label} side="left">
            <span>
              <MemberAvatar kind="person" name={p.label} size={24} presence={presence?.[p.id] ?? null} />
            </span>
          </Tooltip>
        ))}
        {roster.agents.map((a) => (
          <Tooltip key={a.id} content={a.caption ? `${a.label}: ${a.caption}` : a.label} side="left">
            <span>
              <MemberAvatar
                kind="agent"
                name={a.name}
                harness={a.harness}
                identity={a.identity}
                surface="chrome"
                size={24}
                dim={a.dim}
                presence={presence?.[a.id] ?? null}
              />
            </span>
          </Tooltip>
        ))}
      </aside>
    );
  }
  return (
    <aside data-members-panel="" className="flex w-72 shrink-0 flex-col bg-chrome">
      <div className="flex h-8 items-center justify-between pr-2 hover:bg-accent">
        <SectionHeading id="people" folded={shut.people} bodyId="section-people" inRow>
          {t("thread.members.in_this_space")}
        </SectionHeading>
        <span className="flex items-center">
          {onAddAgent ? (
            <Tooltip content={t("thread.members.add_agent")} side="left">
              <button
                type="button"
                aria-label={t("thread.members.add_agent")}
                data-add-agent-open=""
                onClick={onAddAgent}
                className="inline-flex size-7 cursor-default items-center justify-center rounded-lg text-muted-foreground outline-none hover:bg-background hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60"
              >
                <PlusIcon className="size-4" />
              </button>
            </Tooltip>
          ) : null}
          <FoldButton folded={false} onFold={onFold} />
        </span>
      </div>
      {shut.people ? null : (
        <ul id="section-people" className="min-h-0 flex-1 overflow-y-auto px-3 pb-3" data-members="">
          {roster.people.map((p) => (
            <ProfileRow key={p.id} person={p}>
              <Row
                member={p.id}
                mark={<MemberAvatar kind="person" name={p.label} size={24} presence={presence?.[p.id] ?? null} />}
                label={p.label}
                caption={p.me ? t("thread.members.you") : null}
              />
            </ProfileRow>
          ))}
          {roster.agents.map((a) => (
            <ProfileRow key={a.id} agent={a} below={a.failure ? <FailureDetails message={a.failure.message} /> : undefined}>
              <Row
                member={a.id}
                mark={
                  <MemberAvatar
                    kind="agent"
                    name={a.name}
                    harness={a.harness}
                    identity={a.identity}
                    surface="chrome"
                    size={24}
                    dim={a.dim}
                    presence={presence?.[a.id] ?? null}
                  />
                }
                label={
                  <span className="flex min-w-0 items-center gap-1.5">
                    <span className="truncate">{a.label}</span>
                    <AiTag />
                    {a.collides && a.identity ? <OwnerSuffix identity={a.identity} /> : null}
                  </span>
                }
                caption={a.caption}
                dim={a.dim}
                status={a.status}
                chevron
              />
            </ProfileRow>
          ))}
        </ul>
      )}
      {childSpaces}
      {windows.length || desktop ? (
        <section className={cn("px-3", !shut.stream && "pb-2")} data-call-stream="">
          <SectionHeading id="stream" folded={shut.stream} bodyId="section-stream" className={cn("-mx-3", !shut.stream && "mb-1")}>
            {t("thread.members.stream")}
          </SectionHeading>
          {shut.stream ? null : (
            <>
              <ul id="section-stream">
                {[...(desktop ? [desktop] : []), ...railStreams(windows, selected ?? null)].map((w) => {
                  const pip = w.actions.find((a) => a.id === "pip");
                  const isDesktop = w.kind === "desktop";
                  // The row the stream shows; while the stream is hidden it looks unselected, so the next click obviously shows it.
                  const atRow = isDesktop ? !selected || selected === w.id : selected === w.id;
                  const current = atRow && !streamHidden;
                  const toggles = atRow && Boolean(onToggleStream);
                  const name = isDesktop ? t("thread.members.desktop") : (appOf(w) ?? w.label);
                  return (
                    <li key={w.id} className="group/stream relative">
                      <button
                        type="button"
                        {...(isDesktop ? { "data-stream-desktop": "" } : { "data-stream-window": w.id })}
                        aria-current={current ? "true" : undefined}
                        title={toggles ? (streamHidden ? t("thread.members.show_stream") : t("thread.members.hide_stream")) : w.help}
                        onClick={() => (toggles ? onToggleStream!() : onSelect ? onSelect(w) : onStream(w))}
                        className={cn(
                          "flex h-8 w-full cursor-default items-center gap-2.5 rounded-lg pr-2 pl-2 text-left text-[13px] outline-none hover:bg-accent focus-visible:bg-accent",
                          current && "bg-accent font-medium",
                        )}
                      >
                        <WindowMark row={w} />
                        <span className="min-w-0 flex-1 truncate">
                          <span>{name}</span>
                          {/* A window another Space shows here says which Space it lives in; its own title is in the tooltip. */}
                          {w.origin ? (
                            <span data-stream-origin={w.origin.spaceId} className="ml-1.5 font-normal text-muted-foreground">
                              {w.origin.name}
                            </span>
                          ) : !isDesktop && appOf(w) && w.label && w.label !== appOf(w) ? (
                            <span className="ml-1.5 font-normal text-muted-foreground">{w.label}</span>
                          ) : null}
                        </span>
                      </button>
                      {pip ? (
                        <Tooltip content={pip.active ? pip.help : t("thread.members.open_in_window")}>
                          <button
                            type="button"
                            data-stream-popout={w.id}
                            aria-pressed={pip.active}
                            aria-label={pip.active ? pip.help : t("thread.members.open_named_in_window", { name })}
                            onClick={() => onStream(w)}
                            className={cn(
                              "absolute top-1 right-1 inline-flex size-6 cursor-default items-center justify-center rounded-lg bg-accent text-muted-foreground outline-none hover:bg-background hover:text-foreground focus-visible:opacity-100 focus-visible:ring-2 focus-visible:ring-ring/60",
                              pip.active ? "bg-chrome text-brand-strong opacity-100 group-hover/stream:bg-accent" : "opacity-0 group-hover/stream:opacity-100",
                            )}
                          >
                            <PictureInPicture2Icon className="size-3.5" />
                          </button>
                        </Tooltip>
                      ) : null}
                    </li>
                  );
                })}
              </ul>
              {windows.length > RAIL_WINDOWS ? (
                <button
                  type="button"
                  data-stream-show-all=""
                  onClick={onMore}
                  className="mt-0.5 ml-2 cursor-default text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:underline"
                >
                  {t("thread.members.show_all", { count: windows.length })}
                </button>
              ) : null}
            </>
          )}
        </section>
      ) : null}
      <section className={cn("px-3", !shut.details && "pb-3")} data-call-details="">
        <SectionHeading id="details" folded={shut.details} bodyId="section-details" className={cn("-mx-3", !shut.details && "mb-1")}>
          {t("thread.members.details")}
        </SectionHeading>
        {shut.details ? null : (
          <div id="section-details">
            {facts.map((f) => (
              <div key={f.label} data-rail-fact={f.label} className="flex h-8 items-center justify-between gap-4 px-2 text-[13px]">
                <span className="shrink-0 text-muted-foreground">{f.label}</span>
                <span data-rail-fact-value="" className="min-w-0 truncate text-right" title={f.help ?? f.value}>
                  {f.value}
                </span>
              </div>
            ))}
            {extra}
            <button
              type="button"
              data-call-more=""
              onClick={onMore}
              className="flex h-8 w-full cursor-default items-center justify-between rounded-lg px-2 text-[13px] text-muted-foreground outline-none hover:bg-accent hover:text-foreground focus-visible:bg-accent"
            >
              {t("thread.members.more")}
              <ChevronRightIcon className="size-3.5" />
            </button>
          </div>
        )}
      </section>
    </aside>
  );
}

/** A window's app name, when the row has one. */
const appOf = (w: StreamRow) => (w.icon.kind === "app" ? w.icon.appName || null : null);

/** The OS a core OS icon id names (`os-macos`, `os-ubuntu`, `os-windows`, ...). */
export const osOfIcon = (id: string): "macos" | "windows" | "linux" => (/mac/i.test(id) ? "macos" : /win/i.test(id) ? "windows" : "linux");

/** The window's app: its initial (the Space's own icons are not read yet), no frame. */
function WindowMark({ row }: { row: StreamRow }) {
  return (
    <span aria-hidden className="flex size-5 shrink-0 items-center justify-center rounded-[5px] bg-muted text-[10px] font-semibold text-muted-foreground">
      {row.origin ? (
        <OsIcon os={osOfIcon(row.origin.osIcon)} className="size-3" />
      ) : row.icon.kind === "app" ? (
        (row.icon.appName || row.icon.appId).trim().charAt(0).toUpperCase() || "?"
      ) : (
        <OsIcon os={osOfIcon(row.icon.id)} className="size-3" />
      )}
    </span>
  );
}

function Row({
  member,
  mark,
  label,
  caption,
  dim,
  status,
  open,
  onToggle,
  children,
  chevron,
}: {
  member: string;
  mark: ReactNode;
  label: ReactNode;
  caption: string | null;
  dim?: boolean;
  status?: string;
  /** An agent's row opens to its rights. */
  open?: boolean;
  onToggle?: () => void;
  children?: ReactNode;
  /** Opens a card (the row is inside its trigger). */
  chevron?: boolean;
}) {
  const body = (
    <>
      {mark}
      <span className="min-w-0 flex-1">
        <span className={dim ? "block truncate text-[13px] text-muted-foreground" : "block truncate text-[13px]"}>{label}</span>
        {/* A failed agent says one word here ("Stopped", "Not connected"); its error is under Show details. */}
        {caption ? (
          <span data-member-caption="" className="block truncate text-[11px] text-muted-foreground">
            {caption}
          </span>
        ) : null}
      </span>
    </>
  );
  if (!onToggle) {
    return (
      <span data-member={member} data-member-status={status} className="flex min-h-10 w-full items-center gap-2.5 rounded-lg px-2 py-1.5 hover:bg-accent">
        {body}
        {chevron ? <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground" /> : null}
      </span>
    );
  }
  return (
    <li data-member={member} data-member-status={status}>
      <button
        type="button"
        aria-expanded={open}
        data-member-toggle=""
        onClick={onToggle}
        className="flex min-h-10 w-full cursor-default items-center gap-2.5 rounded-lg px-2 py-1.5 text-left outline-none hover:bg-accent focus-visible:bg-accent"
      >
        {body}
        <ChevronRightIcon className={cn("size-3.5 shrink-0 text-muted-foreground transition-transform", open && "rotate-90")} />
      </button>
      {children}
    </li>
  );
}

/** A row in "In this space" that opens its person's or agent's card. */
function ProfileRow({
  person,
  agent,
  children,
  below,
}: {
  person?: RosterPerson;
  agent?: RosterAgent;
  children: ReactNode;
  /** Under the row, outside its card trigger (a failed agent's Show details). */ below?: ReactNode;
}) {
  return (
    <li>
      <ProfileTrigger person={person} agent={agent} side="left" className="block w-full rounded-lg data-[selected]:bg-accent" rowKey={person?.id}>
        {children}
      </ProfileTrigger>
      {below ? (
        <div data-member-details="" className="flex flex-wrap items-center gap-1 pb-1 pl-[44px]">
          {below}
        </div>
      ) : null}
    </li>
  );
}

/** Who can task, stop and approve: the selects alone, for the agent card's Details. */
export function RightsEditor({
  agent,
  onSetRights,
  people,
  labels,
}: {
  agent: RosterAgent;
  onSetRights: (name: string, rights: Partial<AgentRights>) => Promise<void>;
  people?: readonly RosterPerson[];
  /** The rows' words, when the page has its own ("Can give it tasks"). */
  labels?: Partial<Record<AgentRight, string>>;
}) {
  return <AgentRightsRows agent={agent} onSetRights={onSetRights} people={people} labels={labels} bare />;
}

/** Who can task, stop and approve an agent: three plain rows under its name.
 * The owner and admins change them; everyone else reads them. */
function AgentRightsRows({
  agent,
  onSetRights,
  onRemove,
  people = [],
  labels,
  bare,
}: {
  agent: RosterAgent;
  onSetRights?: (name: string, rights: Partial<AgentRights>) => Promise<void>;
  onRemove?: () => Promise<void>;
  /** Specific people a right can go to (each its own choice). */
  people?: readonly RosterPerson[];
  labels?: Partial<Record<AgentRight, string>>;
  bare?: boolean;
}) {
  const t = useT();
  const [busy, setBusy] = useState(false);
  const choices: readonly { value: HolderChoice; label: string }[] = [
    { value: "owner", label: t("thread.rights.owner") },
    { value: "admins", label: t("thread.rights.admins") },
    { value: "members", label: t("thread.rights.members") },
  ];
  const remove = () => {
    if (!onRemove) return;
    setBusy(true);
    onRemove().then(
      () => setBusy(false),
      (e: unknown) => {
        setBusy(false);
        toast(t("thread.members.remove_failed", { name: agent.label }), { description: e instanceof Error ? e.message : String(e), type: "error" });
      },
    );
  };
  return (
    <div data-agent-rights={agent.name} className={bare ? "" : "mb-1 ml-9 divide-y divide-border/60 border-y border-border/60"}>
      {rightRows(t).map(({ right, label: short }) => {
        const label = labels?.[right] ?? short;
        const value = agent.rights[right];
        const choice = holderChoice(value);
        // One person alone, as their name; several, as a count.
        const named = Array.isArray(value) ? (value.length === 1 ? (people.find((p) => p.id === value[0])?.label ?? null) : null) : null;
        const solo = Array.isArray(value) && value.length === 1 && named ? `person:${value[0]}` : null;
        const options: { value: string; label: string }[] = [
          ...choices,
          ...people.map((p) => ({ value: `person:${p.id}`, label: p.me ? t("thread.members.only_you") : t("thread.members.only_person", { name: p.label }) })),
          ...(choice === "named" && !solo ? [{ value: "named", label: holdersLabel(value, t) }] : []),
        ];
        const current = solo ?? choice;
        return (
          <div key={right} data-agent-right={right} className="flex h-8 items-center justify-between gap-3 pr-1 pl-1 text-[12.5px]">
            <span className="text-muted-foreground">{label}</span>
            {onSetRights ? (
              <Select<string>
                aria-label={t("thread.members.right_select_label", { label, agent: agent.label })}
                value={current}
                disabled={busy}
                options={options}
                onValueChange={(v) => {
                  if (v === "named" || v === current) return;
                  const next = v.startsWith("person:") ? [v.slice("person:".length)] : v;
                  setBusy(true);
                  onSetRights(agent.name, { [right]: next }).then(
                    () => setBusy(false),
                    (e: unknown) => {
                      setBusy(false);
                      toast(t("thread.members.change_right_failed", { right: label.toLowerCase(), agent: agent.label }), {
                        description: e instanceof Error ? e.message : String(e),
                        type: "error",
                      });
                    },
                  );
                }}
                className="h-7 min-w-0 border-0 bg-transparent px-1.5 text-[12.5px] shadow-none hover:bg-accent dark:bg-transparent"
              />
            ) : (
              <span data-agent-right-value="" className="px-1.5">
                {holdersLabel(value)}
              </span>
            )}
          </div>
        );
      })}
      {onRemove ? (
        <div className="flex h-8 items-center justify-end pr-1">
          <button
            type="button"
            data-remove-agent={agent.name}
            disabled={busy}
            onClick={remove}
            className="cursor-default rounded-lg px-1.5 text-[12.5px] text-destructive outline-none hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring/60 disabled:opacity-50"
          >
            {t("thread.members.remove_from_space")}
          </button>
        </div>
      ) : null}
    </div>
  );
}

function FoldButton({ folded, onFold }: { folded: boolean; onFold: (folded: boolean) => void }) {
  const t = useT();
  const label = folded ? t("thread.members.show_people") : t("thread.members.hide_people");
  return (
    <Tooltip content={label} side="left">
      <button
        type="button"
        aria-label={label}
        data-members-fold=""
        onClick={() => onFold(!folded)}
        className="inline-flex size-7 cursor-default items-center justify-center rounded-lg text-muted-foreground outline-none hover:bg-background hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60"
      >
        {folded ? <PanelRightOpenIcon className="size-4" /> : <PanelRightCloseIcon className="size-4" />}
      </button>
    </Tooltip>
  );
}
