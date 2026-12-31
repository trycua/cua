// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { fireEvent, render, screen, waitFor } from "@testing-library/react-native";

import { createDemoBackend } from "../src/data/demo/backend";
import type { AgentMember, LiveAgent, ThreadEntry } from "../src/data/types";
import { ThreadScreen } from "../src/features/thread/ThreadScreen";
import { BackendProvider, clearThreadMemory } from "../src/state/backend";
import { ThemeProvider } from "../src/theme/theme";
import { installFixtureCore, uninstallCore } from "./helpers/core";
import { NOW } from "./helpers/render";

jest.mock("expo-router", () => ({ useRouter: () => ({ push: jest.fn() }) }));

// The first draw of the screen loads much of React Native, which a busy machine does slowly.
jest.setTimeout(30_000);

beforeAll(installFixtureCore);
afterAll(uninstallCore);

const member = (name: string, status: string, handle?: string): AgentMember => ({
  name,
  ...(handle ? { handle } : {}),
  harness: "claude-code",
  status,
  activity: null,
  sessions: 1,
  rights: null,
  youCan: null,
  heldBy: null,
  identity: null,
});

/** A Space with these agents, and these handles in its live rows. */
async function open(members: AgentMember[], live: string[]) {
  clearThreadMemory();
  const demo = createDemoBackend({ now: () => NOW, wordMs: 0 });
  const post = jest.fn(async (..._: Parameters<typeof demo.post>): Promise<ThreadEntry | null> => null);
  const stopAgent = jest.fn(async (_space: string, _name: string) => {});
  const agents = live.map((agent): LiveAgent => ({ agent, stage: "thinking" }));
  const backend = {
    ...demo,
    post,
    stopAgent,
    members: async () => members,
    readThread: async (...a: Parameters<typeof demo.readThread>) => ({ ...(await demo.readThread(...a)), live: { key: live.join(), agents } }),
  };
  await render(
    <ThemeProvider force="light">
      <BackendProvider backend={backend}>
        <ThreadScreen spaceId="relay:sample-ledger" onBack={() => {}} onFullStream={() => {}} />
      </BackendProvider>
    </ThemeProvider>,
  );
  await screen.findByText(/Matched 41 of 44/);
  await screen.findByLabelText(/^Stop/);
  // The agents are read after the thread: the picker offers them once they are in.
  const box = screen.getByTestId("composer-input");
  await fireEvent.changeText(box, "@");
  await fireEvent(box, "selectionChange", { nativeEvent: { selection: { start: 1, end: 1 } } });
  await screen.findAllByLabelText(/^Mention (?!someone)/);
  return { post, stopAgent, box };
}

const sentTo = async (post: jest.Mock) => {
  await waitFor(() => expect(post).toHaveBeenCalledTimes(1));
  const [, text, opts] = post.mock.calls[0]!;
  return { text, mode: opts.mode, agent: opts.agent };
};

// Two Spaces on one computer each have a `@claude`: the second one's is stored as `claude-2`, and its live row says `claude`.
describe("the `@claude` of a second Space on the computer", () => {
  const second = [member("claude-2", "working", "claude")];

  it("is stopped by the name the computer knows it by", async () => {
    const { stopAgent, box } = await open(second, ["claude"]);
    await fireEvent.changeText(box, "");
    await fireEvent.press(screen.getByTestId("composer-send"));
    await waitFor(() => expect(stopAgent).toHaveBeenCalledWith("relay:sample-ledger", "claude-2"));
  });

  it("gets a queued message by that name, and is called @claude in it", async () => {
    const { post, box } = await open(second, ["claude"]);
    await fireEvent.changeText(box, "then run the tests");
    await fireEvent.press(screen.getByTestId("composer-send"));
    expect(await sentTo(post)).toEqual({ text: "@claude then run the tests", mode: "queue", agent: "claude-2" });
  });

  it("is steered by that name", async () => {
    const { post, box } = await open(second, ["claude"]);
    await fireEvent.changeText(box, "@claude stop that");
    await fireEvent(screen.getByTestId("composer-send"), "accessibilityAction", { nativeEvent: { actionName: "steer" } });
    expect(await sentTo(post)).toEqual({ text: "@claude stop that", mode: "steer", agent: "claude-2" });
  });

  it("is offered as @claude in the picker", async () => {
    await open(second, ["claude"]);
    expect(screen.getByText("@claude")).toBeTruthy();
    expect(screen.queryByText("@claude-2")).toBeNull();
  });
});

describe("a message sent while an agent runs reaches the agents it names", () => {
  const both = [member("claude", "working"), member("codex", "working")];
  const oneIdle = [member("claude", "working"), member("codex", "idle")];
  const cases: [string, AgentMember[], string[], string, string | null][] = [
    ["the other running agent", both, ["claude", "codex"], "@codex review this", "codex"],
    ["an idle agent, through the thread, which wakes it", oneIdle, ["claude"], "@codex review this", null],
    ["several agents, through the thread, which gives it to each", both, ["claude", "codex"], "@claude @codex compare notes", null],
    ["everyone, through the thread", both, ["claude", "codex"], "@everyone stop and commit", null],
    ["the running agent when it names none", oneIdle, ["claude"], "also update the docs", "claude"],
  ];
  it.each(cases)("%s", async (_, members, live, text, agent) => {
    const { post, box } = await open(members, live);
    await fireEvent.changeText(box, text);
    await fireEvent.press(screen.getByTestId("composer-send"));
    expect(await sentTo(post)).toEqual({ text, mode: "queue", agent });
  });
});
