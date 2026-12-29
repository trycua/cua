// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import * as LocalAuthentication from "expo-local-authentication";

import { askUnlock, needsUnlock, useLock, VIEWER_FRESH_MS } from "../src/auth/lock";
import type { OutboxRow } from "../src/core/phone";
import { createDemoBackend } from "../src/data/demo/backend";
import type { Backend, SpaceSummary } from "../src/data/types";
import { HomeScreen } from "../src/features/home/HomeScreen";
import { ShareSheet } from "../src/features/home/ShareSheet";
import { SettingsScreen } from "../src/features/settings/SettingsScreen";
import { StartTaskSheet } from "../src/features/task/StartTaskSheet";
import { Composer } from "../src/features/thread/Composer";
import { setVoiceForTests } from "../src/features/thread/dictation";
import { parseInline } from "../src/features/thread/markdown";
import { BackendProvider } from "../src/state/backend";
import { usePrefs } from "../src/state/prefs";
import { StoresContext, type Stores } from "../src/state/stores";
import { ThemeProvider } from "../src/theme/theme";
import { installFixtureCore, uninstallCore } from "./helpers/core";

const mockApp = { account: null, signOut: jest.fn(), backend: { capabilities: { sample: false } }, deviceId: () => "dev_0123456789abcdef01234567" };
jest.mock("../src/state/app", () => ({ useApp: () => mockApp }));
jest.mock("expo-router", () => ({ useRouter: () => ({ push: jest.fn() }) }));

beforeAll(installFixtureCore);
afterAll(uninstallCore);

const authenticate = LocalAuthentication.authenticateAsync as jest.Mock;
const level = LocalAuthentication.getEnrolledLevelAsync as jest.Mock;
beforeEach(() => {
  authenticate.mockReset().mockResolvedValue({ success: true });
  level.mockReset().mockResolvedValue(3);
  usePrefs.setState({ requireUnlock: true });
  useLock.setState({ unlockedAt: Date.now(), leftAt: null });
});

describe("the phone's lock when things go wrong", () => {
  it("stays shut when the phone cannot say whether it has a passcode", async () => {
    level.mockRejectedValue(new Error("not available right now"));
    expect(await askUnlock("Open Cua Spaces")).toBe("cancelled");
  });

  it("a clock set back does not make an old unlock count", () => {
    expect(needsUnlock({ required: true, unlockedAt: 10_000, now: 5_000, maxAgeMs: VIEWER_FRESH_MS })).toBe(true);
    useLock.setState({ unlockedAt: 1_000, leftAt: null });
    useLock.getState().left(500_000);
    useLock.getState().returned(400_000);
    expect(useLock.getState().unlockedAt).toBeNull();
  });

  it("cannot be turned off without unlocking, however recent the last unlock", async () => {
    authenticate.mockResolvedValue({ success: false });
    await render(
      <ThemeProvider force="light">
        <SettingsScreen onClose={() => {}} />
      </ThemeProvider>,
    );
    await fireEvent(await screen.findByTestId("switch-lock"), "valueChange", false);
    await waitFor(() => expect(authenticate).toHaveBeenCalledTimes(1));
    await act(async () => {});
    expect(usePrefs.getState().requireUnlock).toBe(true);
  });
});

describe("dictation", () => {
  const voice = (start: () => Promise<void>) => {
    const mod = {
      available: true,
      status: jest.fn(async () => ({ microphone: "granted", speech: "granted", recognizer: true, onDevice: true, listening: false })),
      requestPermissions: jest.fn(),
      start: jest.fn(start),
      stop: jest.fn(async () => {}),
      addListener: jest.fn(() => ({ remove: () => {} })),
    };
    setVoiceForTests(mod as never);
    return mod;
  };
  const composer = () =>
    render(
      <ThemeProvider force="light">
        <Composer placeholder="Message" mentionables={[]} running={false} onSend={jest.fn()} onStop={jest.fn()} onSendWithScreen={jest.fn()} />
      </ThemeProvider>,
    );
  afterEach(() => setVoiceForTests(undefined));

  it("the microphone stops when the thread is left while it listens", async () => {
    const mod = voice(async () => {});
    const ui = await composer();
    await fireEvent(await screen.findByTestId("composer-mic"), "pressIn");
    await waitFor(() => expect(mod.start).toHaveBeenCalled());
    await act(async () => {});
    await ui.unmount();
    expect(mod.stop).toHaveBeenCalled();
  });

  it("and when it was left before the microphone had started", async () => {
    let started!: () => void;
    const mod = voice(() => new Promise((r) => (started = r)));
    const ui = await composer();
    await fireEvent(await screen.findByTestId("composer-mic"), "pressIn");
    await waitFor(() => expect(mod.start).toHaveBeenCalled());
    await ui.unmount();
    mod.stop.mockClear();
    await act(async () => started());
    expect(mod.stop).toHaveBeenCalled();
  });
});

describe("a message made to be slow", () => {
  it("is drawn in time that grows with its length, not with its square", () => {
    const time = (n: number) => {
      const s = "[".repeat(n);
      const t = performance.now();
      parseInline(s);
      return performance.now() - t;
    };
    time(1_000);
    expect(time(60_000)).toBeLessThan(500);
    expect(parseInline("see [the PR](https://github.com/a/b) now")[1]).toEqual({ t: "link", v: "the PR", href: "https://github.com/a/b" });
  });
});

describe("a message full of links that never close", () => {
  it("is drawn in time that grows with its length, and draws as the text it is", () => {
    const s = "[a](https://".repeat(20_000);
    const t = performance.now();
    const drawn = parseInline(s);
    expect(performance.now() - t).toBeLessThan(500);
    expect(drawn).toEqual([{ t: "text", v: s }]);
  });

  it("keeps drawing the links that do close", () => {
    expect(parseInline("[a](https://x [b](https://y.test/1) [c](https://) [d](https://z.test/@sam)")).toEqual([
      { t: "text", v: "[a](https://x " },
      { t: "link", v: "b", href: "https://y.test/1" },
      { t: "text", v: " [c](https://) " },
      { t: "link", v: "d", href: "https://z.test/@sam" },
    ]);
  });
});

describe("a link whose scheme is in capitals", () => {
  it("is drawn as a link, and the thread stays up", () => {
    expect(parseInline("see [log](HTTPS://x.test/a)")).toEqual([
      { t: "text", v: "see " },
      { t: "link", v: "log", href: "HTTPS://x.test/a" },
    ]);
  });
});

describe("a task that did not start", () => {
  it("can be tried again or deleted from Home", async () => {
    const row = (state: OutboxRow["state"]): OutboxRow => ({
      id: "m1",
      space: "task:task-1",
      kind: "task",
      text: "Fix the login",
      state,
      label: "Not sent",
      canRetry: true,
      canDiscard: true,
      retryLabel: "Retry",
      discardLabel: "Delete",
      mode: "send",
    });
    const outbox = {
      subscribe: () => () => {},
      getVersion: () => 0,
      view: () => ({ rows: [row("failed")], banner: "1 message did not send.", waiting: 0, failed: 1 }),
      retry: jest.fn(),
      discard: jest.fn(),
      setOnline: jest.fn(),
    };
    const cache = { loadSpaces: async () => null, saveSpaces: () => {}, flush: async () => {} };
    await render(
      <ThemeProvider force="light">
        <BackendProvider backend={createDemoBackend({ now: () => 1_800_000_000_000, wordMs: 0 })}>
          <StoresContext.Provider value={{ outbox, cache } as unknown as Stores}>
            <HomeScreen onOpen={() => {}} onSettings={() => {}} />
          </StoresContext.Provider>
        </BackendProvider>
      </ThemeProvider>,
    );
    await fireEvent.press(await screen.findByLabelText("Retry sending", { includeHiddenElements: true }));
    expect(outbox.retry).toHaveBeenCalledWith("m1");
    await fireEvent.press(screen.getByLabelText("Delete this message", { includeHiddenElements: true }));
    expect(outbox.discard).toHaveBeenCalledWith("m1");
  });
});

describe("a task Cua places", () => {
  it("is written down with the computer it goes to, so a second try cannot start it on another", async () => {
    const send = jest.fn((_m: unknown) => new Promise(() => {}));
    const outbox = {
      subscribe: () => () => {},
      getVersion: () => 0,
      view: () => ({ rows: [], banner: null, waiting: 0, failed: 0 }),
      send,
      setOnline: jest.fn(),
    };
    const backend = { ...createDemoBackend({ now: () => 1_800_000_000_000, wordMs: 0 }), taskHost: () => "studio" } as Backend;
    await render(
      <ThemeProvider force="light">
        <BackendProvider backend={backend}>
          <StoresContext.Provider value={{ outbox, cache: { loadSpaces: async () => null, saveSpaces: () => {}, flush: async () => {} } } as unknown as Stores}>
            <StartTaskSheet onClose={() => {}} onStarted={() => {}} newId={() => "task-0001"} />
          </StoresContext.Provider>
        </BackendProvider>
      </ThemeProvider>,
    );
    await screen.findByText("What do you want to do?");
    await fireEvent.changeText(screen.getByTestId("task-input"), "Once only");
    void fireEvent.press(screen.getByTestId("task-start"));
    await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    expect(send.mock.calls[0]![0]).toMatchObject({ kind: "task", extra: { host: "studio", request: { client_id: "task-0001" } } });
  });
});

describe("sharing a Space", () => {
  it("an answer that comes after the sheet closed is not shown for the next Space", async () => {
    let shared!: () => void;
    const demo = createDemoBackend();
    const backend = { ...demo, share: () => new Promise<void>((r) => (shared = r)) } as Backend;
    const sheet = (name: string | null) => (
      <ThemeProvider force="light">
        <BackendProvider backend={backend}>
          <ShareSheet space={name ? ({ id: name, name } as SpaceSummary) : null} onClose={() => {}} />
        </BackendProvider>
      </ThemeProvider>
    );
    const ui = await render(sheet("payroll"));
    await fireEvent.changeText(screen.getByLabelText("Email address"), "ada@example.test");
    // Not awaited: the press ends with the answer, which is still to come.
    void fireEvent.press(screen.getByText("Share"));
    await waitFor(() => expect(shared).toBeDefined());
    await fireEvent.press(screen.getByLabelText("Close"));
    await ui.rerender(sheet("website"));
    await act(async () => shared());
    expect(screen.queryByText(/Shared with/)).toBeNull();
    expect(screen.getByText("Share website")).toBeTruthy();
  });
});
