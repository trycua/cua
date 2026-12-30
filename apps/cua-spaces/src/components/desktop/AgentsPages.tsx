// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  agentsInitial,
  agentsView,
  driveInitial,
  driveView,
  notificationsPlan,
  notificationsView,
  reduceAgents,
  reduceDrive,
  type AccessAuditInput,
  type AgentsAction,
  type AgentsInput,
  type AgentsRequest,
  type ComputerGrantInput,
  type DriveAction,
  type DriveEntryInput,
  type DriveInput,
  type LineView,
  type NotificationInput,
  type OpenFileInput,
  type PersistentAgentInput,
  type RoutineInput,
} from "../../model/persistent";
import type { AgentsBridge } from "../../native/persistent";
import { readSetting, writeSetting } from "../../state/settings";
import { featureSignals } from "../../model/telemetry";
import { telemetryBridge } from "../../native/telemetry";
import { useT } from "../../i18n";

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** One grouped-list line: text, trailing text, up to two buttons, a switch. */
function Line({
  line,
  onAction,
  onSecondary,
  onToggle,
  onOpen,
}: {
  line: LineView;
  onAction?: () => void;
  onSecondary?: () => void;
  onToggle?: () => void;
  onOpen?: () => void;
}) {
  return (
    <div className="st-row" data-testid={`line-${line.id}`}>
      {onOpen ? (
        <button type="button" className="st-label ag-link" onClick={onOpen}>
          {line.text}
        </button>
      ) : (
        <span className="st-label">{line.text}</span>
      )}
      <span className="st-value">{line.trailing}</span>
      {line.on != null && onToggle && (
        <button
          type="button"
          role="switch"
          className="kv-switch"
          aria-checked={line.on}
          aria-label={line.text}
          onClick={onToggle}
        />
      )}
      {line.actionLabel && onAction && (
        <button type="button" className="dw-btn" onClick={onAction}>
          {line.actionLabel}
        </button>
      )}
      {line.secondaryLabel && onSecondary && (
        <button type="button" className="dw-btn" onClick={onSecondary}>
          {line.secondaryLabel}
        </button>
      )}
    </div>
  );
}

function Group({ title, children }: { title?: string; children: React.ReactNode }) {
  return (
    <section className="st-group" aria-label={title}>
      {title && (
        <div className="st-head">
          <h3 className="st-title">{title}</h3>
        </div>
      )}
      <div className="st-rows">{children}</div>
    </section>
  );
}

/** What the page has read. One agent's home and routines carry whose they are. */
interface AgentsPageData {
  agents: PersistentAgentInput[];
  detail: { agentId: string; home: DriveEntryInput[]; routines: RoutineInput[] } | null;
  file: OpenFileInput | null;
  grants: ComputerGrantInput[];
  audit: AccessAuditInput[];
}

const NO_DATA: AgentsPageData = { agents: [], detail: null, file: null, grants: [], audit: [] };

/** The core's input: a home and routines only when they are the selected agent's. */
function agentsInput(data: AgentsPageData, selected: string | null, thisMachine: string | null): AgentsInput {
  const { detail, ...shared } = data;
  const own = detail !== null && detail.agentId === selected ? detail : null;
  return { ...shared, home: own?.home ?? [], routines: own?.routines ?? [], thisMachine };
}

/**
 * "Agents": persistent agents, one line each, and the selected one's
 * memory, routines and access to this computer. The app core decides every
 * word; this loads its input and runs its requests through the daemon.
 */
export function AgentsPage({
  bridge,
  thisMachine,
  now = Date.now,
}: {
  bridge: AgentsBridge;
  thisMachine: string | null;
  now?: () => number;
}) {
  const t = useT("agents");
  const [data, setData] = useState<AgentsPageData>(NO_DATA);
  // Persistent agents adoption: the page was opened.
  useEffect(() => telemetryBridge().recordSignals(featureSignals("agents_page_open")), []);
  const [state, setState] = useState(agentsInitial);
  // What the next action reads: ahead of the render, so two clicks in one
  // frame never start two requests.
  const dataRef = useRef(data);
  const stateRef = useRef(state);
  const v = agentsView(agentsInput(data, state.selected, thisMachine), state, now());

  const patchData = useCallback((patch: Partial<AgentsPageData>) => {
    dataRef.current = { ...dataRef.current, ...patch };
    setData(dataRef.current);
  }, []);
  const reduce = useCallback(
    (action: AgentsAction) => {
      const before = stateRef.current;
      const input = agentsInput(dataRef.current, before.selected, thisMachine);
      stateRef.current = reduceAgents(input, before, action);
      setState(stateRef.current);
    },
    [thisMachine],
  );

  const reloadAgents = useCallback(async () => {
    patchData({ agents: await bridge.agents() });
  }, [bridge, patchData]);

  useEffect(() => {
    void reloadAgents().catch(() => {});
  }, [reloadAgents]);

  const loadDetail = useCallback(
    async (agentId: string) => {
      const [home, routines, access] = await Promise.all([
        bridge.home(agentId),
        bridge.routines(agentId),
        bridge.access(),
      ]);
      // Another agent was selected meanwhile: this answer is not theirs.
      if (stateRef.current.selected !== agentId) return;
      patchData({ detail: { agentId, home, routines }, grants: access.grants, audit: access.audit });
    },
    [bridge, patchData],
  );

  const perform = useCallback(
    async (request: AgentsRequest) => {
      if (request.kind === "load") return loadDetail(request.name);
      let failure: { error: unknown } | null = null;
      try {
        if (request.kind === "read-file") patchData({ file: await bridge.readFile(request.path) });
        else {
          await bridge.run(request);
          if (request.kind === "pause" || request.kind === "resume") await reloadAgents();
          else if (stateRef.current.selected) await loadDetail(stateRef.current.selected);
        }
      } catch (error) {
        failure = { error };
      }
      // An agent selected while this ran could not start its own load.
      for (
        let selected = stateRef.current.selected;
        selected && dataRef.current.detail?.agentId !== selected;
        selected = stateRef.current.selected
      ) {
        try {
          await loadDetail(selected);
        } catch (error) {
          failure ??= { error };
          if (stateRef.current.selected === selected) break;
        }
      }
      if (failure) throw failure.error;
    },
    [bridge, loadDetail, patchData, reloadAgents],
  );

  const send = useCallback(
    async (action: AgentsAction) => {
      const wasBusy = stateRef.current.busy;
      reduce(action);
      if (wasBusy) return;
      // Ending a request can start the next one (the core's queued load).
      for (let request = stateRef.current.request; request; request = stateRef.current.request) {
        try {
          await perform(request);
          reduce({ type: "done" });
        } catch (e) {
          reduce({ type: "failed", error: message(e) });
        }
      }
    },
    [perform, reduce],
  );

  // Until the selected agent's own data is here, "nothing saved" is unknown.
  const loaded = data.detail !== null && data.detail.agentId === state.selected;
  const d = v.detail;
  return (
    <div className="ag-page" aria-busy={v.busy}>
      <Group title={v.title}>
        {v.rows.length === 0 && <p className="st-note">{v.emptyText}</p>}
        {v.rows.map((r) => (
          <div className="st-row" key={r.name} data-selected={r.selected || undefined}>
            <button
              type="button"
              className="st-label ag-link"
              onClick={() => void send({ type: "select", name: r.name })}
            >
              {r.name}
            </button>
            <span className="st-value">
              {r.detail}, {r.state}
            </span>
            <button
              type="button"
              className="dw-btn"
              onClick={() =>
                void send(
                  r.actionLabel === "Resume" ? { type: "resume", name: r.name } : { type: "pause", name: r.name },
                )
              }
            >
              {r.actionLabel}
            </button>
          </div>
        ))}
      </Group>
      {v.error && (
        <p className="st-error" role="alert">
          {v.error}
        </p>
      )}
      {d && (
        <>
          <div className="ag-detail-head">
            <h2>{d.name}</h2>
            <span className="st-note">{d.subtitle}</span>
          </div>
          <div className="ag-tabs" role="tablist">
            {d.tabs.map((t) => (
              <button
                key={t.tab}
                type="button"
                role="tab"
                aria-selected={t.selected}
                className="dw-btn"
                onClick={() => void send({ type: "set-tab", tab: t.tab })}
              >
                {t.label}
              </button>
            ))}
          </div>
          {d.tabs.find((t) => t.selected)?.tab === "memory" && (
            <>
              {d.file ? (
                <Group title={d.file.path}>
                  <pre className="ag-file">{d.file.text}</pre>
                  {d.file.versions.map((l) => (
                    <Line key={l.id} line={l} onAction={() => void send({ type: "restore", version: l.id })} />
                  ))}
                  <div className="st-row">
                    <button type="button" className="dw-btn" onClick={() => void send({ type: "close-file" })}>
                      {d.file.closeLabel}
                    </button>
                  </div>
                </Group>
              ) : (
                <Group>
                  {loaded && d.memory.length === 0 && <p className="st-note">{d.memoryEmpty}</p>}
                  {d.memory.map((l) => (
                    <Line key={l.id} line={l} onOpen={() => void send({ type: "open-file", path: l.id })} />
                  ))}
                </Group>
              )}
            </>
          )}
          {d.tabs.find((t) => t.selected)?.tab === "routines" && (
            <>
              <Group>
                {loaded && d.routines.length === 0 && <p className="st-note">{d.routinesEmpty}</p>}
                {d.routines.map((l) => (
                  <Line
                    key={l.id}
                    line={l}
                    onToggle={() => void send({ type: "toggle-routine", id: l.id })}
                    onAction={() => void send({ type: "remove-routine", id: l.id })}
                  />
                ))}
              </Group>
              <Group>
                <div className="st-row">
                  <input
                    className="dw-input"
                    aria-label={t("agents.routine.title")}
                    placeholder={t("agents.routine.title")}
                    value={d.form.title}
                    onChange={(e) => void send({ type: "set-title", title: e.target.value })}
                  />
                </div>
                <div className="st-row">
                  <input
                    className="dw-input"
                    aria-label={t("agents.routine.prompt")}
                    placeholder={t("agents.routine.prompt")}
                    value={d.form.prompt}
                    onChange={(e) => void send({ type: "set-prompt", prompt: e.target.value })}
                  />
                </div>
                <div className="st-row">
                  <select
                    className="dw-input"
                    aria-label={t("agents.routine.schedule")}
                    value={d.form.schedule}
                    onChange={(e) =>
                      void send({ type: "set-schedule", schedule: e.target.value as "every" | "daily" | "weekly" })
                    }
                  >
                    {d.schedules.map((s) => (
                      <option key={s.id} value={s.id}>
                        {s.text}
                      </option>
                    ))}
                  </select>
                  {d.form.schedule === "every" ? (
                    <input
                      className="dw-input"
                      aria-label={t("agents.routine.minutes")}
                      type="number"
                      min={1}
                      value={d.form.minutes}
                      onChange={(e) => void send({ type: "set-minutes", minutes: Number(e.target.value) })}
                    />
                  ) : (
                    <input
                      className="dw-input"
                      aria-label={t("agents.routine.time")}
                      value={d.form.time}
                      onChange={(e) => void send({ type: "set-time", time: e.target.value })}
                    />
                  )}
                  {d.form.schedule === "weekly" && (
                    <select
                      className="dw-input"
                      aria-label={t("agents.routine.day")}
                      value={d.form.weekday}
                      onChange={(e) => void send({ type: "set-weekday", weekday: e.target.value })}
                    >
                      {["mon", "tue", "wed", "thu", "fri", "sat", "sun"].map((w) => (
                        <option key={w} value={w}>
                          {w}
                        </option>
                      ))}
                    </select>
                  )}
                  <button
                    type="button"
                    className="dw-btn dw-btn-primary"
                    disabled={!d.canAddRoutine}
                    onClick={() => void send({ type: "add-routine" })}
                  >
                    {d.addRoutineLabel}
                  </button>
                </div>
              </Group>
            </>
          )}
          {d.tabs.find((t) => t.selected)?.tab === "access" && (
            <>
              <Group>
                {d.access.length === 0 && <p className="st-note">{d.accessEmpty}</p>}
                {d.access.map((l) => (
                  <Line key={l.id} line={l} onAction={() => void send({ type: "revoke-computer", machine: l.id })} />
                ))}
                {d.allowThisMachineLabel && thisMachine && (
                  <div className="st-row">
                    <button
                      type="button"
                      className="dw-btn"
                      onClick={() => void send({ type: "allow-computer", machine: thisMachine })}
                    >
                      {d.allowThisMachineLabel}
                    </button>
                  </div>
                )}
              </Group>
              {d.audit.length > 0 && (
                <Group>
                  {d.audit.map((l) => (
                    <Line key={l.id} line={l} />
                  ))}
                </Group>
              )}
            </>
          )}
        </>
      )}
    </div>
  );
}

/** How often the Drive page reads the sync status while shown. */
export const DRIVE_SYNC_POLL_MS = 5000;

/**
 * "Volume": the Cua Volume, Open in Finder while it is mounted, the devices
 * syncing it and files two of them wrote, requests waiting for the user,
 * and grants.
 */
export function DrivePage({ bridge, now = Date.now }: { bridge: AgentsBridge; now?: () => number }) {
  const [input, setInput] = useState<DriveInput>({ requests: [], grants: [], mount: null, sync: null, home: null });
  const [state, setState] = useState(driveInitial);
  const stateRef = useRef(state);
  stateRef.current = state;
  const v = driveView({ ...input, nowMs: now() }, state);

  const runRequest = useCallback(
    async (next: typeof state) => {
      const request = next.request;
      if (!request) return;
      try {
        await bridge.runDrive(request);
        // The requests and grants, and the mount and sync status (either
        // may be unavailable: the page then leaves those parts out).
        const [data, mount, sync, home] = await Promise.all([
          bridge.drive(),
          bridge.mountStatus(),
          bridge.syncStatus(),
          bridge.userHome(),
        ]);
        setInput({ ...data, mount, sync, home });
        setState((s) => reduceDrive(s, { type: "done" }));
      } catch (e) {
        setState((s) => reduceDrive(s, { type: "failed", error: message(e) }));
      }
    },
    [bridge],
  );

  useEffect(() => {
    void runRequest(stateRef.current);
  }, [runRequest]);

  useEffect(() => {
    const id = setInterval(() => {
      void bridge.syncStatus().then((sync) => setInput((i) => ({ ...i, sync })));
    }, DRIVE_SYNC_POLL_MS);
    return () => clearInterval(id);
  }, [bridge]);

  const send = useCallback(
    (action: DriveAction) => {
      const before = stateRef.current;
      const next = reduceDrive(before, action);
      setState(next);
      if (!before.busy && next.busy) void runRequest(next);
    },
    [runRequest],
  );

  return (
    <div className="ag-page" aria-busy={v.busy}>
      {v.openLabel && (
        <div className="ag-volume-head">
          <button
            type="button"
            className="dw-btn dw-btn-primary"
            disabled={v.busy}
            onClick={() => send({ type: "open-volume", mounted: v.mountPath })}
          >
            {v.openLabel}
          </button>
          {v.mountLine && <span className="st-note">{v.mountLine}</span>}
        </div>
      )}
      {(v.devices.length > 0 || v.syncNote) && (
        <Group title={v.devicesTitle}>
          {v.devices.map((l) => (
            <Line key={l.id} line={l} />
          ))}
          {v.syncNote && (
            <p className={v.syncError ? "st-error" : "st-note"} role={v.syncError ? "alert" : undefined}>
              {v.syncNote}
            </p>
          )}
        </Group>
      )}
      {v.conflicts.length > 0 && (
        <Group title={v.conflictsTitle}>
          {v.conflicts.map((c) => (
            <div className="st-row" key={c.path} data-testid={`conflict-${c.path}`}>
              <span className="st-label">{c.text}</span>
              <span className="st-value">{c.trailing}</span>
              {c.reveal && c.openLabel && (
                <button
                  type="button"
                  className="dw-btn"
                  disabled={v.busy}
                  onClick={() => send({ type: "reveal", path: c.reveal! })}
                >
                  {c.openLabel}
                </button>
              )}
              <button
                type="button"
                className="dw-btn"
                disabled={v.busy}
                onClick={() => send({ type: "resolve", path: c.path })}
              >
                {c.resolveLabel}
              </button>
            </div>
          ))}
        </Group>
      )}
      {v.requests.length > 0 && (
        <Group title={v.requestsTitle}>
          {v.requests.map((l) => (
            <Line
              key={l.id}
              line={l}
              onAction={() => send({ type: "approve", id: l.id })}
              onSecondary={() => send({ type: "deny", id: l.id })}
            />
          ))}
        </Group>
      )}
      <Group title={v.grantsTitle}>
        {v.grants.length === 0 && <p className="st-note">{v.grantsEmpty}</p>}
        {v.grants.map((l) => (
          <Line key={l.id} line={l} onAction={() => send({ type: "revoke", id: l.id })} />
        ))}
      </Group>
      {v.error && (
        <p className="st-error" role="alert">
          {v.error}
        </p>
      )}
    </div>
  );
}

/** The last-seen marker in the app's settings file. */
export const NOTIFICATIONS_SEEN_KEY = "cua.settings.notificationsSeenMs";

/**
 * Polls the daemon's feed while the app runs and posts what the app core
 * says to post (each entry once, none of the backlog on first run).
 */
export function useAgentNotifications(
  bridge: AgentsBridge,
  post: (title: string, body: string) => Promise<void> | void,
  everyMs = 5000,
): NotificationInput[] {
  const [feed, setFeed] = useState<NotificationInput[]>([]);
  useEffect(() => {
    let stopped = false;
    // Reads overlap when the daemon is slow: one asked before the newest answer is dropped.
    let asked = 0;
    let shown = 0;
    const tick = async () => {
      const read = ++asked;
      try {
        const rows = await bridge.notifications();
        if (stopped || read < shown) return;
        shown = read;
        setFeed(rows);
        const seen = Number(readSetting(NOTIFICATIONS_SEEN_KEY, "0")) || 0;
        const plan = notificationsPlan(rows, seen);
        // Marked before posting: a post may wait on the permission prompt, and the next tick would post it again.
        if (plan.seenMs !== seen) writeSetting(NOTIFICATIONS_SEEN_KEY, String(plan.seenMs));
        for (const n of plan.post) {
          try {
            await post(n.title, n.body);
          } catch {
            // Marked as seen above: one that fails must not take the others with it.
          }
        }
      } catch {
        // The daemon may be starting; try again next tick.
      }
    };
    void tick();
    const id = setInterval(() => void tick(), everyMs);
    return () => {
      stopped = true;
      clearInterval(id);
    };
  }, [bridge, post, everyMs]);
  return feed;
}

/** "Notifications": the feed, one line each, and Mark all read. */
export function NotificationsPage({
  feed,
  bridge,
  now = Date.now,
}: {
  feed: NotificationInput[];
  bridge: AgentsBridge;
  now?: () => number;
}) {
  const v = useMemo(() => notificationsView(feed, now()), [feed, now]);
  return (
    <div className="ag-page">
      <Group title={v.title}>
        {v.rows.length === 0 && <p className="st-note">{v.emptyText}</p>}
        {v.rows.map((l) => (
          <div className="st-row" key={l.id} data-unread={l.on || undefined}>
            <span className="st-label">{l.text}</span>
            <span className="st-value">{l.trailing}</span>
          </div>
        ))}
        {v.markAllLabel && (
          <div className="st-row">
            <button type="button" className="dw-btn" onClick={() => void bridge.markAllRead()}>
              {v.markAllLabel}
            </button>
          </div>
        )}
      </Group>
    </div>
  );
}
