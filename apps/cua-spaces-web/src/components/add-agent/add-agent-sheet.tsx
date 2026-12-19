// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * "Add an agent" (CUA-2264): two rows. Start an agent here runs one inside
 * the Space (`agent_add`; it sleeps until someone @mentions it). Connect
 * your own agent gives one line to paste into the agent you already use:
 * `Join my Cua Space "<name>": https://cua.ai/join/<code>`. Its code works
 * once, for this Space only, and expires; the sheet waits for the agent and
 * closes by itself when it joins, and offers a new code when it expires.
 *
 * Reusable: "+" in In this Space opens it for that Space; the Agents tab's
 * New agent opens it with `spaces`, and the title becomes a Space picker.
 */

import { CheckIcon, ChevronLeftIcon, ChevronRightIcon, LinkIcon, Loader2Icon, PlayIcon, UserPlusIcon } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { setupCard, threadOpAvailable, useBridge, type ThreadRole } from "@/bridge";
import { TASK_AGENTS } from "@/components/ask-first/task-agents";
import { HarnessMark, HARNESSES, harnessInfo } from "@/components/space-thread/harness-marks";
import { Button } from "@/components/ui/button";
import { Dialog, DialogDescription, DialogPopup, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { PromptBox } from "@/components/ui/prompt-box";
import { Select } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { toast } from "@/components/ui/toast";
import { useConnectors } from "@/hooks/use-connectors";
import { t as tr, useT } from "@/i18n";
import { cn } from "@/lib/utils";

import { useJoinCode, type JoinSettings } from "./use-join-code";

export interface AddAgentSpace {
  id: string;
  name: string;
}

type Stage = "pick" | "start" | "connect";
export type AddAgentStage = Stage;

/**
 * Start an agent here lists these, in this order. Each is a harness id of the
 * Rust registry (`cua_agents::harness`), the id `agent_add` takes verbatim;
 * a drift guard test keeps the two in step. Cursor and T3 Code are not
 * harnesses a Space can start, so they are not offered here.
 */
export const START_HARNESSES = ["hermes", "claude-code", "openai-codex", "openclaw"] as const;
const START_NAMES: Record<string, string> = { hermes: "Hermes Agent", "claude-code": "Claude Code", "openai-codex": "Codex CLI", openclaw: "OpenClaw" };
const SHORT: Record<string, string> = { hermes: "Hermes", "claude-code": "Claude Code", "openai-codex": "Codex", openclaw: "OpenClaw" };
const HANDLE: Record<string, string> = { hermes: "hermes", "claude-code": "claude", "openai-codex": "codex", openclaw: "openclaw" };

/** A free handle for a new member: `hermes`, else `hermes-2`, ... */
export function freeHandle(base: string, taken: readonly string[]): string {
  const set = new Set(taken.map((t) => t.toLowerCase()));
  if (!set.has(base)) return base;
  for (let n = 2; ; n++) if (!set.has(`${base}-${n}`)) return `${base}-${n}`;
}

const expiresOptions = (t: typeof tr) => [
  { value: 900, label: t("agents.add.expires_15m") },
  { value: 3600, label: t("agents.add.expires_1h") },
  { value: 86_400, label: t("agents.add.expires_1d") },
];
const taskOptions = (t: typeof tr): { value: JoinSettings["canTask"]; label: string }[] => [
  { value: "members", label: t("agents.add.tasks_members") },
  { value: "owner", label: t("agents.add.tasks_owner") },
];

export function AddAgentSheet({
  open,
  onOpenChange,
  space,
  spaces,
  onSpaceChange,
  role,
  taken = [],
  initialStage = "pick",
  onShare,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** The Space the agent joins (null: none picked yet). */
  space: AddAgentSpace | null;
  /** With these, the title is a Space picker (the Agents tab's New agent). */
  spaces?: readonly AddAgentSpace[];
  onSpaceChange?: (id: string) => void;
  /** Your role in the Space (null: a daemon that doesn't say, the owner's). */
  role: ThreadRole | null;
  /** Handles already used in the Space (Start picks a free one). */
  taken?: readonly string[];
  /** Open straight on a row (the Agents tab's empty state). */
  initialStage?: Stage;
  /** Share the Space with a person or your team instead (this sheet gives way to Share). */
  onShare?: () => void;
}) {
  const t = useT();
  const { data } = useBridge();
  const [stage, setStage] = useState<Stage>("pick");
  useEffect(() => {
    if (open) setStage(initialStage);
  }, [open, initialStage]);
  const canStart = !!data && threadOpAvailable(data.mode, "thread.agentAdd");
  const canConnect = !!data && threadOpAvailable(data.mode, "thread.joinCodeCreate");
  const close = () => onOpenChange(false);

  const title = (text: string, back?: boolean) => (
    <DialogTitle className="flex items-center gap-1.5 text-[15px] font-semibold">
      {back ? (
        <button
          type="button"
          aria-label={t("agents.add.back")}
          data-add-agent-back=""
          onClick={() => setStage("pick")}
          className="-ml-1.5 inline-flex size-6 cursor-default items-center justify-center rounded-lg text-muted-foreground outline-none hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60"
        >
          <ChevronLeftIcon className="size-4" />
        </button>
      ) : null}
      {text}
    </DialogTitle>
  );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogPopup data-add-agent={stage} className="top-[12vh] w-[min(600px,calc(100vw-2rem))] bg-popover">
        <div className="px-6 pt-5 pb-5">
          {stage === "pick" ? (
            <>
              <DialogTitle className="flex items-center gap-1.5 text-[15px] font-semibold">
                {spaces && onSpaceChange ? (
                  <>
                    {t("agents.add.title_prefix")}{" "}
                    <Select<string>
                      aria-label={t("agents.add.space_label")}
                      value={space?.id ?? ""}
                      options={spaces.map((s) => ({ value: s.id, label: s.name }))}
                      onValueChange={onSpaceChange}
                      className="h-7 min-w-0 border-0 bg-muted px-2 text-[15px] font-semibold shadow-none dark:bg-muted"
                    />
                  </>
                ) : (
                  t("agents.add.title", { space: space?.name ?? "" })
                )}
              </DialogTitle>
              <DialogDescription className="mt-1 text-[13px] text-muted-foreground">{t("agents.add.description")}</DialogDescription>
              <div className="mt-3">
                {/* Only what this build can do: an option that hasn't shipped isn't shown at all. */}
                {canStart ? (
                  <Row
                    data="start"
                    icon={<PlayIcon className="size-3.5" />}
                    title={t("agents.add.start_title")}
                    detail={t("agents.add.start_detail")}
                    disabled={!space}
                    onClick={() => setStage("start")}
                  />
                ) : null}
                {canConnect ? (
                  <Row
                    data="connect"
                    icon={<LinkIcon className="size-3.5" />}
                    title={t("agents.add.connect_title")}
                    detail={t("agents.add.connect_detail")}
                    disabled={!space}
                    onClick={() => setStage("connect")}
                  />
                ) : null}
                {onShare ? (
                  <Row
                    data="share"
                    icon={<UserPlusIcon className="size-3.5" />}
                    title={t("agents.add.share_title")}
                    detail={t("agents.add.share_detail")}
                    onClick={onShare}
                  />
                ) : null}
              </div>
              <div className="mt-4 flex items-center justify-between gap-4">
                <span className="flex items-center gap-1" data-add-agent-marks="">
                  {HARNESSES.map((h) => (
                    <span key={h.id} title={h.name} className="block overflow-hidden rounded-[5px]">
                      <HarnessMark harness={h.id} px={18} />
                    </span>
                  ))}
                </span>
                <span className="text-xs text-muted-foreground">{t("agents.add.any_agent_note")}</span>
              </div>
            </>
          ) : stage === "start" && space ? (
            <StartAgent space={space} taken={taken} title={title(t("agents.add.start_title"), true)} onDone={close} />
          ) : stage === "connect" && space ? (
            <ConnectAgent space={space} role={role} open={open} title={title(t("agents.add.connect_title"), true)} onDone={close} />
          ) : null}
        </div>
      </DialogPopup>
    </Dialog>
  );
}

function Row({
  icon,
  title,
  detail,
  onClick,
  disabled,
  data,
}: {
  icon: ReactNode;
  title: string;
  detail: string;
  onClick: () => void;
  disabled?: boolean;
  data: string;
}) {
  return (
    <button
      type="button"
      data-add-row={data}
      disabled={disabled}
      onClick={onClick}
      className="-mx-2 flex h-11 w-[calc(100%+1rem)] cursor-default items-center gap-3 rounded-lg px-2 text-left outline-none hover:bg-accent focus-visible:bg-accent disabled:opacity-50 disabled:hover:bg-transparent"
    >
      <span className="flex size-7 shrink-0 items-center justify-center rounded-lg bg-muted text-muted-foreground">{icon}</span>
      <span className="w-44 shrink-0 text-[13px]">{title}</span>
      <span className="min-w-0 flex-1 truncate text-xs text-muted-foreground">{detail}</span>
      <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground/60" />
    </button>
  );
}

function Setting({ label, children, htmlFor }: { label: string; children: ReactNode; htmlFor?: string }) {
  return (
    <div className="flex h-10 items-center justify-between gap-4">
      <label htmlFor={htmlFor} className="text-[13px]">
        {label}
      </label>
      {children}
    </div>
  );
}

const PICK = "h-7 min-w-0 border-0 bg-muted px-2.5 text-[12.5px] shadow-none dark:bg-muted";

/** Start an agent here: today's agent_add, in the Space on your keys. */
function StartAgent({ space, taken, title, onDone }: { space: AddAgentSpace; taken: readonly string[]; title: ReactNode; onDone: () => void }) {
  const t = useT();
  const { core, data } = useBridge();
  const connectors = useConnectors();
  const [harness, setHarness] = useState<string>(START_HARNESSES[0]);
  const [name, setName] = useState(() => freeHandle(HANDLE[START_HARNESSES[0]]!, taken));
  const [edited, setEdited] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const pick = (h: string) => {
    setHarness(h);
    setError(null);
    if (!edited) setName(freeHandle(HANDLE[h]!, taken));
  };
  // Before Start, not after the first task: no connected provider works with this agent (keys read).
  const setupId = TASK_AGENTS.find((a) => a.id === harness)?.setupId ?? harness;
  const providers = connectors.view?.providers ?? [];
  const hasProvider = providers.some((p) => p.state === "connected" && p.worksWith.some((w) => w.agent === setupId));
  const needsKey = connectors.keysReady && !hasProvider ? (setupCard(core, connectors.input, setupId, START_NAMES[harness] ?? harness)?.body ?? null) : null;
  const start = () => {
    if (!data || !name.trim()) return;
    setBusy(true);
    setError(null);
    data.call("thread.agentAdd", { spaceId: space.id, name: name.trim().toLowerCase(), harness }).then(
      () => {
        setBusy(false);
        toast(t("agents.add.started_toast", { agent: SHORT[harness], space: space.name }), {
          description: t("agents.add.started_toast_description", { handle: name.trim().toLowerCase() }),
        });
        onDone();
      },
      (e: unknown) => {
        setBusy(false);
        setError(e instanceof Error ? e.message : String(e));
      },
    );
  };
  return (
    <>
      {title}
      <DialogDescription className="mt-1 text-[13px] text-muted-foreground">{t("agents.add.start_description", { space: space.name })}</DialogDescription>
      <div className="mt-3" role="radiogroup" aria-label={t("agents.add.agent_group_label")}>
        {START_HARNESSES.map((h) => (
          <button
            key={h}
            type="button"
            role="radio"
            aria-checked={harness === h}
            data-start-harness={h}
            onClick={() => pick(h)}
            className={cn(
              "-mx-2 flex h-11 w-[calc(100%+1rem)] cursor-default items-center gap-3 rounded-lg px-2 text-left outline-none hover:bg-accent focus-visible:bg-accent",
              harness === h && "bg-accent",
            )}
          >
            <span className="block overflow-hidden rounded-lg">
              <HarnessMark harness={h} px={24} />
            </span>
            <span className="text-[13px]">{START_NAMES[h]}</span>
            <span className="flex-1 text-xs text-muted-foreground">{harnessInfo(h)?.maker}</span>
            {harness === h ? <CheckIcon className="size-4 text-brand" /> : null}
          </button>
        ))}
      </div>
      <Setting label={t("agents.add.name_label")} htmlFor="add-agent-name">
        <Input
          id="add-agent-name"
          data-start-name=""
          value={name}
          onChange={(e) => {
            setEdited(true);
            setError(null);
            setName(e.target.value);
          }}
          onKeyDown={(e) => e.key === "Enter" && start()}
          className="h-7 w-40 border-0 bg-muted text-[12.5px] shadow-none dark:bg-muted"
        />
      </Setting>
      {needsKey ? (
        <p data-start-needs-key="" className="mt-1 text-xs text-muted-foreground">
          {needsKey}
        </p>
      ) : null}
      {error ? (
        <p data-start-error="" className="mt-1 text-xs text-destructive">
          {error}
        </p>
      ) : null}
      <div className="mt-4 flex justify-end gap-2">
        <Button variant="secondary" onClick={onDone}>
          {t("agents.add.cancel")}
        </Button>
        <Button data-start-agent="" disabled={busy || !name.trim()} onClick={start}>
          {busy ? t("agents.add.starting") : t("agents.add.start_button", { agent: SHORT[harness] })}
        </Button>
      </div>
    </>
  );
}

/** Connect your own agent: the one line with Copy, its settings, and the wait for the agent. */
function ConnectAgent({
  space,
  role,
  open,
  title,
  onDone,
}: {
  space: AddAgentSpace;
  role: ThreadRole | null;
  open: boolean;
  title: ReactNode;
  onDone: () => void;
}) {
  const t = useT();
  const { data } = useBridge();
  const own = role === null || role === "owner";
  // Your own agent in your own Space joins without asking; in someone else's, the owner lets it in.
  const [settings, setSettings] = useState<JoinSettings>({ ttlS: 3600, canTask: "members", askBeforeJoin: !own });
  const stable = useMemo(() => settings, [settings]);
  const { watch, copied, renew, cancel } = useJoinCode(space.id, stable, open);
  const code = "code" in watch ? watch.code : null;

  // It joined (or asks to, in the thread): the sheet's work is done, once.
  const finished = useRef(false);
  useEffect(() => {
    if (watch.kind !== "joined" || finished.current) return;
    finished.current = true;
    if (watch.state === "pending_approval") toast(t("agents.add.asking_to_join"), { description: t("agents.add.asking_to_join_description") });
    onDone();
  }, [watch, onDone, t]);

  const waiting = watch.kind === "waiting";
  const set = (patch: Partial<JoinSettings>) => setSettings((s) => ({ ...s, ...patch }));
  return (
    <>
      {title}
      <DialogDescription className="mt-1 text-[13px] text-muted-foreground">{t("agents.add.connect_description")}</DialogDescription>
      <PromptBox
        className="mt-4"
        aria-label={t("agents.add.join_line_label")}
        data-join-line={code?.code ?? ""}
        value={code ? code.line : watch.kind === "failed" ? "" : t("agents.add.making_code")}
        disabled={!code || watch.kind === "expired"}
        copied={waiting}
        onCopy={copied}
      />
      <p className="mt-1.5 text-xs text-muted-foreground">
        {t("agents.add.works_once")}{" "}
        {code ? (
          <button
            type="button"
            data-join-doc={code.url}
            onClick={() => void data?.call("session.openExternal", { url: code.url })}
            className="cursor-default text-brand-strong outline-none hover:underline focus-visible:underline"
          >
            {t("agents.add.what_agent_reads")}
          </button>
        ) : null}
      </p>
      <div className="mt-3">
        <Setting label={t("agents.add.code_expires")}>
          <Select<number>
            aria-label={t("agents.add.code_expires")}
            value={settings.ttlS}
            options={expiresOptions(t)}
            onValueChange={(v) => set({ ttlS: v })}
            className={PICK}
          />
        </Setting>
        <Setting label={t("agents.add.can_task_from")}>
          <Select<JoinSettings["canTask"]>
            aria-label={t("agents.add.can_task_from")}
            value={settings.canTask}
            options={taskOptions(t)}
            onValueChange={(v) => set({ canTask: v })}
            className={PICK}
          />
        </Setting>
        <Setting label={t("agents.add.ask_before_join")} htmlFor="add-agent-ask">
          <Switch id="add-agent-ask" data-join-ask="" checked={settings.askBeforeJoin} onCheckedChange={(v) => set({ askBeforeJoin: v })} />
        </Setting>
      </div>
      {waiting ? (
        <p data-join-waiting="" className="mt-3 flex items-center gap-2 text-[13px] text-muted-foreground">
          <Loader2Icon className="size-3.5 animate-spin" />
          {t("agents.add.waiting_for_agent")}
        </p>
      ) : watch.kind === "expired" ? (
        <p data-join-expired="" className="mt-3 flex items-center gap-3 text-[13px] text-muted-foreground">
          {t("agents.add.code_expired")}
          <Button size="sm" variant="secondary" data-join-renew="" onClick={renew}>
            {t("agents.add.new_code")}
          </Button>
        </p>
      ) : watch.kind === "failed" ? (
        <p data-join-failed="" className="mt-3 flex items-center gap-3 text-[13px] text-destructive">
          {t("agents.add.make_code_failed", { error: watch.error })}
          <Button size="sm" variant="secondary" onClick={renew}>
            {t("agents.add.try_again")}
          </Button>
        </p>
      ) : null}
      <div className="mt-4 flex items-center gap-2">
        <span className="text-xs text-muted-foreground">{t("agents.add.only_this_space")}</span>
        <span className="flex-1" />
        {waiting ? (
          <Button variant="secondary" data-join-done="" onClick={onDone}>
            {t("agents.add.done")}
          </Button>
        ) : (
          <Button
            variant="secondary"
            data-join-cancel=""
            onClick={() => {
              cancel();
              onDone();
            }}
          >
            {t("agents.add.cancel")}
          </Button>
        )}
      </div>
    </>
  );
}
