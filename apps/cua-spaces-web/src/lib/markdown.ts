// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * A small Markdown reader for agent messages: the blocks agents write
 * (paragraphs, headings, lists, quotes, fenced code, rules) and the inline
 * marks inside them (code, bold, italic, links). Built for streaming: a
 * message is split into top-level blocks, and every block but the last is
 * final, so a view that memoizes blocks by their source re-renders only the
 * one still growing. An unclosed fence is a code block that is still open.
 */

export type Block =
  | { type: "paragraph"; text: string }
  | { type: "heading"; level: number; text: string }
  | { type: "code"; lang: string; code: string; open: boolean }
  | { type: "list"; ordered: boolean; start: number; items: Block[][] }
  | { type: "quote"; text: string }
  | { type: "rule" };

/** How deep lists nest. Past it an item is plain text, so a line of `- - - …` can't nest without end. */
const MAX_LIST_DEPTH = 12;

export interface SourceBlock {
  /** The block's own source, for memoizing its rendering. */
  source: string;
  block: Block;
}

const FENCE = /^ {0,3}(`{3,}|~{3,})\s*([\w+-]*)/;
const HEADING = /^ {0,3}(#{1,6})(?=\s)/;
const RULE = /^ {0,3}([-*_])(\s*\1){2,}\s*$/;
const BULLET = /^ {0,3}[-*+]\s+(.*)$/;
const ORDERED = /^ {0,3}(\d{1,9})[.)]\s+(.*)$/;
const QUOTE = /^ {0,3}>\s?(.*)$/;

const startsBlock = (line: string) => FENCE.test(line) || HEADING.test(line) || RULE.test(line) || BULLET.test(line) || ORDERED.test(line) || QUOTE.test(line);

/** A heading's words: the rest of the line without its closing `#`s. A single pass, so a line of spaces or `#`s stays cheap. */
function headingText(rest: string): string {
  const line = rest.trim();
  let end = line.length;
  while (end > 0 && line[end - 1] === "#") end--;
  return line.slice(0, end).trimEnd();
}

/** The column a line's words start at; a tab reaches the next multiple of 4. */
function indentOf(line: string): number {
  let column = 0;
  for (const c of line) {
    if (c === " ") column++;
    else if (c === "\t") column += 4 - (column % 4);
    else break;
  }
  return column;
}

/** `line` without its first `columns` of indentation (less when it has less). A tab cut in two leaves its rest as spaces. */
function dedent(line: string, columns: number): string {
  let column = 0;
  let i = 0;
  for (; column < columns && (line[i] === " " || line[i] === "\t"); i++) column += line[i] === "\t" ? 4 - (column % 4) : 1;
  return " ".repeat(Math.max(0, column - columns)) + line.slice(i);
}

/** The column an item's words start at, after its marker: lines indented that far are inside the item. */
function contentColumn(line: string): number {
  const [, marker, gap] = /^( {0,3}(?:[-*+]|\d{1,9}[.)]))(\s+)/.exec(line)!;
  return marker!.length + (/^ {1,4}$/.test(gap!) ? gap!.length : 1);
}

/** What closes the fence a line opens, if it opens one. */
function fenceCloser(line: string): RegExp | undefined {
  const marker = FENCE.exec(line)?.[1];
  return marker ? new RegExp(`^ {0,3}${marker[0]}{${marker.length},}\\s*$`) : undefined;
}

export function parseBlocks(markdown: string): SourceBlock[] {
  return readBlocks(markdown.replace(/\r\n?/g, "\n").split("\n"), 0);
}

function readBlocks(lines: string[], depth: number): SourceBlock[] {
  const out: SourceBlock[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i]!;
    if (!line.trim()) {
      i++;
      continue;
    }
    const start = i;
    const fence = FENCE.exec(line);
    if (fence) {
      const close = fenceCloser(line)!;
      const indent = indentOf(line);
      const body: string[] = [];
      i++;
      let open = true;
      while (i < lines.length) {
        if (close.test(lines[i]!)) {
          open = false;
          i++;
          break;
        }
        body.push(dedent(lines[i]!, indent));
        i++;
      }
      out.push({ source: lines.slice(start, i).join("\n"), block: { type: "code", lang: fence[2] ?? "", code: body.join("\n"), open } });
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      i++;
      out.push({ source: line, block: { type: "heading", level: heading[1]!.length, text: headingText(line.slice(heading[0].length)) } });
      continue;
    }
    if (RULE.test(line)) {
      i++;
      out.push({ source: line, block: { type: "rule" } });
      continue;
    }
    const bullet = BULLET.exec(line);
    const ordered = ORDERED.exec(line);
    if (bullet || ordered) {
      const marker = bullet ? BULLET : ORDERED;
      const items: string[][] = [];
      let markerIndent = 0;
      let content = 0;
      // What to take off the item's lines: its content column, or less when its lines are indented less.
      let column = 0;
      // Set while a fence in the item is open: its lines are code, even those that look like the next item.
      let close: RegExp | undefined;
      while (i < lines.length) {
        // Blank lines stay in the list only when more of it follows them.
        let next = i;
        while (next < lines.length && !lines[next]!.trim()) next++;
        if (next === lines.length) break;
        const l = lines[next]!;
        const indent = indentOf(l);
        const m = items.length && indent >= (close ? column : content) ? null : marker.exec(l);
        if (m) {
          items.push([m.at(-1)!]);
          markerIndent = indent;
          column = content = contentColumn(l);
          close = fenceCloser(m.at(-1)!);
        } else {
          // Agents often indent by 2 under `1. ` too, so 2 past the marker is enough to be inside the item.
          if (indent >= markerIndent + 2) column = Math.min(column, indent);
          // Left of that, only words that wrap from the line above are the item's. A nested list's lines already lost their indentation.
          else if ((indent < 2 && !depth) || next > i || startsBlock(l) || (!close && FENCE.test(items.at(-1)!.at(-1)!))) break;
          const item = items.at(-1)!;
          for (; i < next; i++) item.push("");
          const inner = dedent(l, column);
          item.push(inner);
          if (!close) close = fenceCloser(inner);
          else if (close.test(inner)) close = undefined;
        }
        i = next + 1;
      }
      out.push({
        source: lines.slice(start, i).join("\n"),
        block: {
          type: "list",
          ordered: !bullet,
          start: ordered ? Number(ordered[1]) : 1,
          items: items.map((item) =>
            depth < MAX_LIST_DEPTH ? readBlocks(item, depth + 1).map((b) => b.block) : [{ type: "paragraph", text: item.join("\n").trim() }],
          ),
        },
      });
      continue;
    }
    if (QUOTE.test(line)) {
      const body: string[] = [];
      while (i < lines.length) {
        const m = QUOTE.exec(lines[i]!);
        if (!m) break;
        body.push(m[1]!);
        i++;
      }
      out.push({ source: lines.slice(start, i).join("\n"), block: { type: "quote", text: body.join("\n") } });
      continue;
    }
    const body: string[] = [];
    while (i < lines.length && lines[i]!.trim() && (body.length === 0 || !startsBlock(lines[i]!))) {
      body.push(lines[i]!.trim());
      i++;
    }
    out.push({ source: lines.slice(start, i).join("\n"), block: { type: "paragraph", text: body.join("\n") } });
  }
  return out;
}

export type Inline =
  | { type: "text"; text: string }
  | { type: "code"; text: string }
  | { type: "strong"; children: Inline[] }
  | { type: "em"; children: Inline[] }
  | { type: "link"; href: string; children: Inline[] }
  | { type: "break" };

const SAFE_URL = /^(https?:|mailto:)/i;
/** Enough of a link's target for `SAFE_URL`. */
const SCHEME_LENGTH = 7;

/**
 * Finds the first match of `pattern` (global) at or after a position. Positions only grow, so a match (or that there
 * is none) is kept until it is passed: every search of one text together reads it once.
 */
function forwardSearch(text: string, pattern: RegExp): (from: number) => number {
  let at = -1;
  return (from) => {
    if (at < from) {
      pattern.lastIndex = from;
      at = pattern.exec(text)?.index ?? Infinity;
    }
    return at;
  };
}

/**
 * Finds the backticks that close a code span: from the run of backticks at a position, the next run at least as long.
 * Each run knows the longest one after it, so a run nothing closes is dismissed at once. Positions only grow.
 */
function codeSpans(text: string): (from: number) => { length: number; close: number } {
  const runs = [...text.matchAll(/`+/g)].map((m) => ({ start: m.index, length: m[0].length, longestAfter: 0 }));
  for (let r = runs.length - 2; r >= 0; r--) runs[r]!.longestAfter = Math.max(runs[r + 1]!.length, runs[r + 1]!.longestAfter);
  let r = 0;
  return (from) => {
    while (runs[r]!.start + runs[r]!.length <= from) r++;
    const run = runs[r]!;
    const length = run.start + run.length - from;
    if (run.longestAfter < length) return { length, close: -1 };
    let c = r + 1;
    while (runs[c]!.length < length) c++;
    return { length, close: runs[c]!.start };
  };
}

/** Where each `(` of a URL closes, by its position. Spaces and angle brackets end a URL, so no pair reaches over one. */
function parenPairs(text: string): Map<number, number> {
  const pairs = new Map<number, number>();
  let open: number[] = [];
  for (const { 0: c, index } of text.matchAll(/[()\s<>]/g)) {
    if (c === "(") open.push(index);
    else if (c !== ")") open = [];
    else if (open.length) pairs.set(open.pop()!, index);
  }
  return pairs;
}

/** Where a bare URL ends: parentheses stay in it only as a pair (`/Rust_(language)`), and trailing punctuation never does. */
function bareUrlEnd(text: string, from: number, pairs: Map<number, number>): number {
  let end = from;
  while (end < text.length && !/[\s<>)]/.test(text[end]!)) {
    const close = text[end] === "(" ? pairs.get(end) : end;
    if (close === undefined) break;
    end = close + 1;
  }
  while (end > from && /[.,;:!?'"]/.test(text[end - 1]!)) end--;
  return end;
}

/** Whether a letter or digit is at a position. */
const alphanumericAt = (text: string, at: number) => /[a-z\d]/i.test(text[at] ?? "");

/**
 * Finds the underscores that close a mark: the first run of at least `length` of them at or after a position, unless
 * it opens a word. Runs inside a word are part of a name (`mcp__cua__exec`) and passed over. Positions only grow.
 */
function underscoreCloser(text: string, length: number): (from: number) => number {
  const runs = [...text.matchAll(/_+/g)]
    .map((m) => ({ start: m.index, end: m.index + m[0].length }))
    .filter((r) => !(alphanumericAt(text, r.start - 1) && alphanumericAt(text, r.end)));
  let r = 0;
  return (from) => {
    while (r < runs.length && runs[r]!.end - Math.max(runs[r]!.start, from) < length) r++;
    const run = runs[r];
    return run && !alphanumericAt(text, run.end) ? Math.max(run.start, from) : -1;
  };
}

/** Inline marks. Unclosed marks stay as text, so a half-streamed `**` reads as typed. */
export function parseInline(text: string): Inline[] {
  const out: Inline[] = [];
  let buf = "";
  const flush = () => {
    if (buf) out.push({ type: "text", text: buf });
    buf = "";
  };
  const nextBracket = forwardSearch(text, /\]/g);
  const nextUrlEnd = forwardSearch(text, /[)\s]/g);
  let pairs: Map<number, number> | undefined;
  let codeSpan: ReturnType<typeof codeSpans> | undefined;
  let emCloser: ReturnType<typeof underscoreCloser> | undefined;
  let strongCloser: ReturnType<typeof underscoreCloser> | undefined;
  let i = 0;
  while (i < text.length) {
    const c = text[i]!;
    if (c === "\\" && i + 1 < text.length && /[\\`*_[\]()#+\-.!>]/.test(text[i + 1]!)) {
      buf += text[i + 1];
      i += 2;
      continue;
    }
    if (c === "\n") {
      flush();
      out.push({ type: "break" });
      i++;
      continue;
    }
    if (c === "`") {
      codeSpan ??= codeSpans(text);
      const { length, close } = codeSpan(i);
      if (close > i) {
        flush();
        const raw = text.slice(i + length, close).replace(/\r\n?|\n/g, " ");
        const code = raw.startsWith(" ") && raw.endsWith(" ") && /[^ ]/.test(raw) ? raw.slice(1, -1) : raw;
        out.push({ type: "code", text: code });
        i = close + length;
        continue;
      }
    }
    if (c === "_" && alphanumericAt(text, i - 1)) {
      // Underscores right after a letter or digit open nothing: they are part of a name.
      do buf += text[i++];
      while (text[i] === "_");
      continue;
    }
    if ((c === "*" || c === "_") && text[i + 1] === c) {
      const end = c === "_" ? (strongCloser ??= underscoreCloser(text, 2))(i + 2) : text.indexOf("**", i + 2);
      if (end > i + 2) {
        flush();
        out.push({ type: "strong", children: parseInline(text.slice(i + 2, end)) });
        i = end + 2;
        continue;
      }
    }
    if ((c === "*" || c === "_") && text[i + 1] && text[i + 1] !== " " && text[i + 1] !== c) {
      const prev = text[i - 1];
      const wordInside = c === "_" && prev !== undefined && /\w/.test(prev);
      const end = c === "_" ? (emCloser ??= underscoreCloser(text, 1))(i + 1) : text.indexOf("*", i + 1);
      if (!wordInside && end > i + 1 && text[end - 1] !== " ") {
        flush();
        out.push({ type: "em", children: parseInline(text.slice(i + 1, end)) });
        i = end + 1;
        continue;
      }
    }
    if (c === "[") {
      // `[words](target)`: the first `]` ends the words, and the target runs to the `)` that closes its `(`, with no space
      // before it. When nothing closes that one, the first `)` ends it.
      const close = nextBracket(i + 1);
      const target = close + 2;
      if (close > i + 1 && text[close + 1] === "(" && SAFE_URL.test(text.slice(target, target + SCHEME_LENGTH))) {
        const end = (pairs ??= parenPairs(text)).get(target - 1) ?? nextUrlEnd(target);
        if (text[end] === ")") {
          flush();
          out.push({ type: "link", href: text.slice(target, end), children: parseInline(text.slice(i + 1, close)) });
          i = end + 1;
          continue;
        }
      }
    }
    if (c === "h" && text.startsWith("http", i) && (i === 0 || /[\s(]/.test(text[i - 1]!))) {
      const scheme = /^https?:\/\/(?=[^\s<>()])/.exec(text.slice(i, i + 9));
      const host = i + (scheme?.[0].length ?? 0);
      const end = scheme ? bareUrlEnd(text, host, (pairs ??= parenPairs(text))) : host;
      if (end > host + 1) {
        flush();
        const href = text.slice(i, end);
        out.push({ type: "link", href, children: [{ type: "text", text: href }] });
        i = end;
        continue;
      }
    }
    buf += c;
    i++;
  }
  flush();
  return out;
}
