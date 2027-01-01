// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { Link } from "@tanstack/react-router";
import {
  ArrowLeftIcon,
  ArrowUpIcon,
  CheckIcon,
  ChevronDownIcon,
  EyeIcon,
  HandIcon,
  Loader2Icon,
  Maximize2Icon,
  Minimize2Icon,
  RotateCwIcon,
  Trash2Icon,
  TriangleAlertIcon,
  UserPlusIcon,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import {
  createReport,
  reportMailto,
  setupCard,
  useAgents,
  useAgentTimeline,
  useBridge,
  useMachines,
  useSession,
  useShareSheet,
  useSpaceDetail,
  useSpaces,
  type AgentTimeline,
  type Space,
} from "@/bridge";
import { Timeline } from "@/components/agents/timeline";
import { CuaKey } from "@/components/cua-key";
import { DiagnosticReportDialog } from "@/components/diagnostic-report-dialog";
import { OsIcon } from "@/components/os-icon";
import { StreamSurface } from "@/components/space-detail/stream-surface";
import { ConfirmDialog } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { toastError } from "@/components/ui/toast";
import { useConnectors } from "@/hooks/use-connectors";
import {
  keepTranscript,
  postToSpaceThread,
  retryTarget,
  startErrorView,
  taskState,
  TASK_STATE_TEXT,
  taskTitle,
  updateAskTask,
  useAskTasks,
  type AskTask,
  type TaskState,
  type TaskWhere,
} from "@/lib/ask-first";
import { t as tr, useT } from "@/i18n";
import { isImeKey } from "@/lib/ime";
import { createLine, createProgress, spaceState } from "@/lib/spaces";
import { cn } from "@/lib/utils";

import { agentName, AppMark, TASK_AGENTS, WherePicker } from "./ask-box";
import { ImportedTaskView } from "./imported-task";
import { StateDot, taskRun } from "./home";
import { useWherePick } from "./this-mac-confirm";
import { useReply } from "./use-reply";
import { useStartTask } from "./use-start-task";
import { useWhereOptions } from "./where-options";
import { hostOs, thisComputerLabel, thisComputerText } from "@/lib/host-labels";
import { THIS_COMPUTER, thisComputerSubtitle } from "@/lib/machines";

/** What the agent is told when the person hands the computer back. */
/** How long a sent reply may take to show in the run before the thread trusts the run's status again (ms). */
const REPLY_GRACE_MS = 15_000;

export const HAND_BACK_TEXT = "I used the computer myself and have handed it back to you. Look at the screen to see what changed, then carry on.";

/**
 * One task's conversation (CUA-2346): the run's `Timeline` beside the
 * computer's live screen. Cua's own lines (getting the computer ready, a
 * failure, the ending) carry the Cua key; the agent asks in the thread when
 * it needs you, and you can take over the screen and hand it back.
 */
export function AskFirstTask({ taskId }: { taskId: string }) {
  const t = useT();
  const task = useAskTasks().find((x) => x.id === taskId);
  if (!task) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 text-center">
        <p className="text-[14px] text-muted-foreground">{t("home.task.not_here")}</p>
        <Button variant="outline" render={<Link to="/home" />}>
          {t("home.task.back_home")}
        </Button>
      </div>
    );
  }
  // A chat picked from "Pick up where you left off" (CUA-3319): its earlier messages and the box to continue it.
  if (task.imported) return <ImportedTaskView key={task.id} task={{ ...task, imported: task.imported }} />;
  return <TaskView key={task.id} task={task} />;
}

function TaskView({ task }: { task: AskTask }) {
  const t = useT();
  const { data } = useBridge();
  const { data: spaces, deleteSpace } = useSpaces();
  const { data: agents, sendMessage } = useAgents();
  const { data: session } = useSession();
  const sharing = useShareSheet();
  const { retry } = useStartTask();
  // On this Mac there is no other screen to show, share or take over, and nothing to throw away.
  const space = task.onHost ? undefined : spaces?.find((s) => s.id === task.spaceId);
  const pending = task.pendingId ? spaces?.find((s) => s.id === task.pendingId) : undefined;
  const ref = task.runId && task.spaceId && task.ending !== "thrown" ? { spaceId: task.spaceId, runId: task.runId } : null;
  const live = useAgentTimeline(ref);
  const saved = useMemo<AgentTimeline | null>(
    () =>
      task.transcript
        ? { items: task.transcript, status: task.lastStatus, phase: "", caughtUp: true, isLoading: false, error: null, unsupported: false, lastEventMs: null }
        : null,
    [task.transcript, task.lastStatus],
  );
  const timeline = saved ?? live;
  const run = taskRun(agents?.runs, task);
  // A reply just sent reads as working until the run writes its new turn
  // (otherwise the old "done" or ask would show for a moment).
  const [sentMs, setSentMs] = useState<number | null>(null);
  const [, tick] = useState(0);
  const awaiting = sentMs !== null && (timeline.lastEventMs ?? 0) < sentMs && Date.now() - sentMs < REPLY_GRACE_MS;
  useEffect(() => {
    if (!awaiting) return;
    const timer = setTimeout(() => tick((n) => n + 1), REPLY_GRACE_MS);
    return () => clearTimeout(timer);
  }, [awaiting]);
  const read = taskState(
    task,
    ref ? { status: timeline.status ?? run?.status ?? null, needsYou: Boolean(run?.needsYou), lastEventMs: timeline.lastEventMs } : null,
  );
  const state: TaskState = awaiting && (read === "done" || read === "needs-you" || read === "kept") ? "working" : read;
  const [mode, setMode] = useState<"watch" | "control">("watch");
  const [big, setBig] = useState(false);
  const [throwing, setThrowing] = useState(false);
  const [throwingAway, setThrowingAway] = useState(false);
  // The list says so too, when the page was left and opened again meanwhile.
  const deleting = throwingAway || space?.status === "deleting";
  const replyRef = useRef<HTMLTextAreaElement>(null);
  const name = agentName(task.agent);

  // A thrown-away or failed task has no screen to control.
  useEffect(() => {
    if (!space && mode === "control") setMode("watch");
  }, [space, mode]);

  const send = async (text: string): Promise<boolean> => {
    if (!ref) return false;
    const at = Date.now();
    setSentMs(at);
    try {
      await sendMessage(ref, text);
    } catch (e) {
      setSentMs((ms) => (ms === at ? null : ms));
      toastError(t("home.task.send_failed", { name }))(e);
      return false;
    }
    // Only what the agent got: a failed reply sent again must not be in the thread twice.
    void postToSpaceThread(data, task.spaceId, text);
    return true;
  };
  const { reply, setReply, sending, submit } = useReply(send);
  const canSend = Boolean(ref && reply.trim()) && !sending && !deleting;
  const takeOver = () => {
    setMode("control");
    setBig(true);
  };
  const handBack = () => {
    setMode("watch");
    setBig(false);
    void send(HAND_BACK_TEXT);
  };
  const keep = () => updateAskTask(task.id, { ending: "kept", endedMs: Date.now() });
  const throwAway = async () => {
    if (!task.spaceId || deleting) return;
    setThrowingAway(true);
    // The conversation is copied while the computer still has it; the task is thrown away only once the computer is gone.
    updateAskTask(task.id, { transcript: keepTranscript(timeline.items), lastStatus: timeline.status });
    try {
      await deleteSpace(task.spaceId);
      updateAskTask(task.id, { ending: "thrown", endedMs: Date.now() });
    } catch (e) {
      updateAskTask(task.id, { transcript: null, lastStatus: null });
      toastError(t("home.task.throw_failed"))(e);
    }
    setThrowingAway(false);
  };

  const footer = (
    <ThreadFooter
      task={task}
      state={state}
      timeline={timeline}
      name={name}
      needsYou={run?.needsYou ?? null}
      deleting={deleting}
      onTakeOver={space ? takeOver : undefined}
      onAnswer={() => replyRef.current?.focus()}
      onKeep={keep}
      onThrow={() => setThrowing(true)}
      onRetry={(where) => retry(task, where)}
    />
  );
  const hasThread = timeline.items.length > 0;

  return (
    <div className="flex h-full flex-col" data-ask-first-task={task.id} data-task-state={state}>
      <header className="flex h-16 shrink-0 items-center gap-3 border-b px-8">
        <Button variant="ghost" className="-ml-2 h-9" render={<Link to="/home" />}>
          <ArrowLeftIcon /> {t("home.task.home")}
        </Button>
        <AppMark agent={task.agent} size={32} />
        <div className="min-w-0 flex-1">
          <h2 className="truncate text-[15px] font-semibold">{taskTitle(task.prompt)}</h2>
          <p className="flex items-center gap-2 text-[13px] text-muted-foreground">
            <StateDot state={state} /> {TASK_STATE_TEXT[state]}
          </p>
        </div>
        {space ? (
          <Button
            variant="outline"
            className="h-10"
            onClick={() => void sharing.open(space, session?.signedIn ?? false).catch(toastError(t("home.task.share_failed")))}
          >
            <UserPlusIcon /> {t("home.task.share")}
          </Button>
        ) : null}
      </header>
      {mode === "control" ? (
        <div className="flex min-h-12 shrink-0 items-center gap-3 border-b bg-brand-surface px-8 text-[13px]" role="status">
          <HandIcon className="size-4" />
          <span className="flex-1">{t("home.task.controls", { name })}</span>
          <Button className="h-9" onClick={handBack}>
            {t("home.task.hand_back", { name })}
          </Button>
        </div>
      ) : null}
      <div className="flex min-h-0 flex-1">
        <div className={cn("flex min-w-0 flex-col", big ? "w-[420px] shrink-0 border-r" : "flex-1")}>
          {hasThread ? (
            <Timeline className="flex-1" timeline={timeline} footer={footer} />
          ) : (
            <div className="min-h-0 flex-1 overflow-y-auto">
              <div className="mx-auto flex max-w-[720px] flex-col justify-end gap-6 px-8 pt-8 pb-6" style={{ minHeight: "100%" }}>
                <div className="flex justify-end">
                  <div className="max-w-[85%] rounded-2xl rounded-br-md bg-muted px-3.5 py-2 text-[13px] leading-[1.55] whitespace-pre-wrap">{task.prompt}</div>
                </div>
                {task.error ? null : <Starting pending={pending} space={space} name={name} onHost={Boolean(task.onHost)} />}
                {footer}
              </div>
            </div>
          )}
          {task.ending !== "thrown" ? (
            <div className="shrink-0 px-8 pb-6">
              <div className="mx-auto flex min-h-14 max-w-[720px] items-end gap-2 rounded-2xl border bg-card py-1.5 pr-1.5 pl-5 shadow-xs dark:bg-white/[0.03]">
                <textarea
                  ref={replyRef}
                  value={reply}
                  disabled={!ref || deleting}
                  rows={1}
                  onChange={(e) => setReply(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && !e.shiftKey && !isImeKey(e.nativeEvent)) {
                      e.preventDefault();
                      void submit();
                    }
                  }}
                  aria-label={t("home.task.reply_to", { name })}
                  placeholder={
                    state === "needs-you"
                      ? t("home.task.answer_in_words")
                      : state === "done" || state === "kept"
                        ? t("home.task.follow_up")
                        : t("home.task.reply_to", { name })
                  }
                  className="min-h-11 flex-1 resize-none self-center bg-transparent py-2.5 text-[14px] outline-none placeholder:text-muted-foreground disabled:opacity-60"
                />
                <button
                  type="button"
                  aria-label={t("home.task.send")}
                  disabled={!canSend}
                  onClick={() => void submit()}
                  className={cn(
                    "flex size-11 shrink-0 items-center justify-center rounded-full",
                    canSend ? "bg-primary text-primary-foreground" : "bg-foreground/10 text-muted-foreground",
                  )}
                >
                  {sending ? <Loader2Icon className="size-5 animate-spin" /> : <ArrowUpIcon className="size-5" />}
                </button>
              </div>
            </div>
          ) : null}
        </div>
        <aside className={cn("flex shrink-0 flex-col gap-4 overflow-y-auto px-6 pt-8 pb-6", big ? "min-w-0 flex-1" : "w-[440px] border-l")}>
          <Screen
            task={task}
            space={space}
            state={state}
            deleting={deleting}
            mode={mode}
            big={big}
            onMode={(m) => (m === "control" ? takeOver() : mode === "control" ? handBack() : setMode("watch"))}
            onBig={() => setBig((b) => !b)}
          />
          <ComputerCard task={task} space={space} deleting={deleting} />
        </aside>
      </div>
      <ConfirmDialog
        open={throwing}
        onOpenChange={setThrowing}
        title={t("home.task.throw_title")}
        description={t("home.task.throw_description")}
        confirmLabel={t("home.task.throw_it_away")}
        destructive
        onConfirm={() => void throwAway()}
      />
    </div>
  );
}

function CuaLine({ children }: { children: ReactNode }) {
  return (
    <div className="flex items-start gap-3 rounded-xl border bg-card px-5 py-4 shadow-xs">
      <CuaKey size={28} />
      <div className="min-w-0 flex-1 text-[13px] leading-relaxed text-muted-foreground">{children}</div>
    </div>
  );
}

function Starting({ pending, space, name, onHost }: { pending: Space | undefined; space: Space | undefined; name: string; onHost: boolean }) {
  const t = useT();
  const making = pending?.progress;
  const steps = onHost
    ? [{ text: t("home.task.opening_on", { name, computer: thisComputerText() }), done: false, now: true }]
    : [
        { text: t("home.task.making"), done: Boolean(space), now: !space },
        { text: t("home.task.opening_inside", { name }), done: false, now: Boolean(space) },
      ];
  return (
    <div className="rounded-xl border bg-card px-5 py-4 shadow-xs" data-ask-starting="">
      <div className="flex items-center gap-3">
        <CuaKey size={28} />
        <div className="flex-1">
          <div className="text-[15px] font-semibold">
            {onHost ? t("home.task.starting_on", { computer: thisComputerText() }) : t("home.task.getting_ready")}
          </div>
          <div className="text-[13px] text-muted-foreground">
            {onHost
              ? t("home.task.own_files")
              : making?.transfer
                ? createLine(making)
                : making
                  ? t("home.task.progress", { label: making.label, percent: Math.round(createProgress({ progress: making }) * 100) })
                  : t("home.task.usually_under_a_minute")}
          </div>
        </div>
      </div>
      <ol className="mt-4 space-y-3">
        {steps.map((s) => (
          <li key={s.text} className="flex items-center gap-3 text-[14px]">
            {s.done ? (
              <CheckIcon className="size-4 text-success" />
            ) : s.now ? (
              <Loader2Icon className="size-4 animate-spin text-brand-strong" />
            ) : (
              <span className="size-4" />
            )}
            <span className={cn(!s.done && !s.now && "text-muted-foreground")}>{s.text}</span>
          </li>
        ))}
      </ol>
    </div>
  );
}

/**
 * A start that failed, in plain words: what went wrong, Try again and
 * Change computer right in the card, and the core's own words under
 * Details.
 */
export function StartFailed({
  error,
  name,
  agent,
  host,
  onRetry,
}: {
  error: string;
  name: string;
  agent?: string;
  host: boolean;
  onRetry: (where?: TaskWhere) => void;
}) {
  const t = useT();
  const view = startErrorView(error, name, host);
  const { core } = useBridge();
  const connectors = useConnectors();
  // "Connect <app>" in place of Add your key: Settings, Connections' Connect, here; then it starts again by itself.
  const setupId = TASK_AGENTS.find((a) => a.id === agent)?.setupId ?? agent ?? "";
  const card = view.action === "add-key" ? setupCard(core, connectors.input, setupId, name) : null;
  const [connecting, setConnecting] = useState(false);
  const connect = async () => {
    setConnecting(true);
    const outcome = await connectors.connectApp(setupId);
    setConnecting(false);
    if (outcome === "connected") onRetry();
  };
  const { kinds, spaces } = useWhereOptions();
  const [open, setOpen] = useState(false);
  const pick = useWherePick(name);
  // No known cause: Send a report, reviewed in the same sheet a failed Space uses; nothing goes until Send there.
  const { openExternal } = useSession();
  const report = useMemo(
    () => (view.report ? createReport(core, { error, phase: "start", os: host ? hostOs() : "", provider: "local", gpu: false, names: [] }) : null),
    [core, error, host, view.report],
  );
  const [reporting, setReporting] = useState(false);
  return (
    <CuaLine>
      <div data-ask-start-failed={view.action}>
        <div className="mb-1 flex items-center gap-2 text-[15px] font-semibold text-foreground">
          <TriangleAlertIcon className="size-4 text-destructive" /> {card?.title ?? view.title}
        </div>
        <p>{card?.body ?? view.body}</p>
        <div className="mt-3 flex flex-wrap items-center gap-2">
          {view.action === "set-up-host" ? (
            <Button className="h-10 px-4" render={<Link to="/spaces/computer/$computerId" params={{ computerId: THIS_COMPUTER }} />}>
              {t("home.task.open_computer", { computer: thisComputerLabel() })}
            </Button>
          ) : null}
          {view.action === "add-key" ? (
            <Button className="h-10 px-4" disabled={connecting} onClick={() => void connect()} data-ask-connect="">
              {connecting ? <Loader2Icon className="animate-spin" /> : null}
              {connecting ? (card?.connectingLabel ?? t("home.task.connecting")) : (card?.connectLabel ?? t("home.task.connect", { name }))}
            </Button>
          ) : null}
          {view.retry ? (
            <Button
              variant={view.action === "retry" ? "default" : "outline"}
              className="h-10 px-4"
              onClick={() => (host ? pick.choose({ kind: "this-mac" }, onRetry) : onRetry())}
            >
              <RotateCwIcon /> {t("home.task.try_again")}
            </Button>
          ) : null}
          {report ? (
            <Button variant="outline" className="h-10 px-4" data-send-report="" onClick={() => setReporting(true)}>
              {t("home.task.send_report")}
            </Button>
          ) : null}
          <WherePicker
            where={null}
            onWhere={(w) => pick.choose(w, onRetry, () => setOpen(true))}
            open={open}
            onOpenChange={setOpen}
            kinds={kinds}
            spaces={spaces}
            trigger={
              <Button variant={view.action === "change-computer" ? "default" : "outline"} className="h-10 px-4" data-ask-change-computer="">
                {t("home.task.change_computer")} <ChevronDownIcon />
              </Button>
            }
          />
        </div>
        <details className="mt-3 text-[12px]">
          <summary className="cursor-pointer select-none">{t("home.task.details")}</summary>
          <p className="mt-1 font-mono break-words whitespace-pre-wrap">{error}</p>
        </details>
      </div>
      {pick.dialog}
      {report ? (
        <DiagnosticReportDialog
          open={reporting}
          onOpenChange={setReporting}
          report={report}
          onSend={async (subject, parts) => {
            const link = reportMailto(core, { subject, parts }, []);
            if (!link) throw new Error(tr("home.task.report_failed"));
            await openExternal(link);
          }}
        />
      ) : null}
    </CuaLine>
  );
}

function ThreadFooter({
  task,
  state,
  timeline,
  name,
  needsYou,
  deleting,
  onTakeOver,
  onAnswer,
  onKeep,
  onThrow,
  onRetry,
}: {
  task: AskTask;
  state: TaskState;
  timeline: AgentTimeline;
  name: string;
  needsYou: { title: string; detail: string } | null;
  /** Its computer is being thrown away. */
  deleting: boolean;
  onTakeOver?: () => void;
  onAnswer: () => void;
  onKeep: () => void;
  onThrow: () => void;
  onRetry: (where?: TaskWhere) => void;
}) {
  const t = useT();
  return (
    <div className="flex flex-col gap-5" data-ask-footer="">
      {task.error ? <StartFailed error={task.error} name={name} agent={task.agent} host={retryTarget(task).kind === "host"} onRetry={onRetry} /> : null}
      {state === "working" ? (
        <p className="flex items-center gap-2 text-xs text-muted-foreground" role="status">
          <StateDot state="working" />
          {timeline.phase === "responding" ? t("home.task.writing") : timeline.phase === "tool" ? t("home.task.using_computer") : t("home.task.working")}
        </p>
      ) : null}
      {state === "stuck" ? (
        <CuaLine>
          <div className="mb-1 text-[15px] font-semibold text-foreground">{t("home.task.stuck_title")}</div>
          {t("home.task.stuck_body", { name })}
          {onTakeOver ? (
            <div className="mt-3">
              <Button variant="outline" className="h-10" onClick={onTakeOver}>
                <HandIcon /> {t("home.task.take_over")}
              </Button>
            </div>
          ) : null}
        </CuaLine>
      ) : null}
      {state === "needs-you" && needsYou ? (
        <div className="rounded-xl border bg-card px-5 py-4 shadow-xs" data-ask-needs-you="">
          <div className="flex items-start gap-3">
            <AppMark agent={task.agent} size={28} />
            <div className="min-w-0 flex-1">
              <div className="text-[15px] font-semibold">{needsYou.title}</div>
              <div className="mt-1 text-[13px] leading-relaxed text-muted-foreground">{needsYou.detail}</div>
              <div className="mt-4 flex flex-wrap gap-2">
                {onTakeOver ? (
                  <Button className="h-11 px-4" onClick={onTakeOver}>
                    <HandIcon /> {t("home.task.do_on_screen")}
                  </Button>
                ) : null}
                <Button variant="outline" className="h-11 px-4" onClick={onAnswer}>
                  {t("home.task.answer_in_words_button")}
                </Button>
              </div>
            </div>
          </div>
        </div>
      ) : null}
      {state === "done" ? (
        <div className="rounded-xl border bg-card shadow-xs" data-ask-done="">
          <div className="flex items-start gap-3 px-5 py-4">
            <CheckIcon className="mt-0.5 size-5 text-success" />
            <div>
              <div className="text-[15px] font-semibold">{t("home.task.finished", { name })}</div>
              {task.onHost ? <div className="mt-1 text-[13px] text-muted-foreground">{t("home.task.follow_up_below")}</div> : null}
            </div>
          </div>
          {task.onHost ? null : (
            <div className="flex flex-wrap items-center gap-3 border-t px-5 py-3">
              <span className="flex-1 text-[13px] text-muted-foreground">{t("home.task.still_on")}</span>
              <Button variant="outline" className="h-11 px-4" disabled={deleting} onClick={onKeep}>
                {t("home.task.keep_it")}
              </Button>
              <Button variant="outline" className="h-11 px-4" disabled={deleting} onClick={onThrow}>
                {deleting ? <Loader2Icon className="animate-spin" /> : <Trash2Icon />} {t("home.task.throw_it_away")}
              </Button>
            </div>
          )}
        </div>
      ) : null}
      {state === "kept" ? <p className="text-[12px] text-muted-foreground">{t("home.task.kept")}</p> : null}
      {state === "thrown" ? <p className="text-[12px] text-muted-foreground">{t("home.task.thrown_period")}</p> : null}
    </div>
  );
}

function Screen({
  task,
  space,
  state,
  deleting,
  mode,
  big,
  onMode,
  onBig,
}: {
  task: AskTask;
  space: Space | undefined;
  state: TaskState;
  deleting: boolean;
  mode: "watch" | "control";
  big: boolean;
  onMode: (m: "watch" | "control") => void;
  onBig: () => void;
}) {
  const t = useT();
  const detail = useSpaceDetail(space, null).detail;
  // A task that never started shows no screen: there is nothing of its to watch.
  const on = space && state !== "didnt-start" ? spaceState(space) === "running" : false;
  // The header already says "Didn't start": the empty screen only says nothing ran there.
  const caption =
    state === "didnt-start"
      ? t("home.task.nothing_ran")
      : deleting
        ? t("spaces.status.deleting")
        : !space
          ? task.ending === "thrown"
            ? t("home.task.thrown")
            : task.onHost
              ? state === "working" || state === "stuck"
                ? t("home.task.working_on", { computer: thisComputerText() })
                : TASK_STATE_TEXT[state]
              : t("home.task.not_ready")
          : state === "needs-you"
            ? t("home.task.waiting_for_you")
            : state === "working" || state === "stuck"
              ? t("home.task.live")
              : state === "failed"
                ? TASK_STATE_TEXT.failed
                : t("home.task.finished_short");
  return (
    <div
      className={cn(
        "overflow-hidden rounded-xl border bg-card shadow-xs",
        state === "needs-you" && mode === "watch" && "ring-2 ring-warning/70",
        mode === "control" && "ring-2 ring-brand",
      )}
      data-ask-screen={mode}
    >
      {space && on ? (
        <StreamSurface
          spaceId={space.id}
          os={space.os}
          canStream={detail?.canStream ?? false}
          previewText={detail?.previewText ?? ""}
          interactive={mode === "control"}
          className="aspect-[16/10] w-full rounded-none border-0"
        />
      ) : (
        <div className="flex aspect-[16/10] flex-col items-center justify-center gap-1 bg-thumb text-[13px] text-muted-foreground">
          <span className="flex items-center">
            <OsIcon os={task.os} className="mr-2 size-5" />
            {caption}
          </span>
          {/* On this Mac the agent doesn't stop to ask: the one-time confirm said so, this keeps it in view. */}
          {!space && task.onHost && (state === "working" || state === "stuck") ? <span data-ask-no-asking="">{t("home.task.wont_ask")}</span> : null}
        </div>
      )}
      {/* The empty screen shows the caption already: the bar under it carries the live controls only. */}
      {space && on ? (
        <div className="flex min-h-12 items-center gap-2 px-3">
          <span className="min-w-0 flex-1 truncate text-[13px] text-muted-foreground">{caption}</span>
          <div className="flex rounded-lg border p-0.5 text-[13px]" role="group" aria-label={t("home.task.screen")}>
            <button
              type="button"
              aria-pressed={mode === "watch"}
              onClick={() => onMode("watch")}
              className={cn("flex h-8 items-center gap-1.5 rounded-md px-2.5", mode === "watch" && "bg-foreground/[0.08] font-medium")}
            >
              <EyeIcon className="size-3.5" /> {t("home.task.watch")}
            </button>
            <button
              type="button"
              aria-pressed={mode === "control"}
              onClick={() => onMode("control")}
              className={cn("flex h-8 items-center gap-1.5 rounded-md px-2.5", mode === "control" && "bg-brand-surface font-medium")}
            >
              <HandIcon className="size-3.5" /> {t("home.task.take_over")}
            </button>
          </div>
          <Button variant="ghost" size="icon" aria-label={big ? t("home.task.make_smaller") : t("home.task.make_bigger")} onClick={onBig}>
            {big ? <Minimize2Icon /> : <Maximize2Icon />}
          </Button>
        </div>
      ) : null}
    </div>
  );
}

function ComputerCard({ task, space, deleting }: { task: AskTask; space: Space | undefined; deleting: boolean }) {
  const t = useT();
  const { data: machines } = useMachines();
  const os = task.os === "macos" ? "Mac" : task.os === "windows" ? "Windows" : "Linux";
  // This computer's card says what it is (its model, or its OS), not its title a second time.
  const line = task.onHost
    ? thisComputerSubtitle(machines, thisComputerLabel())
    : deleting
      ? t("spaces.status.deleting")
      : !space
        ? task.ending === "thrown"
          ? t("home.task.thrown")
          : task.error
            ? t("home.task.not_made")
            : t("home.task.getting_ready_short")
        : spaceState(space) === "running"
          ? t("home.task.on")
          : t("home.task.off");
  return (
    <div className="rounded-xl border bg-card text-[13px] shadow-xs">
      <div className="flex min-h-12 items-center gap-3 px-4 py-2">
        <OsIcon os={task.os} className="size-4 text-muted-foreground" />
        <div className="min-w-0 flex-1">
          <div className="font-medium">{task.onHost ? thisComputerLabel() : space ? space.name : t("home.task.computer_for_task", { os })}</div>
          {line ? <div className="text-muted-foreground">{line}</div> : null}
        </div>
        {space ? (
          <Button variant="ghost" size="sm" render={<Link to="/spaces/$spaceId" params={{ spaceId: space.id }} />}>
            {t("home.task.open")}
          </Button>
        ) : null}
      </div>
    </div>
  );
}
