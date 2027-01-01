// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The Enter that confirms text in an input method (Japanese, Chinese, Korean) sends, picks and saves nothing.

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { AgentAccount } from "@/bridge";
import { AskBox } from "@/components/ask-first/ask-box";
import { Composer } from "@/components/space-thread/composer";
import type { AgentSelection } from "@/lib/ask-first-model";
import { isImeKey } from "@/lib/ime";

import { mountApp, stubBrowserApis } from "./app-harness";

stubBrowserApis();
afterEach(cleanup);

const q = (s: string) => document.querySelector<HTMLElement>(s);
const box = () => q("textarea") as HTMLTextAreaElement;
const type = (value: string) => fireEvent.change(box(), { target: { value, selectionStart: value.length } });

/** The confirming Enter as each engine reports it. */
const CONFIRMING = [
  ["Chromium", { key: "Enter", keyCode: 229, isComposing: true }],
  ["WebKit, after the composition ended", { key: "Enter", keyCode: 229, isComposing: false }],
] as const;
const ENTER = { key: "Enter", keyCode: 13 };

const MODEL = { id: "gpt-5.5", label: "GPT-5.5", fast: false, default: true };
const ACCOUNT: AgentAccount = {
  provider: "openai",
  providerLabel: "OpenAI",
  icon: "openai",
  env: "OPENAI_API_KEY",
  slot: null,
  line: "ChatGPT",
  via: "sign-in",
  selected: true,
  models: [MODEL],
  defaultModel: MODEL.id,
};
const CODEX: AgentSelection = {
  group: { harness: "openai-codex", app: "codex", label: "Codex", state: "connected", accounts: [ACCOUNT], signInLabel: "Sign in" },
  account: ACCOUNT,
  model: MODEL,
  harness: "openai-codex",
  effort: null,
};

describe.each(CONFIRMING)("the Enter that confirms composed text (%s)", (_engine, confirm) => {
  it("is the input method's, and a plain Enter is not", () => {
    expect(isImeKey(new KeyboardEvent("keydown", confirm))).toBe(true);
    expect(isImeKey(new KeyboardEvent("keydown", ENTER))).toBe(false);
  });

  it("does not send a Space's message; the next Enter does", async () => {
    const onSend = vi.fn(async () => {});
    render(<Composer placeholder="Message room" candidates={[]} handles={new Set()} agentHarness={() => ""} onSend={onSend} />);
    type("日本語");
    fireEvent.keyDown(box(), confirm);
    expect(onSend).not.toHaveBeenCalled();
    expect(box().value).toBe("日本語");
    await act(async () => void fireEvent.keyDown(box(), ENTER));
    expect(onSend).toHaveBeenCalledExactlyOnceWith("日本語");
  });

  it("neither starts Home's task nor picks a computer from the @ list", () => {
    const onSubmit = vi.fn();
    const onWhere = vi.fn();
    function Home() {
      const [text, setText] = useState("");
      return (
        <AskBox
          text={text}
          onText={setText}
          view={null}
          selected={CODEX}
          onPickAccount={() => {}}
          onModel={() => {}}
          onSignIn={() => {}}
          repo={null}
          where={{ kind: "agent" }}
          onWhere={onWhere}
          kinds={[]}
          spaces={[]}
          machines={[{ id: "m-this", name: "studio", current: true, online: true, os: "macos" }]}
          agentHome
          busy={false}
          onSubmit={onSubmit}
        />
      );
    }
    render(<Home />);
    type("@");
    expect(q("[data-at-option='m-this']")).not.toBeNull();
    fireEvent.keyDown(box(), confirm);
    expect(onWhere).not.toHaveBeenCalled();
    fireEvent.keyDown(box(), ENTER);
    expect(onWhere).toHaveBeenCalledOnce();

    type("日本語");
    fireEvent.keyDown(box(), confirm);
    expect(onSubmit).not.toHaveBeenCalled();
    fireEvent.keyDown(box(), ENTER);
    expect(onSubmit).toHaveBeenCalledOnce();
  });

  it("does not save a Space's new name", { timeout: 30000 }, async () => {
    const renames: unknown[] = [];
    await mountApp("/spaces", {
      failsCreates: false,
      listsGhost: false,
      intercept: (op, args) => (op === "spaces.rename" ? (renames.push(args), null) : undefined),
    });
    const name = await waitFor(() => {
      const el = q('[data-tree-name="relay:linux-box/ubuntu-build"]');
      expect(el).not.toBeNull();
      return el!;
    });
    fireEvent.click(name, { detail: 1 });
    fireEvent.click(name, { detail: 2 });
    fireEvent.doubleClick(name);
    const input = await waitFor(() => {
      const el = q("[data-tree-rename-input]");
      expect(el).not.toBeNull();
      return el!;
    });
    fireEvent.change(input, { target: { value: "ビルド" } });
    fireEvent.keyDown(input, confirm);
    expect(q("[data-tree-rename-input]")).not.toBeNull();
    expect(renames).toEqual([]);
    fireEvent.keyDown(input, ENTER);
    await waitFor(() => expect(renames).toEqual([{ spaceId: "relay:linux-box/ubuntu-build", name: "ビルド" }]));
  });
});
