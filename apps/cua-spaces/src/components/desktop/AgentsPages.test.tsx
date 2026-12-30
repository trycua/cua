// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { createAgentsBridgeOver } from "../../native/persistent";
import {
  AgentsPage,
  DRIVE_SYNC_POLL_MS,
  DrivePage,
  NOTIFICATIONS_SEEN_KEY,
  NotificationsPage,
  useAgentNotifications,
} from "./AgentsPages";
import { renderHook } from "@testing-library/react";

const NOW = 1_790_000_000_000;

const MOUNTED = {
  enabled: true,
  state: "mounted",
  method: "fskit",
  path: "/Volumes/Cua Volume",
  volume_name: "Cua Volume",
};
const CONFLICT_COPY = "public/plan (conflict from maya-linux 2026-09-29 14.02.11).md";

function syncStatus(over: Record<string, unknown> = {}) {
  return {
    device_id: "d1",
    device_name: "maya-mbp",
    feed: "live",
    poll_interval_ms: 500,
    last_poll_ms: NOW - 3_000,
    last_remote_change_ms: NOW - 60_000,
    pending_uploads: 2,
    pending_bytes: 2048,
    conflicts: [
      {
        path: "public/plan.md",
        conflict_path: CONFLICT_COPY,
        winner_device: "d1",
        loser_device: "d2",
        winner_version: "v2",
        loser_version: "v1",
        ts_ms: NOW - 120_000,
      },
    ],
    devices: [
      { id: "d1", name: "maya-mbp", this_device: true, last_seen_ms: NOW, last_change_ms: NOW, changes: 0 },
      { id: "d2", name: "maya-linux", this_device: false, last_seen_ms: NOW - 300_000, last_change_ms: 0, changes: 4 },
    ],
    last_error: null,
    ...over,
  };
}

/** An in-memory daemon: the tools the pages call, and what they were asked. */
function fakeDaemon(drive: { mount?: unknown; sync?: () => unknown; mountResult?: () => unknown } = {}) {
  const calls: string[] = [];
  const revealed: string[] = [];
  let paused = false;
  const routines = [{ id: "R1", botID: "ada", title: "Morning", label: "Every day at 8:00 AM", isEnabled: true }];
  let grants: { agent: string; machine: string; revoked: boolean }[] = [];
  let requests = [{ id: "q1", principal: "agent:ada", prefix: "agents/bob/", mode: "r", reason: "cite" }];
  const feed = [
    {
      id: "n1",
      at_ms: NOW - 60_000,
      agent: "ada",
      kind: "turn_ended",
      title: "ada",
      body: "Your research is ready.",
      read: false,
    },
  ];
  const call = async (tool: string, args: Record<string, unknown> = {}) => {
    calls.push(`${tool} ${JSON.stringify(args)}`);
    switch (tool) {
      case "persistent_agent_list":
        return {
          agents: [
            {
              name: "ada",
              harness: "hermes",
              space: "local:dev",
              paused,
              run_id: paused ? null : "run-1",
              saved_ms: NOW - 120_000,
            },
          ],
        };
      case "agent_pause":
        paused = true;
        return {};
      case "agent_resume":
        paused = false;
        return {};
      case "volume_ls":
        return args.path === "agents/ada/"
          ? { entries: [{ path: "agents/ada/hermes/", name: "hermes", folder: true }] }
          : args.path === "agents/ada/hermes/"
            ? { entries: [{ path: "agents/ada/hermes/MEMORY.md", name: "MEMORY.md", folder: false, size: 19 }] }
            : {
                entries: [
                  { path: "agents/", name: "agents", folder: true },
                  { path: "public/", name: "public", folder: true },
                ],
              };
      case "volume_read":
        return { content: "The user likes tea.", encoding: "utf8" };
      case "volume_history":
        return {
          versions: [
            { version: "v2", modified_ms: NOW, latest: true },
            { version: "v1", modified_ms: NOW - 3_600_000 },
          ],
        };
      case "routine_list":
        return { routines };
      case "routine_add":
        routines.push({
          id: "R2",
          botID: "ada",
          title: String(args.title),
          label: "Every 30 minutes",
          isEnabled: true,
        });
        return routines[1];
      case "computer_access_list":
        return { grants, audit: [] };
      case "computer_access_grant":
        grants = [{ agent: String(args.agent), machine: String(args.machine), revoked: false }];
        return grants[0];
      case "volume_requests":
        return { requests };
      case "volume_grants":
        return { grants: [] };
      case "volume_approve":
        requests = [];
        return {};
      case "notifications_list":
        return { notifications: feed };
      case "notifications_ack":
        feed.forEach((n) => (n.read = true));
        return { marked: 1 };
      case "volume_mount_status":
        if (drive.mount === undefined) throw new Error("unknown tool volume_mount_status");
        return drive.mount;
      case "volume_sync_status":
        if (!drive.sync) throw new Error("unknown tool volume_sync_status");
        return drive.sync();
      case "volume_sync_resolve":
        return null;
      case "volume_mount":
        if (!drive.mountResult) throw new Error("unknown tool volume_mount");
        return drive.mountResult();
      default:
        throw new Error(`unknown tool ${tool}`);
    }
  };
  const reveal = async (path: string) => {
    revealed.push(path);
  };
  return { calls, revealed, bridge: createAgentsBridgeOver(call, reveal, async () => "/Users/maya") };
}

describe("AgentsPage", () => {
  it("pauses, opens memory, adds a routine and allows this machine", async () => {
    const { calls, bridge } = fakeDaemon();
    render(<AgentsPage bridge={bridge} thisMachine="relay:0123" now={() => NOW} />);
    expect(await screen.findByText("Hermes in local:dev, Running")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Pause" }));
    await waitFor(() => expect(screen.getByText("Hermes in local:dev, Paused")).toBeTruthy());
    expect(calls).toContain('agent_pause {"name":"ada"}');

    fireEvent.click(screen.getByRole("button", { name: "ada" }));
    fireEvent.click(await screen.findByRole("button", { name: "hermes/MEMORY.md" }));
    expect(await screen.findByText("The user likes tea.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Restore" })).toBeTruthy();

    fireEvent.click(screen.getByRole("tab", { name: "Routines" }));
    expect(screen.getByText("Morning")).toBeTruthy();
    fireEvent.change(screen.getByLabelText("Title"), { target: { value: "Inbox sweep" } });
    fireEvent.change(screen.getByLabelText("Prompt"), { target: { value: "Triage" } });
    fireEvent.click(screen.getByRole("button", { name: "Add routine" }));
    await waitFor(() => expect(screen.getByText("Inbox sweep")).toBeTruthy());
    expect(calls.some((c) => c.startsWith("routine_add") && c.includes('"daily_at":"08:00"'))).toBe(true);

    fireEvent.click(screen.getByRole("tab", { name: "Access to this machine" }));
    fireEvent.click(screen.getByRole("button", { name: "Allow on this machine" }));
    await waitFor(() => expect(screen.getByText("This computer")).toBeTruthy());
    expect(calls).toContain('computer_access_grant {"agent":"ada","machine":"relay:0123"}');
  });
});

/** Two agents whose homes and routines answer when the test says so. */
function twoAgents() {
  const waiting = new Map<string, { answer: () => void; fail: (why: string) => void }>();
  const calls: string[] = [];
  const agent = (name: string) => ({ name, harness: "hermes", space: `local:${name}`, saved_ms: NOW });
  const call = async (tool: string, args: Record<string, unknown> = {}) => {
    const who = String(args.agent ?? args.name ?? "");
    calls.push(`${tool} ${String(args.id ?? args.path ?? who)}`);
    switch (tool) {
      case "persistent_agent_list":
        return { agents: [agent("ada"), agent("bob")] };
      case "volume_ls":
        return { entries: [{ path: `${args.path}notes.md`, name: "notes.md", folder: false, size: 1 }] };
      case "routine_list":
        await new Promise<void>((resolve, reject) =>
          waiting.set(who, { answer: resolve, fail: (why) => reject(new Error(why)) }),
        );
        return { routines: [{ id: `R-${who}`, title: `${who}'s routine`, label: "Daily", isEnabled: true }] };
      case "agent_pause":
        await new Promise<void>((resolve, reject) =>
          waiting.set("pause", { answer: resolve, fail: (why) => reject(new Error(why)) }),
        );
        return {};
      case "computer_access_list":
        return { grants: [], audit: [] };
      default:
        return {};
    }
  };
  const settle = async (who: string, how: "answer" | "fail" = "answer") => {
    await waitFor(() => expect(waiting.has(who)).toBe(true));
    const w = waiting.get(who)!;
    waiting.delete(who);
    await act(async () => (how === "answer" ? w.answer() : w.fail(`${who} failed`)));
  };
  return { calls, settle, waiting, bridge: createAgentsBridgeOver(call) };
}

describe("AgentsPage, switching agents", () => {
  const open = async (bridge: ReturnType<typeof twoAgents>["bridge"]) => {
    render(<AgentsPage bridge={bridge} thisMachine={null} now={() => NOW} />);
    await screen.findByRole("button", { name: "ada" });
  };
  const pick = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

  it.each(["answer", "fail"] as const)("lands on the last one picked when the first load ends (%s)", async (how) => {
    const { bridge, calls, settle } = twoAgents();
    await open(bridge);
    pick("ada");
    pick("bob");
    fireEvent.click(screen.getByRole("tab", { name: "Routines" }));
    expect(screen.getByRole("heading", { name: "bob" })).toBeInTheDocument();
    await settle("ada", how);
    // Ada's answer never shows under Bob's name, nor does an empty claim.
    expect(screen.queryByText("ada's routine")).toBeNull();
    expect(screen.queryByText("No routines.")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    await settle("bob");
    expect(await screen.findByText("bob's routine")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    await waitFor(() => expect(calls).toContain("routine_remove R-bob"));
    expect(calls).not.toContain("routine_remove R-ada");
  });

  it("hides the loaded agent's data as soon as another is picked", async () => {
    const { bridge, settle } = twoAgents();
    await open(bridge);
    pick("ada");
    await settle("ada");
    expect(await screen.findByRole("button", { name: "notes.md" })).toBeInTheDocument();
    pick("bob");
    expect(screen.queryByRole("button", { name: "notes.md" })).toBeNull();
    fireEvent.click(screen.getByRole("tab", { name: "Routines" }));
    expect(screen.queryByText("ada's routine")).toBeNull();
    expect(screen.queryByRole("button", { name: "Remove" })).toBeNull();
    await settle("bob");
    expect(await screen.findByText("bob's routine")).toBeInTheDocument();
  });

  it.each(["answer", "fail"] as const)("loads an agent picked while a change runs (%s)", async (how) => {
    const { bridge, settle } = twoAgents();
    await open(bridge);
    fireEvent.click(screen.getAllByRole("button", { name: "Pause" })[0]!);
    pick("bob");
    await settle("pause", how);
    await settle("bob");
    expect(await screen.findByRole("button", { name: "notes.md" })).toBeInTheDocument();
    if (how === "fail") expect(await screen.findByRole("alert")).toHaveTextContent("pause failed");
  });

  it("loads once when the first agent is picked again", async () => {
    const { bridge, calls, settle } = twoAgents();
    await open(bridge);
    pick("ada");
    pick("bob");
    pick("ada");
    await settle("ada");
    expect(await screen.findByRole("button", { name: "notes.md" })).toBeInTheDocument();
    expect(calls.filter((c) => c.startsWith("routine_list"))).toEqual(["routine_list ada"]);
  });
});

describe("DrivePage", () => {
  it("shows status, not files, and approves a request", async () => {
    const { calls, bridge } = fakeDaemon();
    render(<DrivePage bridge={bridge} />);
    expect(await screen.findByText("agent:ada asks to read agents/bob/")).toBeTruthy();
    // Finder is the file browser: no path bar, no listing, no volume_ls.
    expect(screen.queryByRole("navigation", { name: "Path" })).toBeNull();
    expect(screen.queryByRole("button", { name: "agents" })).toBeNull();
    expect(calls.some((c) => c.startsWith("volume_ls"))).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    await waitFor(() => expect(screen.queryByText("agent:ada asks to read agents/bob/")).toBeNull());
    expect(calls).toContain('volume_approve {"request_id":"q1"}');
  });
});

describe("DrivePage sync", () => {
  it("opens the mount in Finder, lists devices, and opens or resolves a conflict", async () => {
    let conflicts = true;
    const { calls, revealed, bridge } = fakeDaemon({
      mount: MOUNTED,
      sync: () => syncStatus(conflicts ? {} : { conflicts: [] }),
    });
    render(<DrivePage bridge={bridge} now={() => NOW} />);
    const open = await screen.findByRole("button", { name: "Open in Finder" });
    expect(screen.getByText("In Finder at /Volumes/Cua Volume")).toBeTruthy();
    fireEvent.click(open);
    await waitFor(() => expect(revealed).toEqual(["/Volumes/Cua Volume"]));
    expect(calls.some((c) => c.startsWith("volume_mount "))).toBe(false);

    const devices = screen.getByRole("region", { name: "Devices" });
    expect(within(devices).getByText("maya-mbp (this device)")).toBeTruthy();
    expect(within(devices).getByText("2 pending, synced just now")).toBeTruthy();
    expect(within(devices).getByText("maya-linux")).toBeTruthy();
    expect(within(devices).getByText("Seen 5m ago")).toBeTruthy();

    const conflictsGroup = screen.getByRole("region", { name: "Conflicts" });
    expect(within(conflictsGroup).getByText("public/plan.md")).toBeTruthy();
    expect(within(conflictsGroup).getByText("From maya-linux, 2m ago")).toBeTruthy();
    fireEvent.click(within(conflictsGroup).getByRole("button", { name: "Open" }));
    await waitFor(() => expect(revealed).toEqual(["/Volumes/Cua Volume", `/Volumes/Cua Volume/${CONFLICT_COPY}`]));
    conflicts = false;
    fireEvent.click(within(conflictsGroup).getByRole("button", { name: "Resolve" }));
    await waitFor(() => expect(screen.queryByRole("region", { name: "Conflicts" })).toBeNull());
    expect(calls).toContain('volume_sync_resolve {"path":"public/plan.md"}');
  });

  it("leaves the mount and sync parts out when the daemon cannot answer them", async () => {
    const { calls, bridge } = fakeDaemon();
    render(<DrivePage bridge={bridge} now={() => NOW} />);
    expect(await screen.findByText("agent:ada asks to read agents/bob/")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Open in Finder" })).toBeNull();
    expect(screen.queryByRole("region", { name: "Devices" })).toBeNull();
    expect(screen.queryByRole("region", { name: "Conflicts" })).toBeNull();
    expect(calls.some((c) => c.startsWith("volume_mount_status"))).toBe(true);
    expect(calls.some((c) => c.startsWith("volume_sync_status"))).toBe(true);
  });

  it("shows a feed error as an error and one device on this Mac as a note", async () => {
    const { bridge, calls } = fakeDaemon({
      mount: { ...MOUNTED, state: "off", path: null },
      sync: () => syncStatus({ feed: "error", last_error: "bucket unreachable", conflicts: [] }),
    });
    const { unmount } = render(<DrivePage bridge={bridge} now={() => NOW} />);
    expect(await screen.findByRole("alert")).toHaveTextContent("bucket unreachable");
    unmount();
    expect(calls.filter((c) => c.startsWith("volume_sync_status")).length).toBeGreaterThan(0);

    const off = fakeDaemon({ mount: MOUNTED, sync: () => syncStatus({ feed: "off", conflicts: [] }) });
    render(<DrivePage bridge={off.bridge} now={() => NOW} />);
    const note = await screen.findByText("Syncing across devices needs S3-compatible storage.");
    expect(note.className).toBe("st-note");
    expect(screen.getByText("Not syncing")).toBeTruthy();
  });

  it("Open in Finder mounts first when the volume is not mounted, then reveals it", async () => {
    const home = { ...MOUNTED, path: "/Users/maya/Cua Volume" };
    let mounted = false;
    const { calls, revealed, bridge } = fakeDaemon({
      mount: { ...MOUNTED, state: "off", path: null },
      sync: () => syncStatus({ conflicts: [] }),
      mountResult: () => {
        mounted = true;
        return home;
      },
    });
    render(<DrivePage bridge={bridge} now={() => NOW} />);
    expect(await screen.findByText("Not mounted")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Open in Finder" }));
    await waitFor(() => expect(revealed).toEqual(["/Users/maya/Cua Volume"]));
    expect(mounted).toBe(true);
    expect(calls).toContain("volume_mount {}");
  });

  it("says why when mounting does not finish, and has no Open where it cannot mount", async () => {
    const { revealed, bridge } = fakeDaemon({
      mount: { ...MOUNTED, state: "off", path: null },
      mountResult: () => ({
        ...MOUNTED,
        state: "needs_approval",
        path: null,
        detail: "Turn on Cua Volume in File System Extensions.",
      }),
    });
    const { unmount } = render(<DrivePage bridge={bridge} now={() => NOW} />);
    fireEvent.click(await screen.findByRole("button", { name: "Open in Finder" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Turn on Cua Volume in File System Extensions.");
    expect(revealed).toEqual([]);
    unmount();

    const none = fakeDaemon({ mount: { enabled: false, state: "unsupported", method: "none", path: null } });
    render(<DrivePage bridge={none.bridge} now={() => NOW} />);
    expect(await screen.findByText("agent:ada asks to read agents/bob/")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Open in Finder" })).toBeNull();
  });

  it("reads the sync status again every 5 s while shown", async () => {
    vi.useFakeTimers();
    try {
      const { calls, bridge } = fakeDaemon({ mount: MOUNTED, sync: () => syncStatus() });
      const { unmount } = render(<DrivePage bridge={bridge} now={() => NOW} />);
      await vi.advanceTimersByTimeAsync(0);
      const reads = () => calls.filter((c) => c.startsWith("volume_sync_status")).length;
      expect(reads()).toBe(1);
      expect(DRIVE_SYNC_POLL_MS).toBe(5000);
      await vi.advanceTimersByTimeAsync(DRIVE_SYNC_POLL_MS);
      expect(reads()).toBe(2);
      unmount();
      await vi.advanceTimersByTimeAsync(DRIVE_SYNC_POLL_MS * 2);
      expect(reads()).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("notifications", () => {
  it("marks the backlog seen on first poll and posts a new entry once", async () => {
    const { bridge } = fakeDaemon();
    window.localStorage.setItem(NOTIFICATIONS_SEEN_KEY, "0");
    const post = vi.fn();
    const { result } = renderHook(() => useAgentNotifications(bridge, post, 60_000));
    await waitFor(() => expect(result.current.length).toBe(1));
    expect(post).not.toHaveBeenCalled();
    expect(Number(window.localStorage.getItem(NOTIFICATIONS_SEEN_KEY))).toBe(NOW - 60_000);
    render(<NotificationsPage feed={result.current} bridge={bridge} now={() => NOW} />);
    expect(screen.getByText("ada: Your research is ready.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Mark all read" })).toBeTruthy();
  });

  const row = (id: string, atMs: number) => ({ id, atMs, agent: "ada", kind: "turn_ended", title: id, body: "" });
  const bridgeOver = (notifications: () => Promise<unknown>) =>
    ({ ...fakeDaemon().bridge, notifications }) as ReturnType<typeof fakeDaemon>["bridge"];

  it("posts an entry once though its post outlasts the next poll (the permission prompt)", async () => {
    vi.useFakeTimers();
    try {
      window.localStorage.setItem(NOTIFICATIONS_SEEN_KEY, String(NOW - 60_000));
      const post = vi.fn(() => new Promise<void>(() => {}));
      const bridge = bridgeOver(async () => [row("n2", NOW)]);
      const { unmount } = renderHook(() => useAgentNotifications(bridge, post, 5_000));
      await act(() => vi.advanceTimersByTimeAsync(11_000));
      expect(post).toHaveBeenCalledTimes(1);
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("posts the other entries when one cannot be posted", async () => {
    window.localStorage.setItem(NOTIFICATIONS_SEEN_KEY, String(NOW - 60_000));
    const post = vi.fn(async () => {});
    post.mockRejectedValueOnce(new Error("not posted"));
    const bridge = bridgeOver(async () => [row("n1", NOW - 2), row("n2", NOW - 1), row("n3", NOW)]);
    const { unmount } = renderHook(() => useAgentNotifications(bridge, post, 60_000));
    await waitFor(() => expect(post).toHaveBeenCalledTimes(3));
    unmount();
  });

  it("keeps the newer feed when an older poll answers last", async () => {
    vi.useFakeTimers();
    try {
      const polls: ((rows: unknown) => void)[] = [];
      const bridge = bridgeOver(() => new Promise((resolve) => polls.push(resolve)));
      const post = vi.fn();
      const { result, unmount } = renderHook(() => useAgentNotifications(bridge, post, 5_000));
      await act(() => vi.advanceTimersByTimeAsync(5_000));
      expect(polls).toHaveLength(2);
      await act(async () => polls[1]!([]));
      await act(async () => polls[0]!([row("n1", NOW)]));
      expect(result.current).toEqual([]);
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });
});
