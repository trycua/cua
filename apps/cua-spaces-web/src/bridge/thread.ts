// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The Space thread on the Space page (CUA-2155): the entries folded into
 * what the page draws (`foldThread`), and `useSpaceThread`, which reads the
 * thread with a cursor and long-polls for more (`thread.read` with
 * `followMs`), posts, answers approvals and lists the members.
 *
 * The thread reads like a chatroom (CUA-2640): one row per entry, in order,
 * each with its author and time. Nothing nests. Folding (nothing in the log
 * is rewritten, DESIGN §3.2):
 * - a message with `task` is a task; its state is the last `task_update`
 *   for it (`queued` until one arrives), kept for the logic that needs it
 *   (Retry, the unread divider) and shown nowhere on the message: the agent's
 *   status and its reply tell how it is going;
 * - a reply is a message like any other, in sequence; `quote` names the
 *   message it answers, which the page shows only when that message is not
 *   right above it;
 * - an `approval` shows its Approve / Deny until an `answer` names it;
 * - `system` entries, and task updates that carry a note, are one-line muted
 *   notes, in sequence;
 * - the unread divider sits before the first entry after the reader's
 *   cursor as it was when the thread opened, that someone else wrote.
 */

import { useCallback, useEffect, useRef, useState } from "react";

import { useBridge } from "./hooks";
import type { ShareEntry } from "./contracts/share";
import {
  isMissingThreadTool,
  threadOpAvailable,
  THREAD_FOLLOW_MAX_MS,
  type AgentMember,
  type AgentRights,
  type ChildNote,
  type LiveAgent,
  type TaskState,
  type ThreadAuthor,
  type ThreadEntry,
  type ThreadRole,
  type ThreadView,
} from "./ops/thread";

export interface ThreadAnswer {
  approve: boolean;
  by: ThreadAuthor;
  tsMs: number;
  note: string | null;
}

/** The message a reply answers (the page quotes it when it is not right above). */
export interface ThreadQuote {
  seq: number;
  author: ThreadAuthor;
  text: string;
}

export type ThreadItem =
  | {
      type: "message";
      key: string;
      entry: ThreadEntry;
      /** The message it replies to, when it replies to one. */
      quote: ThreadQuote | null;
      /** What the task it answers asked, for Retry (a failed reply sends it again). */
      taskText: string | null;
    }
  | {
      type: "task";
      key: string;
      entry: ThreadEntry;
      state: TaskState;
      session: number | null;
    }
  | { type: "approval"; key: string; entry: ThreadEntry; answer: ThreadAnswer | null }
  /** Someone's agent asks to join (CUA-2264): answered like an approval. */
  | { type: "join_request"; key: string; entry: ThreadEntry; answer: ThreadAnswer | null }
  | { type: "system"; key: string; entry: ThreadEntry; text: string }
  /** A subagent the agent started: one row for all its notes (running, then done or failed), at the first. */
  | { type: "subagent"; key: string; entry: ThreadEntry; sub: Extract<ChildNote, { kind: "subagent" }> }
  /** A child Space the agent made. */
  | { type: "child_space"; key: string; entry: ThreadEntry; space: Extract<ChildNote, { kind: "child_space" }> }
  | { type: "unread"; key: string };

/** The textless message that heads a created Space's row (never unread, never a quote target). */
export const isCreatorHeader = (i: ThreadItem): boolean => i.type === "message" && i.entry.id.endsWith(":header");

/**
 * The header a created Space's row needs above it, or null when the creator's own message or earlier rows
 * already sit right above. The creator is the agent that made it (`agent`), or the person (`by`) when a person
 * did; with neither, the row stands alone. The header is that creator's message without text.
 */
function creatorHeader(items: readonly ThreadItem[], note: ThreadEntry, agent: string, by: { id: string; name: string } | null): ThreadItem | null {
  const author: ThreadEntry["author"] | null = by
    ? { kind: "person", id: by.id, name: by.name }
    : agent
      ? { kind: "agent", id: `agent:${agent}`, name: agent }
      : null;
  if (!author) return null;
  for (let i = items.length - 1; i >= 0; i--) {
    const it = items[i]!;
    if (it.type === "unread" || it.type === "system") continue;
    const sameAuthor = (a: ThreadEntry["author"]) => a.kind === author.kind && (a.id === author.id || (a.kind === "agent" && a.name === author.name));
    if (it.type === "message" && sameAuthor(it.entry.author)) return null;
    if (it.type === "child_space" || it.type === "subagent") {
      const c = it.type === "child_space" ? it.space : it.sub;
      const mine = c.kind === "child_space" ? (c.by ? !by || c.by.id === by.id : !!agent && c.agent === agent && !by) : !by && c.agent === agent;
      if (mine) return null;
    }
    break;
  }
  return {
    type: "message",
    key: `h${note.seq}`,
    entry: { ...note, seq: note.seq - 0.5, id: `${note.id}:header`, author, kind: "message", text: "", child: null, noteFor: null, event: null },
    quote: null,
    taskText: null,
  };
}

/** The thread's entries (in any order, duplicates allowed) as the page draws them: one row each, in sequence. */
export function foldThread(entries: readonly ThreadEntry[], opts: { readSeq?: number | null; me?: string | null } = {}): ThreadItem[] {
  const sorted = dedupe(entries);
  const items: ThreadItem[] = [];
  const bySeq = new Map<number, ThreadEntry>(sorted.map((e) => [e.seq, e]));
  const tasks = new Map<number, Extract<ThreadItem, { type: "task" }>>();
  const approvals = new Map<number, Extract<ThreadItem, { type: "approval" | "join_request" }>>();
  const subs = new Map<string, Extract<ThreadItem, { type: "subagent" }>>();
  const kids = new Map<string, Extract<ThreadItem, { type: "child_space" }>>();
  const answered = new Set<string>();
  for (const e of sorted) {
    // The copy of a message that tasks one more agent: the original is the row.
    if (e.fanoutOf != null) continue;
    if (e.kind === "task_update") {
      const u = e.update;
      const task = u ? tasks.get(u.task) : undefined;
      if (u && task) {
        task.state = u.state;
        task.session = u.session ?? task.session;
      }
      if (u?.note) items.push({ type: "system", key: `s${e.seq}`, entry: e, text: u.note });
      continue;
    }
    if (e.kind === "answer" && e.answer) {
      const a = approvals.get(e.answer.approval);
      if (a) {
        a.answer = { approve: e.answer.approve, by: e.author, tsMs: e.tsMs, note: e.answer.note };
        continue;
      }
      items.push({ type: "system", key: `s${e.seq}`, entry: e, text: `${e.author.name} ${e.answer.approve ? "approved" : "denied"} a request` });
      continue;
    }
    if (e.kind === "system" && e.child?.kind === "subagent") {
      const known = subs.get(e.child.id);
      if (known) {
        known.sub = e.child;
      } else {
        const header = creatorHeader(items, e, e.child.agent, null);
        if (header) items.push(header);
        const item = { type: "subagent" as const, key: `u${e.seq}`, entry: e, sub: e.child };
        subs.set(e.child.id, item);
        items.push(item);
      }
      continue;
    }
    if (e.kind === "system" && e.child?.kind === "child_space") {
      // The notes of one create (its steps, then ready or failed) are one row, in the order it started.
      const known = e.child.key ? kids.get(e.child.key) : undefined;
      if (known) {
        known.space = e.child;
      } else {
        // The row sits under its creator's turn, as a subagent's does: when the creator has not
        // spoken just above, its header (avatar, name, time) comes with the row.
        const header = creatorHeader(items, e, e.child.agent, e.child.by ?? null);
        if (header) items.push(header);
        const item = { type: "child_space" as const, key: `c${e.seq}`, entry: e, space: e.child };
        if (e.child.key) kids.set(e.child.key, item);
        items.push(item);
      }
      continue;
    }
    if (e.kind === "system") {
      items.push({ type: "system", key: `s${e.seq}`, entry: e, text: e.text });
      continue;
    }
    if (e.kind === "join_request" && e.joinRequest) {
      const item = { type: "join_request" as const, key: `j${e.seq}`, entry: e, answer: null };
      approvals.set(e.seq, item);
      items.push(item);
      continue;
    }
    if (e.kind === "approval" && e.approval) {
      const item = { type: "approval" as const, key: `a${e.seq}`, entry: e, answer: null };
      approvals.set(e.seq, item);
      items.push(item);
      continue;
    }
    if (e.task && e.replyTo === null) {
      const item = { type: "task" as const, key: `t${e.seq}`, entry: e, state: "queued" as TaskState, session: e.task.session };
      tasks.set(e.seq, item);
      items.push(item);
      continue;
    }
    const asked = e.replyTo !== null ? bySeq.get(e.replyTo) : undefined;
    // A reply to a copy answers the message that is drawn (its original, once that page is read).
    const parent = asked?.fanoutOf != null ? (bySeq.get(asked.fanoutOf) ?? asked) : asked;
    // An agent that says several things under one message names it once: the later ones follow the first.
    const said = parent ? `${parent.seq}:${e.author.id}` : null;
    const again = said !== null && answered.has(said);
    if (said !== null) answered.add(said);
    items.push({
      type: "message",
      key: `m${e.seq}`,
      entry: e,
      quote: parent && !again ? { seq: parent.seq, author: parent.author, text: parent.text } : null,
      taskText: parent?.task ? parent.text : null,
    });
  }
  const readSeq = opts.readSeq;
  if (readSeq == null) return items;
  const first = items.findIndex(
    (i) =>
      i.type !== "unread" &&
      i.type !== "system" &&
      i.type !== "subagent" &&
      i.type !== "child_space" &&
      !isCreatorHeader(i) &&
      unreadIn(i, readSeq, opts.me ?? null),
  );
  if (first < 0) return items;
  // A note just above the first unread entry belongs below the divider.
  let at = first;
  while (at > 0 && items[at - 1]!.type === "system" && (items[at - 1] as { entry: ThreadEntry }).entry.seq > readSeq) at--;
  items.splice(at, 0, { type: "unread", key: "unread" });
  return items;
}

function unreadIn(item: Exclude<ThreadItem, { type: "unread" }>, readSeq: number, me: string | null): boolean {
  return item.entry.seq > readSeq && item.entry.author.id !== me;
}

function dedupe(entries: readonly ThreadEntry[]): ThreadEntry[] {
  const bySeq = new Map<number, ThreadEntry>();
  for (const e of entries) bySeq.set(e.seq, e);
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq);
}

/** The reader's cursor when the daemon does not say it: the entries
 * `unread` counts are the last ones someone else wrote. */
export function readSeqFrom(entries: readonly ThreadEntry[], unread: number, me: string | null): number | null {
  if (unread <= 0) return entries.length ? entries[entries.length - 1]!.seq : 0;
  const others = entries.filter((e) => e.author.id !== me && e.kind !== "task_update");
  if (unread > others.length) return null;
  return others[others.length - unread]!.seq - 1;
}

/* ---- The hook ------------------------------------------------------------------------- */

export type SpaceThreadStatus = "loading" | "ready" | "unsupported" | "error";

export interface SpaceThread {
  /** `unsupported`: the daemon has no thread; the page keeps its old layout. */
  status: SpaceThreadStatus;
  items: ThreadItem[];
  entries: ThreadEntry[];
  members: AgentMember[];
  /** Who the Space is shared with (`sharing.list`). */
  shares: ShareEntry[];
  /** Who is at work now and at what stage ("starting", "thinking", "using Bash"): the live rows at the end of the thread. */
  live: LiveAgent[];
  /** The reader's own author id, when known. */
  me: string | null;
  /** The reader's role (a guest reads only); null from a daemon that does not say (the owner's). */
  role: ThreadRole | null;
  /** The last read failed (the entries already shown stay). */
  error: string | null;
  /** Older entries exist above the first one read. */
  hasMoreBefore: boolean;
  /** Reads the page before the oldest entry shown. */
  loadEarlier(): Promise<void>;
  /** Posts `text`; `view` says what the person is looking at in the Space (the main view's window). */
  post(text: string, view?: ThreadView | null, replyTo?: number | null): Promise<ThreadEntry | null>;
  answer(approval: number, approve: boolean): Promise<void>;
  /** Changes who can task, control and approve an agent (owners and admins). */
  setRights(name: string, rights: Partial<AgentRights>): Promise<void>;
  /** Removes an agent member (its key stops at once); null where the host can't yet. The daemon refuses anyone but the owner, admins and the agent's owner. */
  removeAgent: ((name: string) => Promise<void>) | null;
}

/**
 * Streaming text arrives as whole-text snapshots; they are drawn at most this often (ms), the latest
 * one winning, so a fast stream does not re-render the thread for every snapshot. A stage change, an
 * agent arriving or leaving shows at once.
 */
export const LIVE_COALESCE_MS = 50;

/** The live rows without their streaming text: what makes a change worth drawing at once. */
const liveShape = (agents: readonly LiveAgent[]) => agents.map((a) => `${a.agent}=${a.stage}`).join(";");

const FIRST_PAGE = 100;
const MEMBERS_POLL_MS = 5_000;
/** The share list is read every this many member polls (15 s). */
const SHARES_EVERY = 3;
const MAX_BACKOFF_MS = 30_000;

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));
const visible = () => typeof document === "undefined" || document.visibilityState !== "hidden";

/**
 * One Space's thread while mounted. `spaceId` null: nothing is read. The
 * first page is the latest entries; after that it long-polls from the
 * cursor and marks what the reader saw as read while the page is visible.
 */
export function useSpaceThread(spaceId: string | null): SpaceThread {
  const { data } = useBridge();
  const [status, setStatus] = useState<SpaceThreadStatus>("loading");
  const [entries, setEntries] = useState<ThreadEntry[]>([]);
  const [readSeq, setReadSeq] = useState<number | null>(null);
  const [me, setMe] = useState<string | null>(null);
  const [role, setRole] = useState<ThreadRole | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [members, setMembers] = useState<AgentMember[]>([]);
  const [shares, setShares] = useState<ShareEntry[]>([]);
  const [live, setLiveNow] = useState<LiveAgent[]>([]);
  const [hasMoreBefore, setHasMoreBefore] = useState(false);
  // The snapshot waiting for its turn, and when it is drawn.
  const livePending = useRef<LiveAgent[] | null>(null);
  const liveTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const liveShown = useRef<LiveAgent[]>([]);
  const setLive = useCallback((agents: LiveAgent[]) => {
    if (liveTimer.current) {
      clearTimeout(liveTimer.current);
      liveTimer.current = null;
    }
    livePending.current = null;
    liveShown.current = agents;
    setLiveNow(agents);
  }, []);
  /** A snapshot of the live rows: drawn now when a stage changed, else within LIVE_COALESCE_MS (the latest wins). */
  const pushLive = useCallback(
    (agents: LiveAgent[]) => {
      if (liveShape(agents) !== liveShape(liveShown.current)) return setLive(agents);
      livePending.current = agents;
      if (liveTimer.current) return;
      liveTimer.current = setTimeout(() => {
        liveTimer.current = null;
        if (livePending.current) setLive(livePending.current);
      }, LIVE_COALESCE_MS);
    },
    [setLive],
  );
  const loadingEarlier = useRef(false);
  /** Moves on with the Space shown: an answer asked for in another one is not drawn in this one. */
  const shown = useRef(0);
  const merge = useCallback((more: readonly ThreadEntry[]) => {
    if (!more.length) return;
    setEntries((was) => dedupe([...was, ...more]));
  }, []);
  // The members change as tasks move; read them again soon after.
  const membersDue = useRef<() => void>(() => {});
  /** Counts the reads of the members, and the newest one shown: an older answer that comes late is not put over it, or over a change made here. */
  const membersAsked = useRef(0);
  const membersShown = useRef(0);

  useEffect(() => {
    setStatus("loading");
    setEntries([]);
    setReadSeq(null);
    setMe(null);
    setRole(null);
    setError(null);
    setMembers([]);
    setShares([]);
    setLive([]);
    setHasMoreBefore(false);
    shown.current += 1;
    loadingEarlier.current = false;
    if (!spaceId || !data) return;
    let alive = true;
    let cursor = 0;
    // The stage key last seen: the follow also returns when it changes.
    let liveKey = "";
    // The same without what is said: what moves the members list.
    let liveShapeSeen = "";
    const markRead = () => {
      if (!alive || !visible() || cursor <= 0) return;
      // Re-reads the last entry with mark_read: the daemon moves the
      // reader's cursor to it. The divider stays where it was.
      void data.call("thread.read", { spaceId, after: cursor - 1, limit: 1, markRead: true }).catch(() => {});
    };
    const onVisible = () => {
      if (visible()) markRead();
    };
    document.addEventListener("visibilitychange", onVisible);
    void (async () => {
      let backoff = 1_000;
      // The first page says who reads and from where; the follow goes on from it. Asked again until it answers.
      let read = false;
      while (!read) {
        try {
          const first = await data.call("thread.read", { spaceId, limit: FIRST_PAGE });
          if (!alive) return;
          cursor = first.cursor;
          liveKey = first.live.key;
          setLive(first.live.agents);
          merge(first.entries);
          setMe(first.me);
          setRole(first.role);
          setHasMoreBefore(first.hasMoreBefore);
          setReadSeq(first.readSeq ?? readSeqFrom(first.entries, first.unread, first.me));
          setStatus("ready");
          setError(null);
          markRead();
          read = true;
          backoff = 1_000;
        } catch (e) {
          if (!alive) return;
          if (isMissingThreadTool(e)) {
            setStatus("unsupported");
            return;
          }
          setError(message(e));
          setStatus("error");
          await sleep(backoff);
          if (!alive) return;
          backoff = Math.min(MAX_BACKOFF_MS, backoff * 2);
        }
      }
      while (alive) {
        try {
          // Never `markRead` here: the daemon marks when it answers, and the page may have been hidden since it was asked.
          const page = await data.call("thread.read", { spaceId, after: cursor, followMs: THREAD_FOLLOW_MAX_MS, liveAfter: liveKey });
          if (!alive) return;
          setStatus("ready");
          setError(null);
          backoff = 1_000;
          cursor = Math.max(cursor, page.cursor);
          // The daemon's key moves with the stages and with what is said; the members only change with a stage.
          const keyMoved = page.live.key !== liveKey;
          const shape = liveShape(page.live.agents);
          const stageMoved = shape !== liveShapeSeen;
          liveShapeSeen = shape;
          liveKey = page.live.key;
          // The stages ride the follow (not the members poll), so a row shows as it changes.
          pushLive(page.live.agents);
          merge(page.entries);
          if (page.entries.length) markRead();
          if (page.entries.some((e) => e.kind !== "message") || stageMoved) membersDue.current();
          // A daemon that answers a follow at once (no long poll) is read every 2 s.
          if (!page.entries.length && !keyMoved) await sleep(2_000);
        } catch (e) {
          if (!alive) return;
          if (isMissingThreadTool(e)) {
            setStatus("unsupported");
            return;
          }
          setError(message(e));
          await sleep(backoff);
          backoff = Math.min(MAX_BACKOFF_MS, backoff * 2);
        }
      }
    })();
    return () => {
      alive = false;
      document.removeEventListener("visibilitychange", onVisible);
      if (liveTimer.current) clearTimeout(liveTimer.current);
      liveTimer.current = null;
    };
  }, [data, spaceId, merge, setLive, pushLive]);

  // Members (`agent_members`) every few seconds, and who the Space is shared with once.
  useEffect(() => {
    if (!spaceId || !data || status !== "ready") return;
    let alive = true;
    const read = () => {
      const mine = ++membersAsked.current;
      void data.call("thread.members", { spaceId }).then(
        (r) => {
          if (!alive || mine <= membersShown.current) return;
          membersShown.current = mine;
          setMembers(r.members);
        },
        () => {},
      );
    };
    membersDue.current = read;
    read();
    // Who it is shared with changes while the page is open (a teammate is added or removed): read it with the members.
    const readShares = () =>
      void data.call("sharing.list", { spaceId }).then(
        (s) => alive && setShares((was) => (JSON.stringify(was) === JSON.stringify(s) ? was : s)),
        () => {},
      );
    readShares();
    let tick = 0;
    const t = setInterval(() => {
      read();
      if (++tick % SHARES_EVERY === 0) readShares();
    }, MEMBERS_POLL_MS);
    return () => {
      alive = false;
      membersDue.current = () => {};
      clearInterval(t);
    };
  }, [data, spaceId, status]);

  const loadEarlier = useCallback(async () => {
    const oldest = entries[0]?.seq;
    if (!spaceId || !data || !hasMoreBefore || oldest === undefined || loadingEarlier.current) return;
    loadingEarlier.current = true;
    const at = shown.current;
    try {
      const page = await data.call("thread.read", { spaceId, before: oldest, limit: FIRST_PAGE });
      if (at !== shown.current) return;
      merge(page.entries);
      setHasMoreBefore(page.hasMoreBefore && page.entries.length > 0);
    } catch (e) {
      if (at === shown.current) setError(message(e));
    } finally {
      if (at === shown.current) loadingEarlier.current = false;
    }
  }, [data, spaceId, entries, hasMoreBefore, merge]);

  const post = useCallback(
    async (text: string, view?: ThreadView | null, replyTo?: number | null) => {
      if (!spaceId || !data || !text.trim()) return null;
      const at = shown.current;
      const entry = await data.call("thread.post", { spaceId, text: text.trim(), ...(view ? { view } : {}), ...(replyTo != null ? { replyTo } : {}) });
      if (at !== shown.current) return entry ?? null;
      if (entry) merge([entry]);
      // Your own message: everything above it is read; the divider goes.
      setReadSeq(null);
      return entry ?? null;
    },
    [data, spaceId, merge],
  );
  const answer = useCallback(
    async (approval: number, approve: boolean) => {
      if (!spaceId || !data) return;
      const at = shown.current;
      const entry = await data.call("thread.post", { spaceId, text: approve ? "Approved" : "Denied", answer: { approval, approve } });
      if (entry && at === shown.current) merge([entry]);
    },
    [data, spaceId, merge],
  );

  const setRights = useCallback(
    async (name: string, rights: Partial<AgentRights>) => {
      if (!spaceId || !data) return;
      const at = shown.current;
      const m = await data.call("thread.setRights", { spaceId, name, ...rights });
      if (!m || at !== shown.current) return;
      // A read asked for before this may be from before it.
      membersShown.current = membersAsked.current;
      setMembers((was) => was.map((x) => (x.name === m.name ? m : x)));
      membersDue.current();
    },
    [data, spaceId],
  );

  const removeAgent = useCallback(
    async (name: string) => {
      if (!spaceId || !data) return;
      const at = shown.current;
      await data.call("thread.agentRemove", { spaceId, name });
      if (at !== shown.current) return;
      membersShown.current = membersAsked.current;
      // It leaves the members now; its posts stay, and the daemon's note arrives with the next read.
      setMembers((was) => was.filter((x) => x.name !== name));
      membersDue.current();
    },
    [data, spaceId],
  );
  const canRemove = !!data && threadOpAvailable(data.mode, "thread.agentRemove");

  return {
    status,
    items: foldThread(entries, { readSeq, me }),
    entries,
    members,
    shares,
    live,
    me,
    role,
    error,
    hasMoreBefore,
    loadEarlier,
    post,
    answer,
    setRights,
    removeAgent: canRemove ? removeAgent : null,
  };
}

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
