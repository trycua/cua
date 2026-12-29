// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { act, render, waitFor } from "@testing-library/react-native";

import { createDemoBackend } from "../src/data/demo/backend";
import type { AgentMember, Backend, SpaceList, ThreadEntry, ThreadPage } from "../src/data/types";
import { BackendProvider, clearThreadMemory, useSpaceList, useThread, type ThreadState } from "../src/state/backend";

const entry = (seq: number, space: string): ThreadEntry =>
  ({
    seq,
    id: `${space}-${seq}`,
    tsMs: 1_000 * seq,
    author: { kind: "person", id: "acct:sam", name: "Sam" },
    kind: "message",
    text: `${space} ${seq}`,
    mentions: [],
    replyTo: null,
    task: null,
    attachments: [],
    approval: null,
    answer: null,
    noteFor: null,
    update: null,
    runsOnKeysOf: null,
    event: null,
  }) as unknown as ThreadEntry;
const pageOf = (entries: ThreadEntry[], hasMoreBefore = false): ThreadPage =>
  ({
    entries,
    live: { key: "", agents: [] },
    cursor: entries.at(-1)?.seq ?? 0,
    caughtUp: true,
    unread: 0,
    readSeq: 0,
    me: "acct:you",
    hasMoreBefore,
    role: "owner",
  }) as unknown as ThreadPage;
const range = (from: number, to: number, space: string) => Array.from({ length: to - from + 1 }, (_, i) => entry(from + i, space));
const never = new Promise<never>(() => {});

type Read = Parameters<Backend["readThread"]>[1];
const backendWith = (readThread: (id: string, o: Read) => Promise<ThreadPage>, over: Partial<Backend> = {}) =>
  ({ ...createDemoBackend(), readThread, members: async () => [], ...over }) as Backend;

let state!: ThreadState;
function Thread({ id }: { id: string }) {
  state = useThread(id);
  return null;
}
const ui = (backend: Backend, id: string | null) => <BackendProvider backend={backend}>{id ? <Thread id={id} /> : null}</BackendProvider>;
const texts = () => state.entries.map((e) => e.text);

beforeEach(clearThreadMemory);

describe("a thread and the Space it is of", () => {
  it("one Space's messages are never remembered as another's", async () => {
    const b = backendWith((id, o) => (id === "a" && o?.limit === 100 ? Promise.resolve(pageOf(range(1, 3, "a"))) : never));
    const r = await render(ui(b, "a"));
    await waitFor(() => expect(state.entries).toHaveLength(3));
    await r.rerender(ui(b, "b"));
    await r.rerender(ui(b, null));
    await r.rerender(ui(b, "b"));
    // The second Space has not answered yet: there is nothing to show for it, and above all not the first one's.
    expect(texts()).toEqual([]);
    expect(state.status).toBe("loading");
  });

  it("an answer that comes back after another Space was opened is not put into it", async () => {
    let answered!: (e: ThreadEntry) => void;
    const b = backendWith((id, o) => (o?.limit === 100 ? Promise.resolve(pageOf(range(1, 1, id))) : never), {
      post: () => new Promise((r) => (answered = r)),
    });
    const r = await render(ui(b, "a"));
    await waitFor(() => expect(texts()).toEqual(["a 1"]));
    const posting = state.post("hello");
    await r.rerender(ui(b, "b"));
    await waitFor(() => expect(texts()).toEqual(["b 1"]));
    await act(async () => {
      answered(entry(2, "a"));
      await posting;
    });
    expect(texts()).toEqual(["b 1"]);
  });

  it("never hides a gap: with more missed than one page, what is older is read again in order", async () => {
    let newest = 5;
    const all = () => range(1, newest, "a");
    const b = backendWith(async (_id, o) => {
      if (o?.before)
        return pageOf(
          all()
            .filter((e) => e.seq < o.before!)
            .slice(-100),
          o.before > 101,
        );
      if (o?.limit === 100) return pageOf(all().slice(-100), newest > 100);
      return never;
    });
    const r = await render(ui(b, "a"));
    await waitFor(() => expect(state.entries).toHaveLength(5));
    await r.rerender(ui(b, null));
    newest = 205;
    await r.rerender(ui(b, "a"));
    await waitFor(() => expect(state.entries.at(-1)?.seq).toBe(205));
    const seqs = () => state.entries.map((e) => e.seq);
    const whole = () => seqs().every((s, i, l) => i === 0 || s === l[i - 1]! + 1);
    expect(whole()).toBe(true);
    await act(() => state.loadEarlier());
    expect(whole()).toBe(true);
    await act(() => state.loadEarlier());
    expect(seqs()).toEqual(all().map((e) => e.seq));
  });

  it("Try again without a connection says so instead of failing unseen", async () => {
    const b = backendWith(async (_id, o) => {
      if (o?.limit === 100) return pageOf(range(1, 1, "a"));
      if (o?.followMs) return never;
      throw new TypeError("Network request failed");
    });
    await render(ui(b, "a"));
    await waitFor(() => expect(state.entries).toHaveLength(1));
    await act(async () => expect(await state.refresh()).toBeUndefined());
    expect(state.error).toBe("Network request failed");
  });

  it("Try again on a thread that did not open reads it at once and opens it", async () => {
    let up = false;
    let firsts = 0;
    const b = backendWith(async (_id, o) => {
      if (o?.followMs) return never;
      if (o?.limit === 100) firsts++;
      if (!up) throw new Error("The Space is waking up");
      return pageOf(range(1, 2, "a"));
    });
    await render(ui(b, "a"));
    await waitFor(() => expect(state.status).toBe("error"));
    up = true;
    const before = firsts;
    await act(async () => {
      await state.refresh();
    });
    await waitFor(() => expect(state.status).toBe("ready"), { timeout: 500 });
    expect(state.error).toBeNull();
    expect(texts()).toEqual(["a 1", "a 2"]);
    // One reading loop, not one more: the one that was waiting to try again is gone.
    await new Promise((r) => setTimeout(r, 1_200));
    expect(firsts).toBe(before + 1);
  });
});

describe("the list of Spaces", () => {
  it("an older answer that comes late is not shown over a newer one", async () => {
    const asked: ((l: SpaceList) => void)[] = [];
    const list = (n: string) => ({ spaces: [], machines: [{ id: n }], agents: [], computers: [] }) as unknown as SpaceList;
    const b = { ...createDemoBackend(), listSpaces: () => new Promise<SpaceList>((r) => asked.push(r)) } as Backend;
    let l!: ReturnType<typeof useSpaceList>;
    function List() {
      l = useSpaceList();
      return null;
    }
    await render(
      <BackendProvider backend={b}>
        <List />
      </BackendProvider>,
    );
    await waitFor(() => expect(asked).toHaveLength(1));
    await act(async () => void l.refresh());
    expect(asked).toHaveLength(2);
    await act(async () => asked[1]!(list("new")));
    await act(async () => asked[0]!(list("old")));
    expect(l.list?.machines[0]?.id).toBe("new");
  });
});

describe("the agents of a thread", () => {
  it("an older answer that comes late is not shown over a newer one", async () => {
    const asked: ((m: AgentMember[]) => void)[] = [];
    const agent = (seqs: number[]) => [{ name: "claude", needsYou: seqs.map((seq) => ({ seq })) }] as unknown as AgentMember[];
    const b = backendWith((_id, o) => (o?.limit === 100 ? Promise.resolve(pageOf(range(1, 1, "a"))) : o?.followMs ? never : Promise.resolve(pageOf([]))), {
      members: () => new Promise((r) => asked.push(r)),
    });
    await render(ui(b, "a"));
    await waitFor(() => expect(asked).toHaveLength(1));
    await act(() => state.refresh());
    expect(asked).toHaveLength(2);
    // The approval was answered between the two reads.
    await act(async () => asked[1]!(agent([])));
    await act(async () => asked[0]!(agent([7])));
    expect(state.members[0]!.needsYou).toEqual([]);
  });

  it("scrolling up reads one earlier page at a time, and one that fails is asked for again", async () => {
    const before: { ok(p: ThreadPage): void; no(e: Error): void }[] = [];
    const b = backendWith((_id, o) => {
      if (o?.before) return new Promise((ok, no) => before.push({ ok, no }));
      return o?.limit === 100 ? Promise.resolve(pageOf(range(101, 110, "a"), true)) : never;
    });
    await render(ui(b, "a"));
    await waitFor(() => expect(state.hasMoreBefore).toBe(true));
    const first = state.loadEarlier();
    const second = state.loadEarlier();
    expect(before).toHaveLength(1);
    before[0]!.no(new TypeError("Network request failed"));
    await expect(Promise.all([first, second])).resolves.toBeDefined();
    const again = state.loadEarlier();
    expect(before).toHaveLength(2);
    await act(async () => {
      before[1]!.ok(pageOf(range(100, 100, "a")));
      await again;
    });
    expect(state.entries[0]!.seq).toBe(100);
  });
});
