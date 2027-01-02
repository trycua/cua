// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it } from "vitest";

import { parseBlocks, parseInline } from "./markdown";

const para = (text: string) => ({ type: "paragraph", text });

describe("parseBlocks", () => {
  it("reads the blocks agents write", () => {
    const blocks = parseBlocks(
      "## Plan\n\nFirst a paragraph\nthat wraps.\n\n1. one\n2. two\n\n- a\n- b\n\n> quoted\n\n```ts\nconst a = 1;\n```\n\n---\nEnd.",
    ).map((b) => b.block);
    expect(blocks).toEqual([
      { type: "heading", level: 2, text: "Plan" },
      { type: "paragraph", text: "First a paragraph\nthat wraps." },
      { type: "list", ordered: true, start: 1, items: [[para("one")], [para("two")]] },
      { type: "list", ordered: false, start: 1, items: [[para("a")], [para("b")]] },
      { type: "quote", text: "quoted" },
      { type: "code", lang: "ts", code: "const a = 1;", open: false },
      { type: "rule" },
      { type: "paragraph", text: "End." },
    ]);
  });

  it("keeps a fence that is still streaming open, and earlier blocks unchanged", () => {
    const done = parseBlocks("Intro.\n\n```diff\n- old\n+ new\n```");
    const streaming = parseBlocks("Intro.\n\n```diff\n- old\n+ ne");
    expect(streaming[0]!.source).toBe(done[0]!.source);
    expect(streaming[1]!.block).toEqual({ type: "code", lang: "diff", code: "- old\n+ ne", open: true });
  });

  it("ends a paragraph where a list starts", () => {
    expect(parseBlocks("Two things:\n- a\n- b").map((b) => b.block.type)).toEqual(["paragraph", "list"]);
  });
});

describe("blocks inside a list item", () => {
  const blocks = (text: string) => parseBlocks(text).map((b) => b.block);
  const code = (text: string, lang = "bash", open = false) => ({ type: "code", lang, code: text, open });
  const list = (ordered: boolean, ...items: unknown[][]) => ({ type: "list", ordered, start: 1, items });

  it("keeps the lines of a command block under a step, and the steps in one list", () => {
    const want = [list(true, [para("Install:"), code("cd app\n\nif true; then\n  pnpm i\nfi")], [para("Start it.")])];
    const step = (pad: string, gap: string) =>
      `1. Install:\n${gap}${pad}\`\`\`bash\n${pad}cd app\n\n${pad}if true; then\n${pad}  pnpm i\n${pad}fi\n${pad}\`\`\`\n${gap}2. Start it.`;
    expect(blocks(step("   ", ""))).toEqual(want);
    expect(blocks(step("   ", "\n"))).toEqual(want);
  });

  it("reads a block indented by 2 under a number, and one still streaming", () => {
    expect(blocks("1. Run:\n  ```bash\n  ls\n  ```")).toEqual([list(true, [para("Run:"), code("ls")])]);
    expect(blocks("- Run:\n  ```bash\n  l")).toEqual([list(false, [para("Run:"), code("l", "bash", true)])]);
  });

  it.each([
    ["1. Run:", "  "],
    ["1. Run:", "    "],
    ["- Run:", "    "],
  ])("keeps only the code's own indentation under %j indented by %j", (first, pad) => {
    const source = ["```make", "all:", "\techo hi", "  x", "```"].map((l) => pad + l).join("\n");
    expect(blocks(`${first}\n${source}`)).toEqual([list(first !== "- Run:", [para("Run:"), code("all:\n\techo hi\n  x", "make")])]);
  });

  it.each(["  ", "    ", "\t"])("nests a list indented by %j", (pad) => {
    expect(blocks(`- a\n${pad}- b\n${pad}- c\n- d`)).toEqual([list(false, [para("a"), list(false, [para("b")], [para("c")])], [para("d")])]);
  });

  it("keeps wrapped words in their item and ends the list at words that are not indented", () => {
    expect(blocks("1. one\n   wraps\n\n\n2. two\n\nAfter.")).toEqual([list(true, [para("one\nwraps")], [para("two")]), para("After.")]);
  });

  it.each([
    ["  - a\n  wrapped\n  - b", false],
    ["  1. a\n  wrapped\n  2. b", true],
    ["   - a\n  wrapped\n   - b", false],
    ["1. a\n  wrapped\n  2. b", true],
  ])("keeps the items of an indented list side by side around wrapped words: %j", (text, ordered) => {
    expect(blocks(text)).toEqual([list(ordered, [para("a\nwrapped")], [para("b")])]);
  });

  it.each(["  ", "    "])("does the same in a list nested by %j", (pad) => {
    expect(blocks(`- outer\n${pad}- a\n${pad}wrapped\n${pad}- b`)).toEqual([list(false, [para("outer"), list(false, [para("a\nwrapped")], [para("b")])])]);
  });

  it("ends an indented list at a block no deeper than its marker", () => {
    expect(blocks("  - a\n\n  after\n\n  - b")).toEqual([list(false, [para("a")]), para("after"), list(false, [para("b")])]);
    expect(blocks("  - a\n  ```bash\n  ls\n  ```\n  - b")).toEqual([list(false, [para("a")]), code("ls"), list(false, [para("b")])]);
  });

  it("gives words after a nested item's code to the outer item", () => {
    expect(blocks("- outer\n  - a\n    ```bash\n    ls\n    ```\n  after")).toEqual([
      list(false, [para("outer"), list(false, [para("a"), code("ls")]), para("after")]),
    ]);
  });

  it("keeps code lines that look like the next item in their fence", () => {
    expect(blocks("1. Run:\n  ```bash\n  1. x\n  ```\n  2. b")).toEqual([list(true, [para("Run:"), code("1. x")], [para("b")])]);
  });

  it("stops nesting a line of markers, in linear time", () => {
    const start = performance.now();
    const text = JSON.stringify(blocks(`${"- ".repeat(16 * 1024)}x`));
    expect(performance.now() - start).toBeLessThan(1000);
    expect(text.match(/"list"/g)!.length).toBeLessThan(20);
  });
});

describe("parseInline", () => {
  it("reads code, bold, italics and links", () => {
    expect(parseInline("Run `pnpm test`, **then** _commit_ ([docs](https://cua.ai/docs)).")).toEqual([
      { type: "text", text: "Run " },
      { type: "code", text: "pnpm test" },
      { type: "text", text: ", " },
      { type: "strong", children: [{ type: "text", text: "then" }] },
      { type: "text", text: " " },
      { type: "em", children: [{ type: "text", text: "commit" }] },
      { type: "text", text: " (" },
      { type: "link", href: "https://cua.ai/docs", children: [{ type: "text", text: "docs" }] },
      { type: "text", text: ")." },
    ]);
  });

  it("leaves unclosed marks, snake_case and unsafe links as text", () => {
    expect(parseInline("half **bold")).toEqual([{ type: "text", text: "half **bold" }]);
    expect(parseInline("a snake_case_name")).toEqual([{ type: "text", text: "a snake_case_name" }]);
    expect(parseInline("[x](javascript:alert(1))")).toEqual([{ type: "text", text: "[x](javascript:alert(1))" }]);
  });

  it.each([
    "Call mcp__cua__create_space next.",
    "Renamed _build_index to _make_index.",
    "Set MY__APP__TOKEN and _private_key",
    "call _run (_later)",
    "call __run (__later)",
    "half _open_ended",
  ])("leaves the underscores of a name as typed: %s", (text) => {
    expect(parseInline(text)).toEqual([{ type: "text", text }]);
  });

  it("reads underscore marks around names that have underscores of their own", () => {
    const text = (t: string) => ({ type: "text", text: t });
    expect(parseInline("_build_index_ and __mcp__cua__exec__.")).toEqual([
      { type: "em", children: [text("build_index")] },
      text(" and "),
      { type: "strong", children: [text("mcp__cua__exec")] },
      text("."),
    ]);
    expect(parseInline("__a _b_ c__ (_d_) ___e___")).toEqual([
      { type: "strong", children: [text("a "), { type: "em", children: [text("b")] }, text(" c")] },
      text(" ("),
      { type: "em", children: [text("d")] },
      text(") "),
      { type: "strong", children: [text("_e")] },
      text("_"),
    ]);
    expect(parseInline("_foo _bar_")).toEqual([text("_foo "), { type: "em", children: [text("bar")] }]);
  });

  it("links bare URLs without trailing punctuation", () => {
    expect(parseInline("See https://cua.ai/docs.")).toEqual([
      { type: "text", text: "See " },
      { type: "link", href: "https://cua.ai/docs", children: [{ type: "text", text: "https://cua.ai/docs" }] },
      { type: "text", text: "." },
    ]);
  });
});

describe("URLs with parentheses", () => {
  const text = (t: string) => ({ type: "text", text: t });
  const link = (href: string, words = href) => ({ type: "link", href, children: [text(words)] });
  const RUST = "https://en.wikipedia.org/wiki/Rust_(programming_language)";

  it("keeps balanced parentheses in a link's target", () => {
    expect(parseInline(`See [Rust](${RUST}).`)).toEqual([text("See "), link(RUST, "Rust"), text(".")]);
    expect(parseInline(`([Rust](${RUST}#History))`)).toEqual([text("("), link(`${RUST}#History`, "Rust"), text(")")]);
    expect(parseInline("[a](https://cua.ai/f(g(x))) [b](https://cua.ai)(c)")).toEqual([
      link("https://cua.ai/f(g(x))", "a"),
      text(" "),
      link("https://cua.ai", "b"),
      text("(c)"),
    ]);
  });

  it("keeps balanced parentheses in a bare URL, and leaves out those around it", () => {
    expect(parseInline(`See ${RUST}.`)).toEqual([text("See "), link(RUST), text(".")]);
    expect(parseInline(`(see ${RUST}#History)`)).toEqual([text("(see "), link(`${RUST}#History`), text(")")]);
    expect(parseInline("(https://cua.ai/f(g(x)))")).toEqual([text("("), link("https://cua.ai/f(g(x))"), text(")")]);
    expect(parseInline("(https://cua.ai/docs).")).toEqual([text("("), link("https://cua.ai/docs"), text(").")]);
  });

  it("ends a URL at a parenthesis nothing closes", () => {
    expect(parseInline("https://cua.ai/docs(see below)")).toEqual([link("https://cua.ai/docs"), text("(see below)")]);
    expect(parseInline("[a](https://cua.ai/f(x) b")).toEqual([link("https://cua.ai/f(x", "a"), text(" b")]);
  });

  it.each(["(", "(https://a", "[x](https://a(", "https://a(b) ", "(https://,"])("reads 32 KiB of %s in linear time", (unit) => {
    const open = unit.repeat(Math.ceil((32 * 1024) / unit.length));
    for (const t of [open, open + ")".repeat(32 * 1024)]) {
      const times = Array.from({ length: 5 }, () => {
        const start = performance.now();
        parseInline(t);
        return performance.now() - start;
      });
      expect(Math.min(...times)).toBeLessThan(50);
    }
  });
});

describe("hostile and half-typed text", () => {
  const SIZE = 32 * 1024;
  const fill = (unit: string) => unit.repeat(Math.ceil(SIZE / unit.length)).slice(0, SIZE);
  /** The best of a few runs: a busy machine slows one down, a quadratic pass slows all of them (seconds, not ms). */
  const bestMs = (run: () => unknown) =>
    Math.min(
      ...Array.from({ length: 5 }, () => {
        const start = performance.now();
        run();
        return performance.now() - start;
      }),
    );

  it.each([
    ["[", fill("[")],
    ["[](", fill("[](")],
    ["[x](", fill("[x](")],
    ["[x](https://a", fill("[x](https://a")],
    ["[[...]]", "[".repeat(SIZE / 2) + "]".repeat(SIZE / 2)],
    ["[[...](https://a...", `${"[".repeat(SIZE / 2)}](https://${"a".repeat(SIZE / 2)}`],
    ["`", fill("`")],
    ["`` then words", "`".repeat(SIZE / 2) + "a".repeat(SIZE / 2)],
    ["_", fill("_")],
    ["_a", fill("_a")],
    [" _a", fill(" _a")],
    [" __a", fill(" __a")],
    ["(__a", fill("(__a")],
  ])("reads 32 KiB of %s in linear time, as typed", (_name, text) => {
    expect(bestMs(() => parseInline(text))).toBeLessThan(50);
    if (!/https/.test(text)) expect(parseInline(text)).toEqual([{ type: "text", text }]);
  });

  it("reads a long heading of spaces or #s in linear time", () => {
    for (const c of [" ", "#", " #"]) expect(bestMs(() => parseBlocks(`# ${c.repeat(SIZE)}x`))).toBeLessThan(50);
    expect(parseBlocks("# Title ##\n## ##\n### C# notes").map((b) => b.block)).toEqual([
      { type: "heading", level: 1, text: "Title" },
      { type: "heading", level: 2, text: "" },
      { type: "heading", level: 3, text: "C# notes" },
    ]);
  });

  it("still finds the links among stray brackets", () => {
    const docs = (words: string) => ({ type: "link", href: "https://cua.ai", children: [{ type: "text", text: words }] });
    expect(parseInline("[ ] [a] [](x) [b](https://cua.ai) [c](https://cua.ai)")).toEqual([
      { type: "text", text: "[ ] [a] [](x) " },
      docs("b"),
      { type: "text", text: " " },
      docs("c"),
    ]);
    expect(parseInline("[[b](https://cua.ai)")).toEqual([docs("[b")]);
    expect(parseInline(`${"[x](".repeat(3)}[b](https://cua.ai)`).at(-1)).toEqual(docs("b"));
    expect(parseInline("[b](https://cua.ai not a target) [c](mailto:a@b.co)").at(-1)).toMatchObject({ type: "link", href: "mailto:a@b.co" });
  });

  it("closes a code span at the next run of backticks at least as long", () => {
    expect(parseInline("``a`b``` c")).toEqual([
      { type: "code", text: "a`b" },
      { type: "text", text: "` c" },
    ]);
  });

  it("normalizes line endings to spaces inside a code span", () => {
    expect(parseInline("`inline\ncode`")).toEqual([{ type: "code", text: "inline code" }]);
    expect(parseInline("`a\r\nb`")).toEqual([{ type: "code", text: "a b" }]);
    expect(parseInline("`a\rb`")).toEqual([{ type: "code", text: "a b" }]);
    expect(parseInline("` hello\nworld `")).toEqual([{ type: "code", text: "hello world" }]);
    expect(parseInline("` a `")).toEqual([{ type: "code", text: "a" }]);
    expect(parseInline("` `")).toEqual([{ type: "code", text: " " }]);
    expect(parseInline("`  `")).toEqual([{ type: "code", text: "  " }]);
    expect(parseInline("`\n\n`")).toEqual([{ type: "code", text: "  " }]);
    expect(parseInline("before `a\nb\nc` after")).toEqual([
      { type: "text", text: "before " },
      { type: "code", text: "a b c" },
      { type: "text", text: " after" },
    ]);
  });

  it("normalizes newlines across paragraph continuation in parseBlocks + parseInline", () => {
    const blocks = parseBlocks("The call is `myFunction(longArg1,\nlongArg2)` which works.");
    const inline = parseInline((blocks[0]!.block as { text: string }).text);
    expect(inline).toEqual([
      { type: "text", text: "The call is " },
      { type: "code", text: "myFunction(longArg1, longArg2)" },
      { type: "text", text: " which works." },
    ]);
  });
});
