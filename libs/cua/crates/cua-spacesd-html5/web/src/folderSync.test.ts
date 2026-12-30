// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// @vitest-environment node
// (jsdom blobs have no `arrayBuffer`)

import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { Code, ConnectError } from "@connectrpc/connect";

import type { Api } from "./api";
import { conflictName, emptyBase, FolderShare, ignored, loadBase, LocalSide, plan, RemoteSide, storeBase, type Base, type Snapshot } from "./folderSync";
import { FileType } from "./gen/cua/env/v1/filesystem_pb";
import { startShare } from "./share";

const snap = (files: Record<string, [number, number]>, dirs: string[] = []): Snapshot => ({
  files: new Map(Object.entries(files).map(([p, [size, mtime]]) => [p, { size, mtime }])),
  dirs: new Set(dirs),
});
const base = (files: Record<string, [[number, number], [number, number]]>, dirs: string[] = []): Base => ({
  files: new Map(
    Object.entries(files).map(([p, [l, r]]) => [p, { local: { size: l[0], mtime: l[1] }, remote: { size: r[0], mtime: r[1] } }]),
  ),
  dirs: new Set(dirs),
});
const kinds = (actions: ReturnType<typeof plan>) => actions.map((a) => `${a.kind} ${a.path}`);

describe("folder sync planner", () => {
  it("copies new files both ways on the first pass", () => {
    const actions = plan(snap({ "a.txt": [1, 10] }, ["docs"]), snap({ "b.txt": [2, 20] }), emptyBase());
    expect(kinds(actions)).toEqual(["push a.txt", "pull b.txt", "mkdir-remote docs"]);
  });

  it("adopts equal files by content and flags different ones", () => {
    expect(kinds(plan(snap({ x: [5, 1] }), snap({ x: [5, 9] }), emptyBase()))).toEqual(["compare x"]);
    expect(kinds(plan(snap({ x: [5, 1] }), snap({ x: [6, 9] }), emptyBase()))).toEqual(["conflict x"]);
  });

  it("propagates one-sided edits and deletions", () => {
    const b = base({ a: [[1, 10], [1, 100]], d: [[1, 10], [1, 100]], e: [[1, 10], [1, 100]] });
    const local = snap({ a: [2, 11], e: [1, 10] }); // a edited, d deleted locally
    const remote = snap({ a: [1, 100], d: [1, 100] }); // e deleted in the guest
    expect(kinds(plan(local, remote, b))).toEqual(["push a", "delete-remote d", "delete-local e"]);
  });

  it("keeps the change when one side deleted and the other edited", () => {
    const b = base({ a: [[1, 10], [1, 100]] });
    expect(kinds(plan(snap({}, ["x"]), snap({ a: [3, 200] }), b))).toContain("pull a");
    expect(kinds(plan(snap({ a: [3, 11] }), snap({}, ["x"]), b))).toContain("push a");
  });

  it("reports a conflict when both sides changed", () => {
    const b = base({ a: [[1, 10], [1, 100]] });
    expect(kinds(plan(snap({ a: [2, 11] }), snap({ a: [3, 101] }), b))).toEqual(["conflict a"]);
  });

  it("fills a side that suddenly looks wiped instead of deleting from the other", () => {
    const b = base({ a: [[1, 10], [1, 100]], c: [[1, 10], [1, 100]] });
    expect(kinds(plan(snap({}), snap({ a: [1, 100], c: [1, 100] }), b))).toEqual(["pull a", "pull c"]);
    expect(kinds(plan(snap({ a: [1, 10], c: [1, 10] }), snap({}), b))).toEqual(["push a", "push c"]);
  });

  it("forgets files deleted on both sides and handles empty directories", () => {
    const b = base({ gone: [[1, 1], [1, 1]] }, ["old", "keep"]);
    const actions = plan(snap({ z: [1, 1] }, ["keep"]), snap({ z: [1, 1] }, ["old"]), b);
    // Both dirs were known: each side's deletion is propagated.
    expect(kinds(actions)).toEqual(["forget gone", "compare z", "rmdir-remote old", "rmdir-local keep"]);
  });

  it("names conflict copies next to the file and ignores OS litter", () => {
    const at = new Date(2026, 8, 24, 10, 15, 0);
    expect(conflictName("docs/report.txt", at)).toBe("docs/report (sandbox copy 2026-09-24 101500).txt");
    expect(conflictName("Makefile", at)).toBe("Makefile (sandbox copy 2026-09-24 101500)");
    expect(ignored(".DS_Store")).toBe(true);
    expect(ignored("notes.md")).toBe(false);
  });

  it("round-trips the base for storage", () => {
    const b = base({ a: [[1, 2], [3, 4]] }, ["d"]);
    const again = loadBase(JSON.parse(JSON.stringify(storeBase(b))));
    expect(again.files.get("a")).toEqual({ local: { size: 1, mtime: 2 }, remote: { size: 3, mtime: 4 } });
    expect(again.dirs.has("d")).toBe(true);
  });
});

// ---------------------------------------------------------------- engine

class Disk {
  readonly files = new Map<string, { data: string; mtime: number }>();
  private clock = 1000;
  set(path: string, data: string): void {
    this.files.set(path, { data, mtime: (this.clock += 1000) });
  }
  text(): Record<string, string> {
    return Object.fromEntries([...this.files].sort().map(([path, f]) => [path, f.data]));
  }
}

const notFound = () => new DOMException("gone", "NotFoundError");

/** A flat local folder as the File System Access API shows it. */
function folder(disk: Disk): FileSystemDirectoryHandle {
  const file = (name: string) => ({
    kind: "file",
    name,
    getFile: async () => {
      const f = disk.files.get(name);
      if (!f) throw notFound();
      return new File([f.data], name, { lastModified: f.mtime });
    },
    createWritable: async () => {
      let data = "";
      return {
        write: async (chunk: Uint8Array) => void (data += new TextDecoder().decode(chunk)),
        close: async () => disk.set(name, data),
        abort: async () => {},
      };
    },
  });
  return {
    kind: "directory",
    name: "shared",
    async *[Symbol.asyncIterator]() {
      for (const name of [...disk.files.keys()]) yield [name, file(name)];
    },
    getFileHandle: async (name: string, options?: { create?: boolean }) => {
      if (!disk.files.has(name)) {
        if (!options?.create) throw notFound();
        disk.set(name, "");
      }
      return file(name);
    },
    removeEntry: async (name: string) => {
      if (!disk.files.delete(name)) throw notFound();
    },
  } as unknown as FileSystemDirectoryHandle;
}

/** The guest's files at `/g`. `before` runs ahead of each call. */
function guest(disk: Disk, before: (call: string, path: string) => void | Promise<void> = () => {}): Api {
  const uploads = new Map<string, { path: string; data: string }>();
  const rel = (path: string) => path.replace(/^\/g\/?/, "");
  const entry = (name: string) => {
    const f = disk.files.get(name)!;
    return {
      path: `/g/${name}`,
      type: FileType.FILE,
      size: BigInt(new TextEncoder().encode(f.data).byteLength),
      modifiedAt: { seconds: BigInt(f.mtime / 1000), nanos: 0 },
    };
  };
  const files = {
    makeDir: async () => (await before("makeDir", ""), {}),
    createWatcher: async () => (await before("createWatcher", ""), { watcherId: "w" }),
    removeWatcher: async () => (await before("removeWatcher", ""), {}),
    getWatcherEvents: async () => ({ events: [], overflowed: false }),
    listDir: async () => (await before("listDir", ""), { entries: [...disk.files.keys()].map(entry), nextPageToken: "" }),
    stat: async ({ path }: { path: string }) => {
      await before("stat", rel(path));
      if (!disk.files.has(rel(path))) throw new ConnectError("gone", Code.NotFound);
      return { entry: entry(rel(path)) };
    },
    beginUpload: async ({ header }: { header: { path: string } }) => {
      await before("beginUpload", rel(header.path));
      uploads.set("u", { path: rel(header.path), data: "" });
      return { uploadId: "u", maxChunkBytes: 1 << 20, receivedBytes: 0n };
    },
    uploadChunk: async ({ data }: { data: Uint8Array }) => {
      const upload = uploads.get("u")!;
      await before("uploadChunk", upload.path);
      upload.data += new TextDecoder().decode(data);
      return { receivedBytes: BigInt(new TextEncoder().encode(upload.data).byteLength) };
    },
    commitUpload: async () => {
      const upload = uploads.get("u")!;
      await before("commitUpload", upload.path);
      disk.set(upload.path, upload.data);
      await before("committed", upload.path);
      return { entry: entry(upload.path) };
    },
    abortUpload: async () => ({}),
    readFile: async function* ({ path }: { path: string }) {
      const { data } = disk.files.get(rel(path))!;
      await before("readFile", rel(path));
      yield { message: { case: "chunk", value: { data: new TextEncoder().encode(data) } } };
    },
    remove: async ({ path }: { path: string }) => (await before("remove", rel(path)), disk.files.delete(rel(path)), {}),
  };
  return { files, endpoint: { baseUrl: "http://guest/" } } as unknown as Api;
}

function pair(before?: (call: string, path: string) => void | Promise<void>) {
  const local = new Disk();
  const remote = new Disk();
  const errors: string[] = [];
  const saved: Base[] = [];
  let second = 0;
  const share = new FolderShare(
    new LocalSide(folder(local)),
    new RemoteSide(guest(remote, (c, p) => before?.(c, p)), "/g"),
    null,
    {
      onError: (message) => errors.push(message),
      onSynced: (b) => void saved.push(loadBase(JSON.parse(JSON.stringify(storeBase(b))))),
    },
    // Every conflict copy gets a name of its own.
    () => new Date(2026, 0, 1, 0, 0, second++),
  );
  return { local, remote, share, errors, saved };
}

describe("folder sync engine", () => {
  beforeAll(() => void vi.stubGlobal("window", globalThis));
  afterAll(() => void vi.unstubAllGlobals());

  it("keeps every file when a wiped side gets a new one later", async () => {
    const { local, remote, share, errors } = pair();
    local.set("a", "one");
    local.set("b", "two");
    await share.syncOnce();
    expect(errors).toEqual([]);
    remote.files.clear();
    await share.syncOnce();
    remote.set("new", "three");
    await share.syncOnce();
    expect(local.text()).toEqual({ a: "one", b: "two", new: "three" });
    expect(remote.text()).toEqual({ a: "one", b: "two", new: "three" });
  });

  it("keeps every file when refilling a wiped side was cut short", async () => {
    let share: FolderShare | null = null;
    let cut = false;
    const p = pair((call, path) => {
      if (cut && call === "readFile" && path === "b") share!.stop();
    });
    share = p.share;
    p.local.set("a", "one");
    p.local.set("b", "two");
    await share.syncOnce();
    p.local.files.clear();
    cut = true;
    await share.syncOnce();
    expect(p.local.text()).toEqual({ a: "one" });
    // The next session starts from what was saved.
    const next = new FolderShare(new LocalSide(folder(p.local)), new RemoteSide(guest(p.remote), "/g"), p.saved.at(-1)!);
    await next.syncOnce();
    expect(p.local.text()).toEqual({ a: "one", b: "two" });
    expect(p.remote.text()).toEqual({ a: "one", b: "two" });
  });

  it("does not overwrite a local edit made while the guest's version downloads", async () => {
    let edit = false;
    const p = pair((call) => {
      if (edit && call === "readFile") {
        edit = false;
        p.local.set("a", "typed here meanwhile");
      }
    });
    p.local.set("a", "one");
    await p.share.syncOnce();
    p.remote.set("a", "guest version");
    edit = true;
    await p.share.syncOnce();
    expect(p.local.text()).toEqual({ a: "typed here meanwhile" });
    // The next pass sees two edits and keeps both.
    await p.share.syncOnce();
    expect(Object.values(p.local.text()).sort()).toEqual(["guest version", "typed here meanwhile"]);
  });

  it("does not overwrite a guest edit made while the local version uploads", async () => {
    let edit = false;
    const p = pair((call) => {
      if (edit && call === "uploadChunk") {
        edit = false;
        p.remote.set("a", "guest edit meanwhile");
      }
    });
    p.local.set("a", "one");
    await p.share.syncOnce();
    p.local.set("a", "local version");
    edit = true;
    await p.share.syncOnce();
    expect(p.remote.text()).toEqual({ a: "guest edit meanwhile" });
  });

  it("uploads a local edit made during the upload on the next pass", async () => {
    let edit = false;
    const p = pair((call) => {
      if (edit && call === "uploadChunk") {
        edit = false;
        p.local.set("a", "newer");
      }
    });
    p.local.set("a", "first");
    edit = true;
    await p.share.syncOnce();
    await p.share.syncOnce();
    expect(p.remote.text()).toEqual({ a: "newer" });
  });

  it("does not delete a file that was edited after the scan", async () => {
    let edit = false;
    const p = pair((call, path) => {
      // `a` is handled first; `b` is edited meanwhile.
      if (edit && call !== "listDir" && path === "a") {
        edit = false;
        p.remote.set("b", "edited");
      }
    });
    for (const name of ["a", "b", "c"]) p.local.set(name, name);
    await p.share.syncOnce();
    p.local.files.delete("a");
    p.local.files.delete("b");
    edit = true;
    await p.share.syncOnce();
    expect(p.remote.text()).toEqual({ b: "edited", c: "c" });
  });

  it.each(["beginUpload", "uploadChunk", "commitUpload"])("saves one copy of a conflict, however often %s fails", async (step) => {
    let full = true;
    const p = pair((call, path) => {
      if (full && call === step && path === "a.txt") throw new Error("no space left on device");
    });
    p.local.set("a.txt", "mine");
    p.remote.set("a.txt", "the guest's");
    for (let pass = 0; pass < 5; pass++) await p.share.syncOnce();
    expect(p.errors).toHaveLength(5);
    expect(p.local.text()).toEqual({ "a.txt": "mine" });
    expect(p.remote.text()).toEqual({ "a.txt": "the guest's" });
    full = false;
    await p.share.syncOnce();
    await p.share.syncOnce();
    expect(Object.values(p.local.text()).sort()).toEqual(["mine", "the guest's"]);
    expect(p.remote.text()).toEqual(p.local.text());
    expect(p.local.text()["a.txt"]).toBe("mine");
  });

  it("does not pile up copies of a guest file that keeps changing", async () => {
    let line = 0;
    const p = pair((call, path) => {
      if (call === "uploadChunk" && path === "log") p.remote.set("log", `guest line ${++line}`);
    });
    p.local.set("log", "mine");
    p.remote.set("log", "guest line 0");
    for (let pass = 0; pass < 5; pass++) await p.share.syncOnce();
    expect(line).toBe(5);
    expect(p.local.text()).toEqual({ log: "mine" });
    expect(p.remote.text()).toEqual({ log: "guest line 5" });
  });

  it("keeps the copy when the upload replaced the guest's file but its answer was lost", async () => {
    let lose = true;
    const p = pair((call, path) => {
      if (lose && call === "committed" && path === "a") {
        lose = false;
        throw new Error("connection lost");
      }
    });
    p.local.set("a", "mine");
    p.remote.set("a", "the guest's");
    await p.share.syncOnce();
    expect(p.remote.text()).toEqual({ a: "mine" });
    expect(Object.values(p.local.text()).sort()).toEqual(["mine", "the guest's"]);
    await p.share.syncOnce();
    expect(p.remote.text()).toEqual(p.local.text());
    expect(Object.keys(p.local.text())).toHaveLength(2);
  });

  it("keeps a copy that was edited before the upload failed", async () => {
    const p = pair((call, path) => {
      if (call !== "uploadChunk" || path !== "a") return;
      p.local.set([...p.local.files.keys()].find((name) => name !== "a")!, "edited copy");
      throw new Error("connection lost");
    });
    p.local.set("a", "mine");
    p.remote.set("a", "the guest's");
    await p.share.syncOnce();
    expect(Object.values(p.local.text()).sort()).toEqual(["edited copy", "mine"]);
  });

  it("leaves no empty file behind when a download fails", async () => {
    let fail = false;
    const p = pair((call) => {
      if (fail && call === "readFile") throw new Error("connection lost");
    });
    p.remote.set("a", "guest");
    fail = true;
    await p.share.syncOnce();
    expect(p.local.text()).toEqual({});
    fail = false;
    await p.share.syncOnce();
    expect(p.local.text()).toEqual({ a: "guest" });
  });

  /** A guest whose `readFile` goes on for `chunks` after the file's bytes. */
  function babbling(remote: Disk, chunks: number, onChunk: (sent: number) => void = () => {}) {
    const api = guest(remote);
    const files = api.files as unknown as Record<string, unknown>;
    const calls = { sent: 0, signals: [] as AbortSignal[] };
    files.readFile = async function* ({ path }: { path: string }, options: { signal: AbortSignal }) {
      calls.signals.push(options.signal);
      const data = new TextEncoder().encode(remote.files.get(path.replace(/^\/g\//, ""))!.data);
      yield { message: { case: "chunk", value: { data } } };
      while (calls.sent < chunks) {
        onChunk(++calls.sent);
        yield { message: { case: "chunk", value: { data: new TextEncoder().encode("junk") } } };
      }
    };
    return { api, calls };
  }

  it("takes no more of a guest file than its size", async () => {
    const local = new Disk();
    const remote = new Disk();
    local.set("same", "both");
    remote.set("same", "both");
    remote.set("new", "guest");
    const { api, calls } = babbling(remote, 1000);
    const share = new FolderShare(new LocalSide(folder(local)), new RemoteSide(api, "/g"), null);
    await share.syncOnce();
    expect(local.text()).toEqual({ new: "guest", same: "both" });
    // One chunk too many ended each read, and the call with it.
    expect(calls.sent).toBe(2);
    expect(calls.signals.map((s) => s.aborted)).toEqual([true, true]);
  });

  it("stops in the middle of a download", async () => {
    const local = new Disk();
    const remote = new Disk();
    remote.set("a", "x".repeat(4000));
    let share: FolderShare | null = null;
    const api = guest(remote);
    let sent = 0;
    (api.files as unknown as Record<string, unknown>).readFile = async function* () {
      for (; sent < 1000; sent++) {
        if (sent === 3) share!.stop();
        yield { message: { case: "chunk", value: { data: new TextEncoder().encode("xxxx") } } };
      }
    };
    share = new FolderShare(new LocalSide(folder(local)), new RemoteSide(api, "/g"), null);
    await share.syncOnce();
    expect(sent).toBe(3);
    expect(local.text()).toEqual({});
  });

  it("syncs the rest when a file goes away during the scan", async () => {
    const local = new Disk();
    const remote = new Disk();
    for (const name of ["a", "b"]) local.set(name, name);
    const root = folder(local);
    const missing = { kind: "file", getFile: async () => Promise.reject(notFound()) };
    const emptied = {
      kind: "directory",
      async *[Symbol.asyncIterator]() {
        throw notFound();
      },
    };
    const listed = root as unknown as { [Symbol.asyncIterator]: () => AsyncIterableIterator<[string, unknown]> };
    const list = listed[Symbol.asyncIterator];
    listed[Symbol.asyncIterator] = async function* () {
      yield ["tmp", missing];
      yield ["dir", emptied];
      yield* list();
    };
    const errors: string[] = [];
    const share = new FolderShare(new LocalSide(root), new RemoteSide(guest(remote), "/g"), null, { onError: (m) => errors.push(m) });
    await share.syncOnce();
    expect(errors).toEqual([]);
    expect(remote.text()).toEqual({ a: "a", b: "b" });
    // A folder that is gone itself is no empty folder.
    await expect(new LocalSide(emptied as unknown as FileSystemDirectoryHandle).scan()).rejects.toThrow("gone");
  });

  it("can be stopped while the first sync runs", async () => {
    const local = new Disk();
    const remote = new Disk();
    for (const name of ["a", "b", "c"]) local.set(name, name);
    const states: string[] = [];
    let share: FolderShare | null = null;
    const api = guest(remote, (call, path) => {
      if (call === "uploadChunk" && path === "a") share?.stop();
    });
    await startShare(api, folder(local), "/g", null, { onState: (s) => states.push(s.status) }, (created) => (share = created));
    expect(remote.text()).toEqual({ a: "a" });
    expect(states.at(-1)).toBe("stopped");
  });

  it("stays stopped when stopped before the first sync", async () => {
    const local = new Disk();
    const remote = new Disk();
    local.set("a", "a");
    const calls: string[] = [];
    let share: FolderShare | null = null;
    const api = guest(remote, (call) => {
      calls.push(call);
      if (call === "createWatcher") share?.stop();
    });
    await startShare(api, folder(local), "/g", null, {}, (created) => (share = created));
    expect(remote.text()).toEqual({});
    expect(calls).toEqual(["makeDir", "createWatcher", "removeWatcher"]);
  });
});
