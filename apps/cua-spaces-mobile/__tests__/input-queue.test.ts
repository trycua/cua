// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import type { InputAction } from "../src/data/types";
import { createInputQueue, MAX_WAITING } from "../src/features/stream/inputQueue";

const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};
const click = (x: number): InputAction => ({ type: "click", x, y: 0 });

function stuck() {
  const sent: InputAction[] = [];
  const answers: { ok(): void; fail(e: Error): void }[] = [];
  const settled = jest.fn();
  const q = createInputQueue((a) => {
    sent.push(a);
    return new Promise<void>((ok, fail) => answers.push({ ok, fail }));
  }, settled);
  return { q, sent, answers, settled };
}

describe("what waits to reach a desktop", () => {
  it("is bounded, and scrolling adds up", async () => {
    const { q, sent, answers } = stuck();
    q.push(click(0));
    for (let i = 0; i < 1_000; i++) q.push({ type: "scroll", x: 0.5, y: 0.5, dx: 0, dy: 2 });
    answers[0]!.ok();
    await settle();
    expect(sent[1]).toMatchObject({ type: "scroll", dy: 2_000 });
    for (let i = 0; i < 1_000; i++) q.push(click(i));
    for (let i = 1; i < answers.length; i++) {
      answers[i]!.ok();
      await settle();
    }
    expect(sent.length).toBe(2 + MAX_WAITING);
  });

  it("is dropped behind a call that failed, and the next touch goes", async () => {
    const { q, sent, answers, settled } = stuck();
    q.push(click(1));
    q.push(click(2));
    answers[0]!.fail(new Error("no"));
    await settle();
    expect(sent).toHaveLength(1);
    expect(settled).toHaveBeenCalledWith(expect.any(Error));
    q.push(click(3));
    expect(sent).toHaveLength(2);
  });
});
