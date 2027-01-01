// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Changing one part of the account's default Space keeps the rest. The relay
// replaces the whole setting, so a change made while it could not be read, or
// next to another one, must not erase the order or turn "If it's offline" on.

import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { resetAccountStorage, setStorageAccount } from "../../lib/account-storage";
import type { DataAdapter } from "../adapter";
import { createDemoAdapter } from "../adapters/demo";
import { unavailableCore } from "../core";
import { DefaultSpaceGroup } from "@/components/settings/default-space-group";
import { BridgeProvider, useSpacesDefault, type SpacesSettings, type SpacesSettingsInput } from "../index";

const SAVED: SpacesSettings = { defaultSpace: "relay:studio", fallback: ["relay:mini", "relay:box"], fallbackOn: false, updatedAt: 1 };

/** An account's setting on the relay, and a host that reads it (`read`, unless the test says otherwise) and replaces it whole. */
function relay(start: SpacesSettings | null = SAVED) {
  const r = {
    stored: start,
    writes: [] as SpacesSettingsInput[],
    read: async (): Promise<SpacesSettings | null> => r.stored,
    write: async (next: SpacesSettingsInput): Promise<SpacesSettings | null> => (r.stored = { ...next, updatedAt: 2 }),
  };
  const demo = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  const adapter = Object.assign(Object.create(demo) as DataAdapter, {
    subscribe: () => () => {},
    call: (async (op: string, args: never) => {
      if (op === "spaces.settings") return r.read();
      if (op === "spaces.resolveDefault") return null;
      if (op === "spaces.setSettings") {
        r.writes.push(args);
        return r.write(args);
      }
      return demo.call(op as never, args);
    }) as DataAdapter["call"],
  });
  return { r, adapter };
}

const flush = async () => {
  for (let i = 0; i < 60; i++) await Promise.resolve();
};

async function open(adapter: DataAdapter) {
  const wrapper = ({ children }: { children?: ReactNode }) => (
    <BridgeProvider adapter={adapter} core={unavailableCore("test: no core")} storeOptions={{ tickMs: 60_000 }}>
      {children}
    </BridgeProvider>
  );
  const { result } = renderHook(() => useSpacesDefault(), { wrapper });
  await act(flush);
  return result;
}

const offline = () => Promise.reject(new Error("offline"));

beforeEach(() => {
  localStorage.clear();
  resetAccountStorage();
});
afterEach(() => {
  cleanup();
  resetAccountStorage();
});

describe("changing the default Space", () => {
  it("keeps the order and the switch when the setting could not be read before", async () => {
    const { r, adapter } = relay();
    const read = r.read;
    r.read = offline;
    const hook = await open(adapter);
    expect(hook.current.settings).toBeNull();
    r.read = read;
    await act(() => hook.current.makeDefault("relay:mini"));
    expect(r.writes).toEqual([{ defaultSpace: "relay:mini", fallback: ["relay:box"], fallbackOn: false }]);
    expect(hook.current.settings).toMatchObject({ defaultSpace: "relay:mini", fallbackOn: false });
  });

  it("writes nothing and says why while the setting still can't be read", async () => {
    const { r, adapter } = relay();
    r.read = offline;
    const hook = await open(adapter);
    await act(() => expect(hook.current.makeDefault("relay:mini")).rejects.toThrow("offline"));
    expect(r.writes).toEqual([]);
    expect(r.stored).toEqual(SAVED);
  });

  it("keeps both of two quick changes", async () => {
    const { r, adapter } = relay();
    const hook = await open(adapter);
    await act(() => Promise.all([hook.current.save({ fallbackOn: true }), hook.current.save({ fallback: ["relay:box", "relay:mini"] })]));
    expect(r.stored).toMatchObject({ defaultSpace: "relay:studio", fallback: ["relay:box", "relay:mini"], fallbackOn: true });
    expect(hook.current.settings).toEqual(r.stored);
  });

  it("keeps what another computer changed since it was read", async () => {
    const { r, adapter } = relay({ ...SAVED, fallbackOn: true });
    const hook = await open(adapter);
    r.stored = SAVED;
    await act(() => hook.current.makeDefault("relay:box"));
    expect(r.stored).toMatchObject({ defaultSpace: "relay:box", fallback: ["relay:mini"], fallbackOn: false });
  });

  it("goes on after a change the relay refused", async () => {
    const { r, adapter } = relay();
    const hook = await open(adapter);
    const write = r.write;
    r.write = () => Promise.reject(new Error("refused"));
    await act(() => expect(hook.current.save({ fallbackOn: true })).rejects.toThrow("refused"));
    expect(hook.current.settings).toEqual(SAVED);
    r.write = write;
    await act(() => hook.current.makeDefault("relay:box"));
    expect(r.stored).toMatchObject({ defaultSpace: "relay:box", fallbackOn: false });
  });

  it("says so when nobody is signed in, and clears a default when asked", async () => {
    const out = relay(null);
    const signedOut = await open(out.adapter);
    await act(() => expect(signedOut.current.makeDefault("relay:mini")).rejects.toThrow("isn't signed in"));
    expect(out.r.writes).toEqual([]);

    const { r, adapter } = relay();
    const hook = await open(adapter);
    await act(() => hook.current.save({ defaultSpace: null }));
    expect(r.writes).toEqual([{ defaultSpace: null, fallback: SAVED.fallback, fallbackOn: false }]);
  });

  it("never writes one account's change into the next one's setting", async () => {
    setStorageAccount("ada");
    const { r, adapter } = relay();
    const hook = await open(adapter);
    let answer!: (s: SpacesSettings) => void;
    r.read = () => new Promise((resolve) => (answer = resolve));
    await act(async () => {
      const change = hook.current.makeDefault("relay:mini");
      await flush();
      const asked = answer;
      setStorageAccount("bob");
      asked(SAVED);
      await change;
    });
    expect(r.writes).toEqual([]);
  });
});

describe("Settings, General: Default Space", () => {
  it("If it's offline changes only the switch, when the setting could not be read before", async () => {
    const { r, adapter } = relay({ ...SAVED, fallbackOn: true });
    const read = r.read;
    r.read = offline;
    render(
      <BridgeProvider adapter={adapter} core={unavailableCore("test: no core")} storeOptions={{ tickMs: 60_000 }}>
        <DefaultSpaceGroup />
      </BridgeProvider>,
    );
    const toggle = await screen.findByRole("switch");
    r.read = read;
    fireEvent.click(toggle);
    await waitFor(() => expect(r.writes).toEqual([{ defaultSpace: SAVED.defaultSpace, fallback: SAVED.fallback, fallbackOn: false }]));
  });
});
