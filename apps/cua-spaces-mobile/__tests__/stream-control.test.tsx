// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import * as LocalAuthentication from "expo-local-authentication";

import { useLock, VIEWER_FRESH_MS } from "../src/auth/lock";
import { createDemoBackend } from "../src/data/demo/backend";
import type { Backend, InputAction, StreamTicket } from "../src/data/types";
import { StreamView } from "../src/features/stream/StreamView";
import { BackendProvider } from "../src/state/backend";
import { usePrefs } from "../src/state/prefs";
import { ThemeProvider } from "../src/theme/theme";

interface Handlers {
  onStart?(e: object): void;
  onChange?(e: object): void;
}
type Drawn = { toGestureArray(): { config: { minPointers?: number; enabled?: boolean }; handlers: Handlers }[] };
let mockDrawn: Drawn | null = null;

// The gesture library needs the native animation runtime to draw, so a test makes its touches on the gestures it was given.
jest.mock("react-native-gesture-handler", () => ({
  ...jest.requireActual("react-native-gesture-handler"),
  GestureDetector: ({ gesture, children }: { gesture: Drawn; children: unknown }) => {
    mockDrawn = gesture;
    return children;
  },
}));

const authenticate = LocalAuthentication.authenticateAsync as jest.Mock;

const ticket = (n: string, livesMs = 300_000): StreamTicket => ({
  viewerUrl: `https://relay.cua.ai/m/${n}/viewer/#ticket=t`,
  expiresAtMs: Date.now() + livesMs,
  width: 1600,
  height: 900,
});

/** A backend for the signed-in account (not sample data), whose desktop calls the test plays. */
const liveBackend = (over: Partial<Backend>): Backend => {
  const demo = createDemoBackend();
  return { ...demo, capabilities: { ...demo.capabilities, sample: false }, streamTicket: async (id: string) => ticket(id), ...over } as Backend;
};
const view = (backend: Backend, p: { spaceId?: string; controlled?: boolean; mode?: "full" | "compact" } = {}) => (
  <ThemeProvider force="light">
    <BackendProvider backend={backend}>
      <StreamView
        spaceId={p.spaceId ?? "space-a"}
        scene="blank"
        mode={p.mode ?? "full"}
        controlled={p.controlled ?? false}
        onClose={() => {}}
        onToggleControl={() => {}}
      />
    </BackendProvider>
  </ThemeProvider>
);
type Node = { type: string; props: Record<string, unknown>; children: (Node | string)[] | null };
const find = (type: string): Node | undefined => {
  const walk = (n: unknown): Node | undefined => {
    if (Array.isArray(n)) return n.map(walk).find(Boolean);
    const o = n as Node | null;
    if (!o || typeof o === "string") return undefined;
    return o.type === type ? o : walk(o.children);
  };
  return walk(screen.toJSON());
};
const page = () => find("WebView");
const advance = (ms: number) => act(async () => void (await jest.advanceTimersByTimeAsync(ms)));

beforeEach(() => {
  authenticate.mockReset().mockResolvedValue({ success: true });
  usePrefs.setState({ requireUnlock: true });
  useLock.setState({ unlockedAt: Date.now(), leftAt: null });
});
afterEach(() => jest.useRealTimers());

describe("opening a desktop", () => {
  it.each(["full", "compact"] as const)("asks for a fresh unlock first, in the %s view too", async (mode) => {
    authenticate.mockResolvedValue({ success: false });
    useLock.setState({ unlockedAt: Date.now() - VIEWER_FRESH_MS - 1_000 });
    const streamTicket = jest.fn(async () => ticket("space-a"));
    await render(view(liveBackend({ streamTicket }), { mode }));
    expect(await screen.findByText("Unlock to see this desktop")).toBeTruthy();
    expect(page()).toBeUndefined();
    expect(streamTicket).not.toHaveBeenCalled();
  });

  it("the page can load only its own viewer, and nothing it asks for is handed to other apps", async () => {
    await render(view(liveBackend({})));
    await waitFor(() => expect(page()).toBeTruthy());
    // The web view gives an address its list does not have to the system to open, so every address must reach the check.
    expect(page()!.props.originWhitelist).toEqual(["*"]);
    const may = page()!.props.onShouldStartLoadWithRequest as (r: { url: string }) => boolean;
    expect(may({ url: "tel:123" })).toBe(false);
    expect(may({ url: "https://evil.example/" })).toBe(false);
  });

  it("another Space never shows the desktop of the one before", async () => {
    const backend = liveBackend({
      streamTicket: async (id: string) => {
        if (id === "space-b") throw new Error("This computer is asleep.");
        return ticket(id);
      },
    });
    const ui = await render(view(backend));
    await waitFor(() => expect(page()).toBeTruthy());
    await ui.rerender(view(backend, { spaceId: "space-b" }));
    await waitFor(() => expect(page()).toBeUndefined());
  });

  it("asks again when renewing its ticket failed, so the picture does not end", async () => {
    jest.useFakeTimers();
    useLock.setState({ unlockedAt: Date.now() });
    const streamTicket = jest
      .fn()
      .mockImplementationOnce(async () => ticket("one", 120_000))
      .mockImplementationOnce(async () => {
        throw new TypeError("Network request failed");
      })
      .mockImplementation(async () => ticket("two"));
    await render(view(liveBackend({ streamTicket })));
    await advance(0);
    await advance(61_000);
    expect(streamTicket).toHaveBeenCalledTimes(2);
    await advance(6_000);
    expect(streamTicket).toHaveBeenCalledTimes(3);
    expect((page()!.props.source as { uri: string }).uri).toContain("/m/two/");
  });
});

describe("typing on a desktop", () => {
  const input = () => screen.queryByLabelText("Type on the desktop", { includeHiddenElements: true });
  const type = (text: string) => act(async () => void (input()!.props.onChangeText as (t: string) => unknown)(text));

  it("arrives in the order it was typed, one call at a time, and stops with control", async () => {
    const got: string[] = [];
    const waiting: (() => void)[] = [];
    const sendInput = jest.fn(async (_s: string, a: InputAction) => {
      got.push(a.type === "type" ? a.text : a.type);
      await new Promise<void>((r) => waiting.push(r));
    });
    const backend = liveBackend({ sendInput });
    const ui = await render(view(backend, { controlled: true }));
    await waitFor(() => expect(input()).toBeTruthy());
    for (const ch of ["l", "s", " -a"]) await type(ch);
    expect(got).toEqual(["l"]);
    await act(async () => waiting.shift()!());
    expect(got).toEqual(["l", "s -a"]);
    await type("rm");
    await ui.rerender(view(backend, { controlled: false }));
    await act(async () => waiting.shift()!());
    // Given back: what was still waiting is not typed, and there is nothing left to type into.
    expect(got).toEqual(["l", "s -a"]);
    expect(input()).toBeNull();
  });

  it("a modifier goes with the next letter or Return, once", async () => {
    const got: InputAction[] = [];
    const backend = liveBackend({ sendInput: async (_s, a) => void got.push(a) });
    await render(view(backend, { controlled: true }));
    await waitFor(() => expect(input()).toBeTruthy());
    await fireEvent.press(screen.getByLabelText("Keys row"));
    const ctrl = () => screen.getByLabelText("Ctrl");
    await fireEvent.press(ctrl());
    expect(ctrl().props.accessibilityState).toMatchObject({ selected: true });
    await type("c");
    expect(ctrl().props.accessibilityState).toMatchObject({ selected: false });
    await type("c");
    await fireEvent.press(ctrl());
    await act(async () => void (input()!.props.onSubmitEditing as () => unknown)());
    expect(got).toEqual([
      { type: "key", key: "c", modifiers: ["ctrl"] },
      { type: "type", text: "c" },
      { type: "key", key: "return", modifiers: ["ctrl"] },
    ]);
  });

  it("Backspace deletes on the desktop, although the typing box is always empty", async () => {
    const got: InputAction[] = [];
    await render(view(liveBackend({ sendInput: async (_s, a) => void got.push(a) }), { controlled: true }));
    await waitFor(() => expect(input()).toBeTruthy());
    const press = (key: string) => act(async () => void (input()!.props.onKeyPress as ((e: unknown) => unknown) | undefined)?.({ nativeEvent: { key } }));
    // A letter's key press says nothing by itself: its text comes with the change.
    await press("l");
    await type("l");
    await press("Backspace");
    expect(got).toEqual([
      { type: "type", text: "l" },
      { type: "key", key: "backspace", modifiers: [] },
    ]);
  });
});

describe("scrolling a desktop with two fingers", () => {
  /** The wheel lines a computer makes of the calls, by its own rules (`cua-spacesd-desktop`): 40 points a line, each call on its own. */
  const lines = {
    linux: (calls: InputAction[]) => calls.reduce((n, a) => n + (a.type === "scroll" ? Math.round(a.dy / 40) : 0), 0),
    // A Mac or PC scrolls at least one line for a call, down unless the call says up.
    macOrPc: (calls: InputAction[]) =>
      calls.reduce((n, a) => n + (a.type === "scroll" ? (a.dy >= 0 ? 1 : -1) * Math.min(50, Math.max(1, Math.round(Math.abs(a.dy) / 40))) : 0), 0),
  };
  const desktop = async () => {
    const got: InputAction[] = [];
    await render(view(liveBackend({ sendInput: async (_s, a) => void got.push(a) }), { controlled: true }));
    await waitFor(() => expect(page()).toBeTruthy());
    /** Two fingers that move by `step` points in each of `events` touch events. */
    const swipe = (step: number, events: number) =>
      act(async () => {
        const g = mockDrawn!.toGestureArray().find((x) => x.config.minPointers === 2)!;
        expect(g.config.enabled).toBe(true);
        g.handlers.onStart?.({});
        for (let i = 0; i < events; i++) {
          g.handlers.onChange!({ x: 0.5, y: 0.5, changeX: 0, changeY: step });
          // The computer takes each call before the next touch event, so nothing adds up while it waits.
          for (let t = 0; t < 5; t++) await Promise.resolve();
        }
      });
    return { got, swipe };
  };

  it.each([
    ["slowly up the page", 0.25, 1_600, -10],
    ["slowly down the page", -0.25, 1_600, 10],
    ["at a reading pace", -8, 50, 10],
    ["in one flick", -80, 5, 10],
  ])("goes as far as the fingers did, %s, on every computer", async (_how, step, events, want) => {
    const { got, swipe } = await desktop();
    await swipe(step, events);
    expect({ linux: lines.linux(got), macOrPc: lines.macOrPc(got) }).toEqual({ linux: want, macOrPc: want });
    expect(got.length).toBeLessThanOrEqual(10);
  });

  it("fingers that rest or barely move scroll nothing, and nothing is left for the next swipe", async () => {
    const { got, swipe } = await desktop();
    await swipe(0, 20);
    await swipe(-1, 39);
    await swipe(-1, 39);
    expect(got).toEqual([]);
    await swipe(-1, 40);
    expect(got).toEqual([expect.objectContaining({ type: "scroll", dx: 0, dy: 40 })]);
  });
});
