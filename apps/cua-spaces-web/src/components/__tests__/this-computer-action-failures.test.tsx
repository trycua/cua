// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// A change to this computer that did not happen is never reported as done:
// Remove says it failed, "Stop sharing and sign out" stays signed in, and a
// second change while one runs is refused.

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { DataAdapter } from "@/bridge/adapter";
import type { MachinesViewMachine } from "@/bridge/contracts/host";

const seen = vi.hoisted(() => ({ toasts: [] as { title: string; type?: string; description?: string }[], signOut: vi.fn(async () => {}) }));

/** This computer, sharing, as the core draws it. */
const mac = {
  id: "this-mac",
  name: "Studio",
  current: true,
  online: true,
  os: "macos",
  status: "Online",
  toggles: [],
  spaces: [],
  details: [],
  issues: [],
  remove: {
    label: "Remove from account",
    enabled: true,
    host: true,
    confirm: { title: "Remove Studio?", message: "", confirmLabel: "Remove", cancelLabel: "Cancel" },
  },
} as unknown as MachinesViewMachine;

vi.mock("@/components/ui/toast", () => ({
  toast: (title: string, o: { type?: string; description?: string } = {}) => void seen.toasts.push({ title, type: o.type, description: o.description }),
}));
vi.mock("@tanstack/react-router", async (original) => ({
  ...(await original<typeof import("@tanstack/react-router")>()),
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
  useNavigate: () => async () => {},
}));
vi.mock("@/bridge", async (original) => {
  const real = await original<typeof import("@/bridge")>();
  return {
    ...real,
    useMachines: () => ({ ...real.useMachines(), view: { machines: [mac] } }),
    useSession: () => ({ ...real.useSession(), signOut: seen.signOut }),
  };
});
vi.mock("@/components/spaces/use-spaces-tree", () => ({
  useSpacesTreeData: () => ({
    tree: { roots: [{ kind: "computer", opens: "this-mac", name: "Studio", current: true, online: true, machine: { id: "this-mac" } }] },
  }),
}));

import { BridgeProvider } from "@/bridge";
import { createDemoAdapter } from "@/bridge/adapters/demo";
import { unavailableCore } from "@/bridge/core";
import { ThisMachineStore } from "@/bridge/this-machine";
import { useComputerActions } from "@/components/computers/computer-actions";
import { ComputerPage } from "@/components/computers/computer-page";

afterEach(() => {
  cleanup();
  seen.toasts.length = 0;
  seen.signOut.mockClear();
});

const REFUSED = "the host service did not answer";
const core = unavailableCore("test: no core");

/** The demo host, whose actions on this computer answer as `action` does. */
function host(action: () => Promise<unknown>) {
  const base = createDemoAdapter({ latencyMs: 0, signedIn: true, onboarded: true });
  const calls: string[] = [];
  const adapter = Object.assign(Object.create(base) as DataAdapter, {
    call: ((op: string, args: Record<string, unknown>) => {
      if (op === "host.action" || op === "host.limits") {
        calls.push(op === "host.action" ? String(args.action) : op);
        return action();
      }
      return (base.call as (o: string, a: unknown) => Promise<unknown>).call(base, op, args);
    }) as DataAdapter["call"],
  });
  return { adapter, calls };
}
const fails = () => host(() => Promise.reject(new Error(REFUSED)));
const works = () => host(() => Promise.resolve(null));

async function mount(ui: React.ReactNode, adapter: DataAdapter) {
  render(
    <BridgeProvider adapter={adapter} core={core}>
      {ui}
    </BridgeProvider>,
  );
  await act(() => new Promise((r) => setTimeout(r, 10)));
}

describe("Remove from account, on this computer", () => {
  const remove = async (adapter: DataAdapter) => {
    await mount(<ComputerPage id="this-mac" />, adapter);
    fireEvent.click(document.querySelector('[data-machine-remove="this-mac"]')!);
    fireEvent.click(await screen.findByRole("button", { name: "Remove" }));
    await waitFor(() => expect(seen.toasts).not.toEqual([]));
  };

  it("says it failed, and why, when the host could not remove it", async () => {
    const { adapter, calls } = fails();
    await remove(adapter);
    expect(calls).toEqual(["remove"]);
    expect(seen.toasts).toEqual([{ title: "Couldn't remove Studio", type: "error", description: REFUSED }]);
  });

  it("says Removed once the host removed it", async () => {
    await remove(works().adapter);
    expect(seen.toasts).toEqual([{ title: "Removed Studio", type: "success", description: undefined }]);
  });
});

describe("Stop sharing and sign out", () => {
  function Actions() {
    const actions = useComputerActions("this-mac");
    return (
      <>
        <button type="button" onClick={actions?.remove.onClick}>
          ask
        </button>
        {actions?.dialogs}
      </>
    );
  }
  const stopAndSignOut = async (adapter: DataAdapter) => {
    await mount(<Actions />, adapter);
    fireEvent.click(screen.getByText("ask"));
    fireEvent.click(await screen.findByRole("button", { name: "Stop sharing and sign out" }));
  };

  it("stays signed in, and says so, when sharing could not be stopped", async () => {
    const { adapter, calls } = fails();
    await stopAndSignOut(adapter);
    await waitFor(() => expect(seen.toasts).toEqual([{ title: "Couldn't stop sharing Studio", type: "error", description: REFUSED }]));
    expect(calls).toEqual(["stop-sharing"]);
    expect(seen.signOut).not.toHaveBeenCalled();
  });

  it("signs out once sharing stopped", async () => {
    await stopAndSignOut(works().adapter);
    await waitFor(() => expect(seen.signOut).toHaveBeenCalledTimes(1));
    expect(seen.toasts).toEqual([]);
  });
});

describe("the store behind them", () => {
  it("rejects with the failure, keeps it for Retry, and reads the machines again", async () => {
    const changed = vi.fn(async () => {});
    const { adapter, calls } = fails();
    const store = new ThisMachineStore(adapter, core, changed);
    await expect(store.run("remove")).rejects.toThrow(REFUSED);
    expect(store.get()).toMatchObject({ busy: false, error: { message: REFUSED } });
    expect(changed).toHaveBeenCalledTimes(1);
    // Retry shows its failure in place: nobody else waits for it.
    await store.retry();
    expect(calls).toEqual(["remove", "remove"]);
    expect(store.get().error?.message).toBe(REFUSED);
  });

  it("refuses another change while one runs, without asking the host", async () => {
    let finish = (_: unknown) => {};
    const { adapter, calls } = host(() => new Promise((resolve) => (finish = resolve)));
    const store = new ThisMachineStore(adapter, core, async () => {});
    const first = store.run("share-desktop");
    await expect(store.run("remove")).rejects.toThrow(/still running/);
    await expect(store.setLimits({ maxSpaces: 1 })).rejects.toThrow(/still running/);
    expect(calls).toEqual(["share-desktop"]);
    finish(null);
    await first;
    expect(store.get()).toMatchObject({ busy: false, error: null });
  });
});
