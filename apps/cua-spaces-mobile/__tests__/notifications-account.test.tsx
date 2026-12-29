// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, render, waitFor } from "@testing-library/react-native";
import * as Notifications from "expo-notifications";

import { createDemoBackend } from "../src/data/demo/backend";
import type { Backend } from "../src/data/types";
import { ACTION_ALLOW, ACTION_DENY, setUpNotifications } from "../src/notifications";
import { dataOf, MockPushProvider } from "../src/notifications/mockPush";
import { forgetPush, syncPush, usePushState, withdrawPush } from "../src/notifications/push";
import { useNotifier } from "../src/notifications/useNotifier";
import { BackendProvider } from "../src/state/backend";
import { ThemeProvider } from "../src/theme/theme";
import { installFixtureCore, uninstallCore } from "./helpers/core";

jest.mock("expo-router", () => ({ useRouter: () => ({ push: jest.fn() }) }));
jest.mock("../src/state/app", () => ({ useApp: () => ({ deviceId: () => "dev_0123456789abcdef01234567" }) }));

beforeAll(installFixtureCore);
afterAll(uninstallCore);

const N = Notifications as unknown as Record<string, jest.Mock>;
const SPACE = "relay:sample-checkout-api";
const settle = () => new Promise((r) => setTimeout(r, 20));

function Harness() {
  useNotifier();
  return null;
}
const mount = async () => {
  const answer = jest.fn(async () => null);
  const backend = { ...createDemoBackend({ now: () => 1_800_000_000_000, wordMs: 0 }), answer } as unknown as Backend;
  const ui = await render(
    <ThemeProvider force="light">
      <BackendProvider backend={backend}>
        <Harness />
      </BackendProvider>
    </ThemeProvider>,
  );
  await waitFor(() => expect(N.addNotificationResponseReceivedListener).toHaveBeenCalled());
  await settle();
  return { answer, ui, tap: N.addNotificationResponseReceivedListener!.mock.calls.at(-1)![0] as (r: unknown) => void };
};
const allow = (identifier: string) => ({
  actionIdentifier: ACTION_ALLOW,
  notification: { request: { identifier, content: { data: dataOf(new MockPushProvider().approval(SPACE, 8)) } } },
});

describe("an Allow pressed on an alert", () => {
  afterEach(() => N.getLastNotificationResponseAsync!.mockResolvedValue(null));

  it("is not answered again by the next account when the system hands the same response over again", async () => {
    const first = await mount();
    const r = allow("replay-1");
    first.tap(r);
    expect(first.answer).toHaveBeenCalledTimes(1);
    await first.ui.unmount();
    N.getLastNotificationResponseAsync!.mockResolvedValue(r);
    const next = await mount();
    expect(next.answer).not.toHaveBeenCalled();
  });

  it("that opened the app is answered once, though it comes both ways", async () => {
    const r = allow("cold-1");
    N.getLastNotificationResponseAsync!.mockResolvedValue(r);
    const { answer, tap } = await mount();
    tap(r);
    await settle();
    expect(answer).toHaveBeenCalledTimes(1);
  });
});

it("no alert is posted for an account that left while it was being looked up", async () => {
  jest.useFakeTimers();
  N.getPermissionsAsync!.mockResolvedValue({ granted: true, canAskAgain: true });
  N.scheduleNotificationAsync!.mockClear();
  const demo = createDemoBackend({ now: () => 1_800_000_000_000, wordMs: 0 });
  let listed = 0;
  const held: (() => void)[] = [];
  const backend = {
    ...demo,
    push: undefined,
    listSpaces: async () => {
      const l = await demo.listSpaces();
      // The first list has nobody waiting, so what the second one brings is news.
      return listed++ ? l : { ...l, spaces: l.spaces.filter((s) => s.tone !== "you") };
    },
    members: async (id: string) => {
      await new Promise<void>((r) => held.push(r));
      return demo.members(id);
    },
  } as unknown as Backend;
  const ui = await render(
    <ThemeProvider force="light">
      <BackendProvider backend={backend}>
        <Harness />
      </BackendProvider>
    </ThemeProvider>,
  );
  for (let i = 0; i < 40 && !held.length; i++) await act(async () => void (await jest.advanceTimersByTimeAsync(1_000)));
  expect(held.length).toBeGreaterThan(0);
  await ui.unmount();
  for (let i = 0; i < 20; i++) {
    held.splice(0).forEach((r) => r());
    await jest.advanceTimersByTimeAsync(10);
  }
  expect(N.scheduleNotificationAsync).not.toHaveBeenCalled();
  N.getPermissionsAsync!.mockResolvedValue({ granted: false, canAskAgain: true });
  jest.useRealTimers();
});

it("Allow and Decline both ask to unlock the phone first", async () => {
  N.setNotificationCategoryAsync!.mockClear();
  await setUpNotifications();
  const actions = N.setNotificationCategoryAsync!.mock.calls.flatMap((c) => c[1] as { identifier: string; options?: { isAuthenticationRequired?: boolean } }[]);
  for (const id of [ACTION_ALLOW, ACTION_DENY]) expect(actions.find((a) => a.identifier === id)?.options?.isAuthenticationRequired).toBe(true);
});

const kv = () => {
  const m = new Map<string, string>();
  return {
    getItem: async (k: string) => m.get(k) ?? null,
    setItem: async (k: string, v: string) => void m.set(k, v),
    removeItem: async (k: string) => void m.delete(k),
  };
};

describe("the push registration when an account leaves", () => {
  it("a registration still under way is withdrawn after it lands, never left on", async () => {
    const p = new MockPushProvider();
    const order: string[] = [];
    let land!: () => void;
    const backend = {
      ...createDemoBackend(),
      push: {
        ...p.transport,
        register: async () => {
          await new Promise<void>((r) => (land = r));
          order.push("registered");
        },
        unregister: async () => void order.push("withdrawn"),
      },
    } as unknown as Backend;
    const storage = kv();
    const sync = syncPush({
      backend,
      deviceId: "dev_0123456789abcdef01234567",
      permission: "granted",
      needsYou: true,
      done: false,
      token: async () => "ab".repeat(32),
      env: "sandbox",
      locale: "en",
      appId: "ai.cua.spaces.mobile",
      storage,
    });
    await waitFor(() => expect(land).toBeDefined());
    const out = withdrawPush(backend, storage);
    await settle();
    land();
    await Promise.all([sync, out]);
    expect(order).toEqual(["registered", "withdrawn"]);
    expect(usePushState.getState().registered).toBe(false);
    expect(await storage.getItem("cua-spaces-mobile.push.v1")).toBeNull();
  });

  it("its alerts leave the lock screen and the phone's push token ends, even while the relay does not answer", async () => {
    let answer!: () => void;
    const silent = { ...createDemoBackend(), push: { unregister: () => new Promise<void>((r) => (answer = r)) } } as unknown as Backend;
    void withdrawPush(silent, kv());
    void forgetPush(kv());
    await settle();
    expect(N.dismissAllNotificationsAsync).toHaveBeenCalled();
    expect(N.unregisterForNotificationsAsync).toHaveBeenCalled();
    answer();
  });
});
