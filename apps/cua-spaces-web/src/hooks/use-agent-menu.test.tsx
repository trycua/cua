// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { StrictMode, type ReactNode } from "react";
import { afterEach, describe, expect, it } from "vitest";

import {
  BridgeProvider,
  DEFAULT_SETTINGS,
  UnsupportedOperationError,
  agentMenuSync,
  type AgentMenuChange,
  type AgentMenuPrefs,
  type ConnectorsInput,
  type CoreClient,
  type DataAdapter,
  type HostEvent,
  type SettingsValues,
} from "@/bridge";
import { testCore, wasmBuilt } from "@/bridge/__tests__/testCore";
import type { SettingsSnapshot } from "@/bridge/protocol";
import { sameAgentMenuPrefs, useAgentMenu } from "./use-agent-menu";

afterEach(cleanup);

const makeInput = (envs: string[] = []): ConnectorsInput => ({
  apps: [],
  keys: {
    keys: envs.map((env) => ({
      provider: "anthropic",
      env,
      last4: "4f2a",
      addedMs: 1_000,
    })),
  },
  shellKeys: [],
  auto: false,
  off: [],
  busy: [],
  failures: [],
});

/** Reconstructs `{ shown, hidden, seen }` key order, matching `toSettingsSnapshot` in `webkit.ts`. */
const reorder = (prefs: AgentMenuPrefs): AgentMenuPrefs => ({
  shown: [...prefs.shown],
  hidden: [...prefs.hidden],
  seen: [...prefs.seen],
});

/** Stub core whose `agentMenu.sync` returns keys in alphabetical `{ hidden, seen, shown }` order like WASM `serde_json`. */
function createAlphabeticalStubCore(): CoreClient {
  const methods = ["agentMenu.sync", "agentMenu.choose", "agentMenu.view"];
  const call = <T,>(method: string, args: Record<string, unknown> = {}): T => {
    const input = args.input as ConnectorsInput;
    const menu = args.menu as AgentMenuPrefs;
    if (method === "agentMenu.sync") {
      const seen = input.keys.keys.map((k) => `claude-code|${k.env}|${k.slot ?? ""}`);
      const hidden = menu.hidden.filter((app) => !seen.some((id) => id.startsWith(`${app}|`) && !menu.seen.includes(id)));
      const out: AgentMenuPrefs = { hidden, seen, shown: [...menu.shown] };
      return out as T;
    }
    if (method === "agentMenu.choose") {
      const app = args.app as string;
      const on = Boolean(args.on);
      const shown = on ? [...menu.shown.filter((a) => a !== app), app] : menu.shown.filter((a) => a !== app);
      const hidden = on ? menu.hidden.filter((a) => a !== app) : [...menu.hidden.filter((a) => a !== app), app];
      const change: AgentMenuChange = { prefs: { hidden, seen: [...menu.seen], shown }, refused: null };
      return change as T;
    }
    if (method === "agentMenu.view") {
      return null as T;
    }
    throw new Error(`unexpected core method: ${method}`);
  };
  return {
    status: "ready",
    methods,
    call,
    tryCall: <T,>(method: string, args?: Record<string, unknown>) => (methods.includes(method) ? call<T>(method, args) : undefined),
  };
}

type PersistMode = "save" | "omit" | "ignore" | "reject";

interface HostOptions {
  initial?: AgentMenuPrefs;
  persist?: PersistMode;
  emitOnSet?: boolean;
  /** Optional gate to pause the next `agentMenu` `settings.set` call until resolved. */
  holdAgentMenuSet?: Promise<void>;
}

/**
 * Minimal adapter with webkit-like key reordering on `settings.get` and `settings.set`
 * (never verbatim-echoing `agentMenu` objects like `createDemoAdapter`).
 */
function createReorderingHost(options: HostOptions = {}) {
  const { persist = "save", emitOnSet = false } = options;
  let values: SettingsValues = {
    ...DEFAULT_SETTINGS,
    ...(options.initial ? { agentMenu: reorder(options.initial) } : {}),
  };
  const listeners = new Set<(event: HostEvent) => void>();
  const agentMenuSets: AgentMenuPrefs[] = [];
  let getCount = 0;
  const holds: Promise<void>[] = options.holdAgentMenuSet ? [options.holdAgentMenuSet] : [];

  const snapshot = (): SettingsSnapshot => ({
    values: {
      ...values,
      ...(values.agentMenu ? { agentMenu: reorder(values.agentMenu) } : {}),
    },
    defaultLocation: null,
    telemetry: null,
  });

  const emit = (event: HostEvent) => {
    for (const listener of [...listeners]) listener(event);
  };

  const adapter: DataAdapter = {
    mode: "webkit",
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    async call(op, args) {
      if (op === "settings.get") {
        getCount += 1;
        return snapshot() as never;
      }
      if (op === "settings.set") {
        const { key, value } = args as { key: keyof SettingsValues; value: SettingsValues[keyof SettingsValues] };
        if (key === "agentMenu") {
          agentMenuSets.push(value as AgentMenuPrefs);
          if (agentMenuSets.length > 25) {
            throw new Error("detected runaway agentMenu settings.set loop");
          }
          const gate = holds.shift();
          if (gate) await gate;
          if (persist === "reject") {
            throw new UnsupportedOperationError("webkit", "settings.set agentMenu");
          }
          if (persist === "save") {
            values = { ...values, agentMenu: value ? reorder(value as AgentMenuPrefs) : undefined };
          } else if (persist === "omit") {
            const { agentMenu: _dropped, ...rest } = values;
            values = rest as SettingsValues;
          }
          // `persist === "ignore"` leaves `values.agentMenu` untouched.
        } else {
          values = { ...values, [key]: value } as SettingsValues;
        }
        if (emitOnSet) emit({ type: "settings.changed" });
        return snapshot() as never;
      }
      throw new UnsupportedOperationError("webkit", op);
    },
  };

  return {
    adapter,
    agentMenuSets,
    currentAgentMenu: () => (values.agentMenu ? reorder(values.agentMenu) : undefined),
    getCount: () => getCount,
    emit,
    holdNextAgentMenuSet(gate: Promise<void>) {
      holds.push(gate);
    },
    setTheme(theme: SettingsValues["theme"]) {
      values = { ...values, theme };
      emit({ type: "settings.changed" });
    },
  };
}

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

async function flush(rounds = 8) {
  for (let i = 0; i < rounds; i++) {
    await act(async () => {
      await Promise.resolve();
      await new Promise((r) => setTimeout(r, 0));
    });
  }
}

function mountMenu(adapter: DataAdapter, core: CoreClient, initialInput: ConnectorsInput, strict = false) {
  const wrapper = ({ children }: { children?: ReactNode }) => {
    const inner = (
      <BridgeProvider adapter={adapter} core={core} storeOptions={{ tickMs: 60_000 }}>
        {children}
      </BridgeProvider>
    );
    return strict ? <StrictMode>{inner}</StrictMode> : inner;
  };
  return renderHook(({ input, keysReady }) => useAgentMenu({ input, keysReady }), {
    wrapper,
    initialProps: { input: initialInput, keysReady: true },
  });
}

describe("sameAgentMenuPrefs", () => {
  it("returns true for empty and non-empty prefs regardless of key order", () => {
    const emptyA: AgentMenuPrefs = { hidden: [], seen: [], shown: [] };
    const emptyB: AgentMenuPrefs = { shown: [], hidden: [], seen: [] };
    expect(sameAgentMenuPrefs(emptyA, emptyB)).toBe(true);
    expect(sameAgentMenuPrefs(emptyA, emptyA)).toBe(true);

    const fullA: AgentMenuPrefs = { hidden: ["hermes"], seen: ["claude-code|TOKEN|"], shown: ["goose", "pi"] };
    const fullB: AgentMenuPrefs = { shown: ["goose", "pi"], hidden: ["hermes"], seen: ["claude-code|TOKEN|"] };
    expect(sameAgentMenuPrefs(fullA, fullB)).toBe(true);
  });

  it("returns false when any array length, element, or order differs", () => {
    const base: AgentMenuPrefs = { shown: ["goose", "pi"], hidden: ["hermes"], seen: ["a", "b"] };
    // Length differences.
    expect(sameAgentMenuPrefs(base, { ...base, shown: ["goose"] })).toBe(false);
    expect(sameAgentMenuPrefs(base, { ...base, hidden: [] })).toBe(false);
    expect(sameAgentMenuPrefs(base, { ...base, seen: ["a", "b", "c"] })).toBe(false);
    // Element differences.
    expect(sameAgentMenuPrefs(base, { ...base, shown: ["goose", "openclaw"] })).toBe(false);
    expect(sameAgentMenuPrefs(base, { ...base, hidden: ["codex"] })).toBe(false);
    expect(sameAgentMenuPrefs(base, { ...base, seen: ["a", "x"] })).toBe(false);
    // Order differences.
    expect(sameAgentMenuPrefs(base, { ...base, shown: ["pi", "goose"] })).toBe(false);
    expect(sameAgentMenuPrefs(base, { ...base, seen: ["b", "a"] })).toBe(false);
    expect(sameAgentMenuPrefs({ ...base, hidden: ["a", "b"] }, { ...base, hidden: ["b", "a"] })).toBe(false);
  });
});

describe("useAgentMenu sync loop regression (issue #10423)", () => {
  it("makes 0 settings.set calls when already in sync despite different key orders (empty and non-empty)", async () => {
    const core = createAlphabeticalStubCore();
    const emptySynced = agentMenuSync(core, makeInput(), { shown: [], hidden: [], seen: [] })!;
    expect(Object.keys(emptySynced)).toEqual(["hidden", "seen", "shown"]);

    // 1) Empty stored prefs with `{ shown, hidden, seen }`.
    const hostEmpty = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] } });
    mountMenu(hostEmpty.adapter, core, makeInput());
    await waitFor(() => expect(hostEmpty.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    hostEmpty.emit({ type: "settings.changed" });
    await flush();
    expect(hostEmpty.agentMenuSets).toHaveLength(0);
    cleanup();

    // 2) Missing `agentMenu` when core returns empty prefs.
    const hostMissing = createReorderingHost();
    mountMenu(hostMissing.adapter, core, makeInput());
    await waitFor(() => expect(hostMissing.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    expect(hostMissing.agentMenuSets).toHaveLength(0);
    cleanup();

    // 3) Matching non-empty `seen`, `shown`, and `hidden`.
    const hostMatching = createReorderingHost({
      initial: { shown: ["goose"], hidden: ["hermes"], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] },
    });
    mountMenu(hostMatching.adapter, core, makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]));
    await waitFor(() => expect(hostMatching.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    hostMatching.emit({ type: "settings.changed" });
    await flush();
    expect(hostMatching.agentMenuSets).toHaveLength(0);
  });

  it("makes exactly 1 settings.set call when a new account is discovered, with 0 further calls after settings.changed", async () => {
    const core = createAlphabeticalStubCore();
    const host = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] }, emitOnSet: true });
    const { result, rerender } = mountMenu(host.adapter, core, makeInput());
    await waitFor(() => expect(host.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    expect(host.agentMenuSets).toHaveLength(0);

    rerender({ input: makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]), keysReady: true });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
    expect(host.agentMenuSets[0]).toEqual({ hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"], shown: [] });
    expect(sameAgentMenuPrefs(result.current.prefs, { shown: [], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] })).toBe(true);

    await flush();
    host.emit({ type: "settings.changed" });
    await flush();
    expect(host.agentMenuSets).toHaveLength(1);
  });

  it("does not trigger redundant saves on unrelated settings changes while a save is in flight or in StrictMode", async () => {
    const core = createAlphabeticalStubCore();
    let release!: () => void;
    const hold = new Promise<void>((r) => {
      release = r;
    });
    const host = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] }, holdAgentMenuSet: hold });
    mountMenu(host.adapter, core, makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]), true);

    await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
    // An unrelated settings change reloads the old pre-save snapshot while `settings.set` is still in flight.
    host.setTheme("dark");
    await flush();
    expect(host.agentMenuSets).toHaveLength(1);

    await act(async () => {
      release();
    });
    await flush();
    host.setTheme("light");
    await flush();
    expect(host.agentMenuSets).toHaveLength(1);
  });

  it("falls back to session state after at most 1 save when the host omits agentMenu", async () => {
    const core = createAlphabeticalStubCore();
    const host = createReorderingHost({ persist: "omit", emitOnSet: true });
    const { result, rerender } = mountMenu(host.adapter, core, makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]));

    await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
    await flush();
    host.emit({ type: "settings.changed" });
    await flush();
    expect(host.agentMenuSets).toHaveLength(1);
    expect(result.current.prefs.seen).toEqual(["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"]);

    // Subsequent changes stay in session state without hitting the host again.
    rerender({ input: makeInput(["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]), keysReady: true });
    await flush();
    expect(host.agentMenuSets).toHaveLength(1);
    expect(result.current.prefs.seen).toEqual(["claude-code|CLAUDE_CODE_OAUTH_TOKEN|", "claude-code|ANTHROPIC_API_KEY|"]);

    await act(async () => {
      await result.current.choose("goose", true);
    });
    await flush();
    expect(host.agentMenuSets).toHaveLength(1);
    expect(result.current.prefs.shown).toEqual(["goose"]);
  });

  it("falls back to session state after at most 1 save when the host leaves agentMenu unchanged or rejects", async () => {
    const core = createAlphabeticalStubCore();
    for (const persist of ["ignore", "reject"] as const) {
      const host = createReorderingHost({
        initial: { shown: ["goose"], hidden: [], seen: [] },
        persist,
      });
      const { result } = mountMenu(host.adapter, core, makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]));

      await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
      await flush();
      host.emit({ type: "settings.changed" });
      await flush();
      expect(host.agentMenuSets).toHaveLength(1);
      expect(result.current.prefs).toEqual({ hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"], shown: ["goose"] });
      cleanup();
    }
  });

  it("does not clobber an in-flight choose() when settings.changed reverts the snapshot", async () => {
    const core = createAlphabeticalStubCore();
    const p1: AgentMenuPrefs = { shown: [], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] };
    const p2: AgentMenuPrefs = { shown: ["goose"], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] };
    const host = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] } });
    const { result, rerender } = mountMenu(host.adapter, core, makeInput());
    await waitFor(() => expect(host.getCount()).toBeGreaterThanOrEqual(1));
    await flush();

    const gate1 = deferred();
    host.holdNextAgentMenuSet(gate1.promise);
    rerender({ input: makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]), keysReady: true });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
    expect(sameAgentMenuPrefs(host.agentMenuSets[0]!, p1)).toBe(true);
    expect(sameAgentMenuPrefs(result.current.prefs, p1)).toBe(true);

    const gate2 = deferred();
    host.holdNextAgentMenuSet(gate2.promise);
    let choosePromise!: Promise<string | null>;
    act(() => {
      choosePromise = result.current.choose("goose", true);
    });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(2));
    expect(sameAgentMenuPrefs(host.agentMenuSets[1]!, p2)).toBe(true);

    // Reload P0 from the host while both P1 (auto-sync) and P2 (choose) are in flight.
    const getsBefore = host.getCount();
    host.setTheme("dark");
    await waitFor(() => expect(host.getCount()).toBeGreaterThan(getsBefore));
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);

    // Let the stale auto-sync finish first; it must not overwrite the pending choose().
    await act(async () => {
      gate1.resolve();
    });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);

    await act(async () => {
      gate2.resolve();
      expect(await choosePromise).toBeNull();
    });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);
    expect(sameAgentMenuPrefs(host.currentAgentMenu()!, p2)).toBe(true);
    expect(sameAgentMenuPrefs(result.current.prefs, p2)).toBe(true);

    host.emit({ type: "settings.changed" });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);
    expect(sameAgentMenuPrefs(result.current.prefs, p2)).toBe(true);
  });

  it("syncs an account discovered mid-choose() only after choose() settles on top of the chosen prefs", async () => {
    const core = createAlphabeticalStubCore();
    const p1: AgentMenuPrefs = { shown: [], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] };
    const p2: AgentMenuPrefs = { shown: ["goose"], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] };
    const p3: AgentMenuPrefs = {
      shown: ["goose"],
      hidden: [],
      seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|", "claude-code|ANTHROPIC_API_KEY|"],
    };
    const host = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] } });
    const { result, rerender } = mountMenu(host.adapter, core, makeInput());
    await waitFor(() => expect(host.getCount()).toBeGreaterThanOrEqual(1));
    await flush();

    const gate1 = deferred();
    host.holdNextAgentMenuSet(gate1.promise);
    rerender({ input: makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]), keysReady: true });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
    expect(sameAgentMenuPrefs(host.agentMenuSets[0]!, p1)).toBe(true);

    const gate2 = deferred();
    host.holdNextAgentMenuSet(gate2.promise);
    let choosePromise!: Promise<string | null>;
    act(() => {
      choosePromise = result.current.choose("goose", true);
    });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(2));
    expect(sameAgentMenuPrefs(host.agentMenuSets[1]!, p2)).toBe(true);

    // Revert snapshot to P0 and discover a second account while choose() is still in flight.
    host.setTheme("dark");
    rerender({ input: makeInput(["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]), keysReady: true });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);

    await act(async () => {
      gate1.resolve();
    });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);

    await act(async () => {
      gate2.resolve();
      expect(await choosePromise).toBeNull();
    });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(3));
    await flush();
    expect(host.agentMenuSets).toHaveLength(3);
    expect(sameAgentMenuPrefs(host.agentMenuSets[2]!, p3)).toBe(true);
    expect(sameAgentMenuPrefs(host.currentAgentMenu()!, p3)).toBe(true);
    expect(sameAgentMenuPrefs(result.current.prefs, p3)).toBe(true);

    host.emit({ type: "settings.changed" });
    await flush();
    expect(host.agentMenuSets).toHaveLength(3);
  });

  it("keeps choose() in session fallback when overlapping an in-flight auto-sync on an omitting host", async () => {
    const core = createAlphabeticalStubCore();
    const p1: AgentMenuPrefs = { shown: [], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] };
    const p2: AgentMenuPrefs = { shown: ["goose"], hidden: [], seen: ["claude-code|CLAUDE_CODE_OAUTH_TOKEN|"] };
    const host = createReorderingHost({ persist: "omit", emitOnSet: true });
    const { result, rerender } = mountMenu(host.adapter, core, makeInput());
    await waitFor(() => expect(host.getCount()).toBeGreaterThanOrEqual(1));
    await flush();

    const gate1 = deferred();
    host.holdNextAgentMenuSet(gate1.promise);
    rerender({ input: makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]), keysReady: true });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(1));
    expect(sameAgentMenuPrefs(host.agentMenuSets[0]!, p1)).toBe(true);

    const gate2 = deferred();
    host.holdNextAgentMenuSet(gate2.promise);
    let choosePromise!: Promise<string | null>;
    act(() => {
      choosePromise = result.current.choose("goose", true);
    });
    await waitFor(() => expect(host.agentMenuSets).toHaveLength(2));
    expect(sameAgentMenuPrefs(host.agentMenuSets[1]!, p2)).toBe(true);

    // Reload omitted snapshot while both saves are in flight, then settle the stale P1 save first.
    const getsBefore = host.getCount();
    host.setTheme("dark");
    await waitFor(() => expect(host.getCount()).toBeGreaterThan(getsBefore));
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);

    await act(async () => {
      gate1.resolve();
    });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);

    await act(async () => {
      gate2.resolve();
      expect(await choosePromise).toBeNull();
    });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);
    expect(host.currentAgentMenu()).toBeUndefined();
    expect(sameAgentMenuPrefs(result.current.prefs, p2)).toBe(true);

    host.emit({ type: "settings.changed" });
    await flush();
    expect(host.agentMenuSets).toHaveLength(2);
    expect(sameAgentMenuPrefs(result.current.prefs, p2)).toBe(true);
  });
});

describe.skipIf(!wasmBuilt)("useAgentMenu with real wasm core", () => {
  it("makes 0 calls when in sync and exactly 1 call when a new account appears", async () => {
    const core = await testCore();
    const empty = makeInput();
    const withAccount = makeInput(["CLAUDE_CODE_OAUTH_TOKEN"]);
    const expected = agentMenuSync(core, withAccount, { shown: [], hidden: [], seen: [] })!;
    expect(expected.seen.length).toBeGreaterThan(0);

    // Already in sync (empty).
    const hostEmpty = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] } });
    mountMenu(hostEmpty.adapter, core, empty);
    await waitFor(() => expect(hostEmpty.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    hostEmpty.emit({ type: "settings.changed" });
    await flush();
    expect(hostEmpty.agentMenuSets).toHaveLength(0);
    cleanup();

    // Already in sync (matching non-empty `seen`).
    const hostSynced = createReorderingHost({ initial: reorder(expected) });
    mountMenu(hostSynced.adapter, core, withAccount);
    await waitFor(() => expect(hostSynced.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    hostSynced.emit({ type: "settings.changed" });
    await flush();
    expect(hostSynced.agentMenuSets).toHaveLength(0);
    cleanup();

    // New account discovered -> exactly 1 save, 0 further calls after settings.changed.
    const hostDiscover = createReorderingHost({ initial: { shown: [], hidden: [], seen: [] }, emitOnSet: true });
    const { result, rerender } = mountMenu(hostDiscover.adapter, core, empty);
    await waitFor(() => expect(hostDiscover.getCount()).toBeGreaterThanOrEqual(1));
    await flush();
    expect(hostDiscover.agentMenuSets).toHaveLength(0);

    rerender({ input: withAccount, keysReady: true });
    await waitFor(() => expect(hostDiscover.agentMenuSets).toHaveLength(1));
    expect(sameAgentMenuPrefs(hostDiscover.agentMenuSets[0]!, expected)).toBe(true);
    expect(sameAgentMenuPrefs(result.current.prefs, expected)).toBe(true);

    await flush();
    hostDiscover.emit({ type: "settings.changed" });
    await flush();
    expect(hostDiscover.agentMenuSets).toHaveLength(1);
  });
});
