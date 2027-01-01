// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The preload's part of the drop well (drop.ts): only paths the person
// dropped reach the host, whatever the page sends; the drop is handed over
// once, so a stale drop can never be re-offered by a later request that
// came with no drop.
import { describe, expect, it } from "vitest";
import { consumesDroppedPaths, withDroppedPaths } from "../src/drop";

describe("dropped paths", () => {
  it("replace whatever the page put on spaces.droppedFiles", () => {
    expect(withDroppedPaths({ id: "1", method: "spaces.droppedFiles", args: { names: ["a.txt"], paths: ["/etc/passwd"] } }, ["/Users/ada/a.txt"])).toEqual({
      id: "1",
      method: "spaces.droppedFiles",
      args: { names: ["a.txt"], paths: ["/Users/ada/a.txt"] },
    });
    expect(withDroppedPaths({ id: "2", method: "spaces.droppedFiles" }, [])).toEqual({ id: "2", method: "spaces.droppedFiles", args: { paths: [] } });
  });

  it("leave every other request as it is", () => {
    const r = { id: "3", method: "spaces.sendFiles", args: { spaceId: "x", paths: ["/a"] } };
    expect(withDroppedPaths(r, ["/b"])).toBe(r);
    expect(withDroppedPaths(null, ["/b"])).toBeNull();
  });

  it("names the requests that consume the drop", () => {
    expect(consumesDroppedPaths({ method: "spaces.droppedFiles" })).toBe(true);
    expect(consumesDroppedPaths({ id: "7", method: "spaces.droppedFiles", args: {} })).toBe(true);
    expect(consumesDroppedPaths({ method: "spaces.sendFiles" })).toBe(false);
    expect(consumesDroppedPaths({ method: "spaces.chooseFiles" })).toBe(false);
    expect(consumesDroppedPaths({})).toBe(false);
    expect(consumesDroppedPaths(null)).toBe(false);
    expect(consumesDroppedPaths(undefined)).toBe(false);
    expect(consumesDroppedPaths("spaces.droppedFiles")).toBe(false);
  });

  // The drop goes out once, as the notch's `takeNotchDrop` does, so a
  // later `spaces.droppedFiles` without a new drop never re-offers a stale
  // one.
  it("hands the drop over once: a later request without a new drop gets none", () => {
    let held: string[] = ["/Users/ada/secret.pdf"];
    const invoke = (request: unknown) => {
      const outgoing = withDroppedPaths(request, held);
      if (consumesDroppedPaths(request)) held = [];
      return outgoing;
    };
    expect(invoke({ id: "1", method: "spaces.droppedFiles", args: { names: ["secret.pdf"] } })).toEqual({
      id: "1",
      method: "spaces.droppedFiles",
      args: { names: ["secret.pdf"], paths: ["/Users/ada/secret.pdf"] },
    });
    expect(held).toEqual([]);
    expect(invoke({ id: "2", method: "spaces.droppedFiles", args: { names: ["secret.pdf"] } })).toEqual({
      id: "2",
      method: "spaces.droppedFiles",
      args: { names: ["secret.pdf"], paths: [] },
    });
  });

  it("keeps the drop through other requests in between, for the next droppedFiles", () => {
    let held: string[] = ["/Users/ada/a.txt"];
    const invoke = (request: unknown) => {
      const outgoing = withDroppedPaths(request, held);
      if (consumesDroppedPaths(request)) held = [];
      return outgoing;
    };
    invoke({ id: "1", method: "spaces.sendFiles", args: { spaceId: "x", paths: ["/elsewhere"] } });
    invoke({ id: "2", method: "spaces.chooseFiles" });
    expect(held).toEqual(["/Users/ada/a.txt"]);
    expect(invoke({ id: "3", method: "spaces.droppedFiles", args: { names: ["a.txt"] } })).toEqual({
      id: "3",
      method: "spaces.droppedFiles",
      args: { names: ["a.txt"], paths: ["/Users/ada/a.txt"] },
    });
  });

  it("replaces the held drop when a new one arrives before it is read", () => {
    let held: string[] = ["/Users/ada/first.txt"];
    held = ["/Users/ada/second.txt"];
    const outgoing = withDroppedPaths({ id: "1", method: "spaces.droppedFiles", args: { names: ["second.txt"] } }, held);
    expect(outgoing).toEqual({
      id: "1",
      method: "spaces.droppedFiles",
      args: { names: ["second.txt"], paths: ["/Users/ada/second.txt"] },
    });
  });
});
