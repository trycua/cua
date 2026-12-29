// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The alerts this phone posts itself: one for each new thing that waits on the reader, never for one that was already
// there, and Allow and Decline only where they answer something.

import { act, render, waitFor } from "@testing-library/react-native";
import * as Notifications from "expo-notifications";

import { createDemoBackend } from "../src/data/demo/backend";
import type { AgentMember, Backend, SpaceList } from "../src/data/types";
import { postNeedsYou } from "../src/notifications";
import { useNotifier } from "../src/notifications/useNotifier";
import { BackendProvider } from "../src/state/backend";
import { ThemeProvider } from "../src/theme/theme";
import { installFixtureCore, uninstallCore } from "./helpers/core";

jest.mock("expo-router", () => ({ useRouter: () => ({ push: jest.fn() }) }));
jest.mock("../src/state/app", () => ({ useApp: () => ({ deviceId: () => "dev_0123456789abcdef01234567" }) }));
const mockList: { current: SpaceList | null } = { current: null };
jest.mock("../src/state/backend", () => ({ ...jest.requireActual("../src/state/backend"), useSpaceList: () => ({ list: mockList.current }) }));

beforeAll(installFixtureCore);
afterAll(uninstallCore);

const schedule = Notifications.scheduleNotificationAsync as jest.Mock;
beforeEach(() => {
  schedule.mockClear();
  (Notifications.getPermissionsAsync as jest.Mock).mockResolvedValue({ granted: true, canAskAgain: true });
});

const list = (...tones: string[]) =>
  ({ spaces: tones.map((tone, i) => ({ id: `relay:${i}`, name: `space-${i}`, tone, statusLine: "Waiting for you" })), machines: [] }) as unknown as SpaceList;
const waiting = (...seqs: number[]) =>
  [{ name: "claude", needsYou: seqs.map((seq) => ({ seq, kind: "approval", text: `approval ${seq}` })) }] as unknown as AgentMember[];

function Harness() {
  useNotifier();
  return null;
}
async function mount(members: jest.Mock) {
  const backend = { ...createDemoBackend(), members } as unknown as Backend;
  const ui = () => (
    <ThemeProvider force="light">
      <BackendProvider backend={backend}>
        <Harness />
      </BackendProvider>
    </ThemeProvider>
  );
  const settle = () => act(async () => void (await new Promise((r) => setTimeout(r, 20))));
  const show = async (l: SpaceList) => {
    mockList.current = l;
    await r.rerender(ui());
    await settle();
  };
  const r = await render(ui());
  await settle();
  return { show };
}
const posted = () => schedule.mock.calls.map((c) => c[0].content.body);

describe("alerts for what waits on you", () => {
  it("a Space whose agents could not be read posts nothing until they can", async () => {
    mockList.current = list("idle");
    const members = jest.fn();
    const { show } = await mount(members);
    members.mockRejectedValueOnce(new TypeError("Network request failed")).mockResolvedValue(waiting(7));
    await show(list("you"));
    expect(posted()).toEqual([]);
    await show(list("you"));
    expect(posted()).toEqual(["approval 7"]);
  });

  it("what was waiting when the app opened is not news, also when it could only be read later", async () => {
    mockList.current = list("you");
    const members = jest.fn().mockRejectedValueOnce(new TypeError("Network request failed")).mockResolvedValue(waiting(7));
    const { show } = await mount(members);
    await show(list("you"));
    expect(posted()).toEqual([]);
    members.mockResolvedValue(waiting(7, 9));
    await show(list("you"));
    expect(posted()).toEqual(["approval 9"]);
  });

  it("nor when the next list comes before the first one was read", async () => {
    mockList.current = list("you");
    let first!: (m: AgentMember[]) => void;
    const members = jest
      .fn()
      .mockReturnValueOnce(new Promise((r) => (first = r)))
      .mockResolvedValue(waiting(7));
    const { show } = await mount(members);
    await show(list("you"));
    await act(async () => first(waiting(7)));
    await waitFor(() => expect(members).toHaveBeenCalledTimes(2));
    expect(posted()).toEqual([]);
  });

  it("has Allow and Decline only when there is an approval to answer", async () => {
    await postNeedsYou({ spaceName: "x", payload: { spaceId: "relay:0", seq: null, kind: "approval" }, text: "Waiting for you" });
    await postNeedsYou({ spaceName: "x", payload: { spaceId: "relay:0", seq: 7, kind: "approval" }, text: "approval 7" });
    expect(schedule.mock.calls.map((c) => c[0].content.categoryIdentifier)).toEqual([undefined, "needs-you"]);
  });

  it("a Space that waits with nothing to name alerts again the next time it waits", async () => {
    mockList.current = list("idle");
    const { show } = await mount(jest.fn().mockResolvedValue([]));
    await show(list("you"));
    await show(list("you"));
    expect(posted()).toEqual(["Waiting for you"]);
    await show(list("idle"));
    await show(list("you"));
    expect(posted()).toEqual(["Waiting for you", "Waiting for you"]);
  });
});
