// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Going from one Space to another: what you began in the first (a reply, a
// draft, a confirm) stays there and is never sent to the second.

import { act, cleanup, fireEvent, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { DEMO_THREAD_SPACE } from "@/bridge/adapters/demo/thread";
import { wasmBuilt } from "@/bridge/__tests__/testCore";
import { mountApp, stubBrowserApis } from "./app-harness";

afterEach(cleanup);
stubBrowserApis();

const OTHER = "local:design-review";
const q = (s: string) => document.querySelector<HTMLElement>(s);
const composer = () =>
  waitFor(() => {
    const el = q("[data-composer]") as HTMLTextAreaElement | null;
    expect(el?.disabled).toBe(false);
    return el!;
  });

describe.skipIf(!wasmBuilt)("from one Space's page to another's", () => {
  it("starts the second with an empty box, and answers nothing from the first", async () => {
    const posts: { spaceId: string; text: string; replyTo?: number }[] = [];
    const { router } = await mountApp(`/spaces/${encodeURIComponent(DEMO_THREAD_SPACE)}`, {
      failsCreates: false,
      listsGhost: false,
      intercept: (op, args) => {
        if (op === "thread.post") posts.push(args as (typeof posts)[number]);
        return undefined;
      },
    });
    await composer();
    const reply = await waitFor(() => {
      const el = q("[data-reply='claude']");
      expect(el).not.toBeNull();
      return el!;
    });
    await act(async () => {
      fireEvent.click(reply);
    });
    expect((await composer()).value).toBe("@claude ");

    await act(() => router.navigate({ to: "/spaces/$spaceId", params: { spaceId: OTHER } }));
    const box = await composer();
    expect(box.value).toBe("");
    await act(async () => {
      fireEvent.change(box, { target: { value: "@claude hello", selectionStart: 13 } });
      fireEvent.keyDown(box, { key: "Enter" });
      await new Promise((r) => setTimeout(r, 30));
    });
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0]).toMatchObject({ spaceId: OTHER, text: "@claude hello" });
    expect(posts[0]!.replyTo).toBeUndefined();
  });
});
