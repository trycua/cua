/**
 * What an agent sends back.
 *
 * The honest situation, as of this release: the agent runtime inside a Space is
 * a terminal. `agent_status` returns the tail of the run's output (the agent
 * runs as a detached, tagged cua-spacesd process). There is no structured
 * result channel yet — no file manifest, no image parts, no approval
 * protocol. The supported agents are launched auto-approved and the sandbox is
 * the safety boundary.
 *
 * So this module does two things and is careful about the difference:
 *
 *  1. It defines the *result model* a chat app with agent coworkers needs — text, files,
 *     images, links, approval requests — as a stable discriminated union, so an
 *     app can be written against it today and keep working when the runtime
 *     starts emitting the real thing.
 *  2. It derives what it can from the terminal transcript, and marks every
 *     derived event `derived: true`. A consumer can therefore tell a fact
 *     ("the agent emitted this file") from an inference ("a path-shaped string
 *     appeared in the scrollback"). Nothing here pretends to be ground truth.
 *
 * When the agent runtime gains a structured channel (see `docs/`), the adapter
 * gains a branch that emits the same events with `derived: false`. The union is
 * the stable contract; the adapter is not.
 */

export type ThreadEventKind =
  | 'text'
  | 'file'
  | 'image'
  | 'link'
  | 'approval_request'
  | 'state'
  | 'error';

interface ThreadEventBase {
  kind: ThreadEventKind;
  /** Monotonic within a thread, assigned by the SDK. */
  seq: number;
  /** Wall clock at the moment the SDK observed it, not when the agent produced it. */
  observedAt: string;
  /**
   * `true` when this event was inferred from unstructured terminal output
   * rather than reported by the agent runtime. Always check it before treating
   * an event as authoritative.
   */
  derived: boolean;
}

export interface TextEvent extends ThreadEventBase {
  kind: 'text';
  text: string;
}

/** A file the agent appears to have produced, by absolute path inside the Space.
 *  Fetch it with `space.download(path, destDir)` — the SDK does not pre-fetch. */
export interface FileEvent extends ThreadEventBase {
  kind: 'file';
  path: string;
}

/** An image the agent produced. `data` is base64; `path` is set instead when the
 *  image is only known by its in-Space location. */
export interface ImageEvent extends ThreadEventBase {
  kind: 'image';
  mimeType: string;
  data?: string;
  path?: string;
}

export interface LinkEvent extends ThreadEventBase {
  kind: 'link';
  url: string;
}

/**
 * The agent is blocked on a human decision.
 *
 * No agent runtime in a Space emits this today (they run auto-approved). It is
 * defined because an app that puts an agent in front of a user needs the shape,
 * and because a derived detector can spot a REPL prompt that is waiting. Answer
 * it with `thread.send(...)` — there is no separate approval RPC yet, and this
 * SDK will not invent one that silently does nothing.
 */
export interface ApprovalRequestEvent extends ThreadEventBase {
  kind: 'approval_request';
  prompt: string;
  /** Choices parsed from the prompt, when they were parseable. */
  options: string[];
}

export interface StateEvent extends ThreadEventBase {
  kind: 'state';
  state: AgentStatus;
  /** The ladder's reason for this status. */
  reason: string;
}

export interface ErrorEvent extends ThreadEventBase {
  kind: 'error';
  message: string;
}

export type ThreadEvent =
  | TextEvent
  | FileEvent
  | ImageEvent
  | LinkEvent
  | ApprovalRequestEvent
  | StateEvent
  | ErrorEvent;

/**
 * The agent status ladder — one closed vocabulary for every harness and every
 * provider. A UI can rely on this being closed.
 *
 * `idle` and `finished` are deliberately different: both mean "no turn is
 * running", but `idle` means the session can still be continued and `finished`
 * means it cannot.
 *
 * `unknown` is a real, reachable state and is **not** a synonym for "done". A
 * probe that could not run, an unreachable Space, and an interactive REPL whose
 * working-vs-waiting we cannot tell apart all land here. Reporting any of them
 * as `idle` is how a caller concludes an agent finished when the Space actually
 * fell over — and `crashed` exists so a dead process that never recorded an
 * exit status is never read as a clean finish.
 */
export type AgentStatus =
  | 'running'
  | 'awaiting_input'
  | 'idle'
  | 'finished'
  | 'failed'
  | 'crashed'
  | 'unknown';

/** Everything the SDK knows about a run's current moment. */
export interface ThreadStatus {
  runId: string;
  status: AgentStatus;
  /** Why the ladder landed there, in words. Always populated. */
  reason: string;
  /** A follow-up sent now starts the next turn: the server's published
   *  rule (idle, or a crashed or failed run it restarts; not mid-turn). */
  acceptsMessage: boolean;
  /** The raw transcript tail exactly as the Space reported it. Always present,
   *  because every derived event above is an interpretation of this. */
  transcript: string;
  /** The agent's terminal window on the Space desktop, when it was found.
   *  `null` means "not found", which is not the same as "does not exist". */
  desktopWindow: string | null;
}

/**
 * Turns a growing transcript into events, without re-emitting what it already
 * emitted.
 *
 * The runtime gives us a *tail*, not a stream, so the adapter tracks what it has
 * consumed by content, not by offset: a tail that scrolled past our last known
 * position is detected, and only the portion it can prove is new is emitted.
 * When it cannot prove overlap at all — the tail
 * scrolled entirely past — it emits the whole tail and an `error` event saying
 * output was lost, rather than silently dropping it.
 */
export class TranscriptAdapter {
  private consumed = '';
  private seq = 0;

  /** Feed the newest transcript tail; get back only the newly observed events. */
  ingest(tail: string, now: () => Date = () => new Date()): ThreadEvent[] {
    const events: ThreadEvent[] = [];
    const fresh = this.diff(tail, events, now);
    if (fresh === '') return events;
    this.consumed = tail;
    for (const event of this.extract(tail, tail.length - fresh.length, now)) events.push(event);
    return events;
  }

  /** A status change the runtime reported, numbered with the derived events. */
  state(state: AgentStatus, reason: string, now: () => Date = () => new Date()): StateEvent {
    return { kind: 'state', state, reason, seq: this.seq++, observedAt: now().toISOString(), derived: false };
  }

  /** Reset for a new turn that restarts the session (codex `resume` does this). */
  reset(): void {
    this.consumed = '';
  }

  private diff(tail: string, events: ThreadEvent[], now: () => Date): string {
    // An empty tail (a poll the Space could not answer) carries no output, so
    // it says nothing about what was lost either.
    if (tail === '' || this.consumed === '') return tail;
    if (tail === this.consumed) return '';
    if (tail.startsWith(this.consumed)) return tail.slice(this.consumed.length);
    // The window scrolled. Find the longest suffix of `consumed` that prefixes
    // `tail`; everything after it is new.
    const overlap = overlapLength(this.consumed, tail);
    if (overlap > 0) return tail.slice(overlap);
    events.push(
      this.make<ErrorEvent>(
        {
          kind: 'error',
          message:
            'transcript scrolled past the polled window; output between the last poll and this one was lost',
        },
        now,
      ),
    );
    return tail;
  }

  /** Events of `tail` from `known` on; what comes before was read by an earlier poll. */
  private *extract(tail: string, known: number, now: () => Date): Generator<ThreadEvent> {
    const text = tail.slice(known).trim();
    if (text === '') return;
    yield this.make<TextEvent>({ kind: 'text', text }, now);

    // A poll can end inside a word: read it again from its start, and report
    // only what reaches into the new output.
    let start = known;
    while (start > 0 && /\S/.test(tail.charAt(start - 1))) start--;
    const words = tail.slice(start);
    const reported = known - start;
    const fresh = (found: Found[]): string[] =>
      unique(
        found
          .map(({ at, value }) => ({ at, value: trimTrailingPunctuation(value) }))
          .filter(({ at, value }) => at + value.length > reported)
          .map(({ value }) => value),
      );

    for (const url of fresh(findUrls(words))) {
      yield this.make<LinkEvent>({ kind: 'link', url }, now);
    }
    for (const clean of fresh(findPaths(words))) {
      if (IMAGE_SUFFIX.test(clean)) {
        yield this.make<ImageEvent>(
          { kind: 'image', mimeType: mimeForPath(clean), path: clean },
          now,
        );
      } else {
        yield this.make<FileEvent>({ kind: 'file', path: clean }, now);
      }
    }
    // A prompt can arrive after its menu, or in pieces. One whose line was
    // already a prompt at the last poll was reported then.
    const promptStart = tail.trimEnd().lastIndexOf('\n') + 1;
    const approval = detectApproval(tail);
    if (approval && !(promptStart < known && detectApproval(tail.slice(0, known)))) {
      yield this.make<ApprovalRequestEvent>(
        { kind: 'approval_request', prompt: approval.prompt, options: approval.options },
        now,
      );
    }
  }

  private make<T extends ThreadEvent>(
    partial: Omit<T, 'seq' | 'observedAt' | 'derived'>,
    now: () => Date,
  ): T {
    return {
      ...partial,
      seq: this.seq++,
      observedAt: now().toISOString(),
      derived: true,
    } as T;
  }
}

// -- derivation heuristics, deliberately conservative -----------------------
//
// The transcript is whatever an agent printed, so every step here is linear in
// its length: a backtracking pattern would let one long line block the caller's
// event loop for minutes.

/** How much of the new tail is searched for in the old one, and how many matches are tried. */
const SEED_LENGTH = 128;
const MAX_SEED_MATCHES = 16;

/** The length of the longest suffix of `before` that is a prefix of `after`. */
function overlapLength(before: string, after: string): number {
  // An overlap of at least a seed starts where the seed does; the first is the longest.
  const seed = after.slice(0, SEED_LENGTH);
  let at = before.indexOf(seed, before.length - after.length);
  for (let tried = 0; at >= 0; at = before.indexOf(seed, at + 1)) {
    // Repetitive output matches almost everywhere, and trying each match is quadratic.
    if (tried++ === MAX_SEED_MATCHES) return repetitiveOverlapLength(before, after);
    // `===` compares memory; `startsWith` goes character by character.
    if (before.slice(at) === after.slice(0, before.length - at)) return before.length - at;
  }
  let length = seed.length - 1;
  while (length > 0 && !before.endsWith(seed.slice(0, length))) length--;
  return length;
}

/** {@link overlapLength} in linear time whatever the text (Knuth-Morris-Pratt). */
function repetitiveOverlapLength(before: string, after: string): number {
  const border = new Int32Array(after.length);
  const extend = (matched: number, char: number): number => {
    let k = matched;
    while (k > 0 && (k === after.length || after.charCodeAt(k) !== char)) k = border[k - 1] ?? 0;
    return after.charCodeAt(k) === char ? k + 1 : k;
  };
  for (let i = 1; i < after.length; i++) border[i] = extend(border[i - 1] ?? 0, after.charCodeAt(i));
  let matched = 0;
  for (let i = Math.max(0, before.length - after.length); i < before.length; i++) {
    matched = extend(matched, before.charCodeAt(i));
  }
  return matched;
}

/** Agents print Markdown: a backtick closes the code span around a URL and is never part of one. */
const URL_PATTERN = /\bhttps?:\/\/[^\s<>"'`)\]]+/g;
/** Characters a reported path is made of, slashes between non-empty names. */
const PATH_RUN = /\/?[\w.@+-]+(?:\/[\w.@+-]+)*/g;
const PATH_START = /(?<![\w:/])\//;
const FILE_SUFFIX = /(?<=[\w.@+-])\.[A-Za-z0-9]{1,8}\b/g;
const IMAGE_SUFFIX = /\.(png|jpe?g|gif|webp|bmp|svg)$/i;

/** A match and where it starts. */
interface Found {
  at: number;
  value: string;
}

function findUrls(text: string): Found[] {
  return [...text.matchAll(URL_PATTERN)].map((match) => ({ at: match.index, value: match[0] }));
}

function mimeForPath(path: string): string {
  const suffix = path.toLowerCase().split('.').pop() ?? '';
  if (suffix === 'jpg' || suffix === 'jpeg') return 'image/jpeg';
  if (suffix === 'svg') return 'image/svg+xml';
  if (suffix === 'gif') return 'image/gif';
  if (suffix === 'webp') return 'image/webp';
  if (suffix === 'bmp') return 'image/bmp';
  return 'image/png';
}

/**
 * Absolute POSIX paths only, with a directory and a file extension. A bare
 * `/root` is a directory mention, not a produced artefact, and is not reported.
 */
function findPaths(text: string): Found[] {
  const out: Found[] = [];
  for (const run of text.matchAll(PATH_RUN)) {
    // Judged with the character before it: the slash of `https://host/a.png`
    // or `src/a.png` does not start a path.
    const before = /[\w:/]/.test(text.charAt(run.index - 1)) ? 'x' : ' ';
    const start = (before + run[0]).search(PATH_START) - 1;
    if (start < 0) continue;
    let end = start;
    for (const suffix of run[0].matchAll(FILE_SUFFIX)) end = suffix.index + suffix[0].length;
    const path = run[0].slice(start, end);
    if (path.lastIndexOf('/') > 0) out.push({ at: run.index + start, value: path });
  }
  return out;
}

function unique(values: string[]): string[] {
  return [...new Set(values)];
}

/** `value` without the punctuation, or the `*` of Markdown emphasis, that follows it in a sentence. */
function trimTrailingPunctuation(value: string): string {
  let end = value.length;
  while (end > 0 && `).,;:'"]*`.includes(value.charAt(end - 1))) end--;
  return value.slice(0, end);
}

/**
 * Spot a terminal prompt that is waiting on a human.
 *
 * Only fires on a prompt at the very end of the output — a question in
 * the middle of the scrollback has already been answered. Recognizes the two
 * common shapes: a `[y/N]`-style suffix and a numbered choice list followed by
 * a prompt line.
 */
export function detectApproval(
  output: string,
): { prompt: string; options: string[] } | null {
  // Read from the end, line by line: the rest of the scrollback is not looked at.
  const end = output.trimEnd().length;
  if (end === 0) return null;
  let start = output.lastIndexOf('\n', end - 1) + 1;
  const tail = output.slice(start, end).trim();

  const question = /[?:]$/.test(tail) ? tail.slice(0, -1).trimEnd() : tail;
  const yesNo = question.match(/[[(]\s*(y(?:es)?)\s*\/\s*(n(?:o)?)\s*[\])]$/i);
  if (yesNo) {
    return {
      prompt: question.slice(0, yesNo.index).trim() || tail,
      options: [yesNo[1] ?? 'y', yesNo[2] ?? 'n'],
    };
  }

  // A numbered menu: collect contiguous "1) …" / "2. …" lines above the prompt.
  const options: string[] = [];
  const promptLooksLikeQuestion = /[?:]$/.test(tail) || /^[>❯]/.test(tail);
  if (!promptLooksLikeQuestion) return null;
  while (start > 0) {
    const lineEnd = start - 1;
    start = lineEnd > 0 ? output.lastIndexOf('\n', lineEnd - 1) + 1 : 0;
    const candidate = output.slice(start, lineEnd).trim();
    const numbered = candidate.match(/^\d+\s*[).](?=\s)/);
    if (!numbered) break;
    options.push(candidate.slice(numbered[0].length).trim());
  }
  if (options.length < 2) return null;
  return { prompt: tail, options: options.reverse() };
}
