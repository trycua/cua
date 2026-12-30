// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Reading older entries into a Space's thread: what you were looking at stays
// where it was, whatever arrives while they load.

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import type { ThreadItem } from "@/bridge";
import type { Roster } from "./roster";
import { ThreadView } from "./thread-view";

const ROW = 40;
const roster = { people: [], agents: [] } as unknown as Roster;
// The divider is the thread's simplest row: these tests are about where rows sit, not what they say.
const row = (n: number) => ({ type: "unread", key: `k${n}` }) as unknown as ThreadItem;
const rows = (from: number, to: number) => Array.from({ length: to - from }, (_, i) => row(from + i));

beforeEach(() => {
  globalThis.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockImplementation(function (this: HTMLElement) {
    return this.querySelectorAll("[data-unread]").length * ROW;
  });
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(300);
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

/** A thread of 20 rows (100 to 119) whose older ones (80 to 99) come when `load` is called. */
function thread() {
  let load!: () => void;
  let fail!: () => void;
  let append!: () => void;
  const asked = vi.fn();
  function Page() {
    const [items, setItems] = useState(() => rows(100, 120));
    append = () => setItems((was) => [...was, row(120)]);
    return (
      <ThreadView
        items={items}
        roster={roster}
        empty={null}
        onAnswer={async () => {}}
        onOpenAttachment={() => {}}
        onReachTop={async () => {
          asked();
          await new Promise<void>((resolve, reject) => {
            load = resolve;
            fail = () => reject(new Error("offline"));
          });
          setItems((was) => [...rows(80, 100), ...was]);
        }}
      />
    );
  }
  const { container } = render(<Page />);
  const el = container.querySelector<HTMLElement>("[data-thread]")!;
  const scrollTo = (top: number) => {
    el.scrollTop = top;
    fireEvent.scroll(el);
  };
  const settle = (f: () => void) =>
    act(async () => {
      f();
      await new Promise((r) => setTimeout(r, 0));
    });
  return { el, asked, scrollTo, load: () => settle(() => load()), fail: () => settle(() => fail()), append: () => settle(() => append()) };
}

it("keeps your place when older entries come in above", async () => {
  const t = thread();
  t.scrollTo(60);
  await t.load();
  expect(t.el.scrollTop).toBe(60 + 20 * ROW);
  // And the next scroll to the top asks for more.
  t.scrollTo(10);
  expect(t.asked).toHaveBeenCalledTimes(2);
});

it("keeps your place when a new entry arrives while the older ones load", async () => {
  const t = thread();
  t.scrollTo(60);
  await t.append();
  expect(t.el.scrollTop).toBe(60);
  await t.load();
  expect(t.el.scrollTop).toBe(60 + 20 * ROW);
});

it("leaves the place to one of us: the browser's own anchoring is off only while older entries load", async () => {
  const t = thread();
  t.scrollTo(60);
  expect(t.el.style.overflowAnchor).toBe("none");
  await t.load();
  expect(t.el.style.overflowAnchor).toBe("");
});

it("asks again after a read that failed", async () => {
  const t = thread();
  t.scrollTo(60);
  await t.fail();
  t.scrollTo(50);
  expect(t.asked).toHaveBeenCalledTimes(2);
});
