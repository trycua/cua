// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The plan the host keeps for a Space is the one the page shows: the last one
// asked for, whichever the SDK finishes first. And a plan runs once. Its files
// are ones the person picked or dropped, never a path the page made up. No
// native layer here.
import { describe, expect, it } from "vitest";
import { fileOffers } from "../src/bridge/files";
import { teleportMethods } from "../src/bridge/teleport";
import { TeleportCache } from "../src/model/teleport";

function teleport() {
  const planning: ((json: string) => void)[] = [];
  const planned: string[][] = [];
  const runs: string[] = [];
  const ran: (() => void)[] = [];
  const sdk = {
    plan: (_app: unknown, _space: unknown, options: { files: string[] }) => {
      planned.push(options.files);
      return new Promise((resolve) => planning.push((json) => resolve({ json })));
    },
    run: (plan: { json: string }) => {
      runs.push(plan.json);
      return new Promise((resolve) => ran.push(() => resolve({ appId: "slack", installed: [], sent: [], imported: [], skipped: [], launched: true })));
    },
  };
  const model = {
    native: { TeleportMove: {}, TeleportSensitiveGroup: {}, appTeleportPlan: (plan: { json: string }) => ({ json: plan.json, app: {} }) },
    backend: { teleportContext: async () => ({ teleport: sdk, space: {} }) },
    activity: { during: (work: () => unknown) => work() },
  };
  const cache = new TeleportCache();
  cache.setCatalog([{ id: "slack" }] as never);
  const methods = teleportMethods({ model, ui: {}, events: { emit() {} }, platform: "darwin", teleportCache: cache } as unknown as Parameters<
    typeof teleportMethods
  >[0]);
  const plan = async (spaceId = "s") => methods["teleport.plan"]!({ spaceId, entry: { id: "slack" }, move: "app_only" }, {} as never);
  const run = async (json: string) => methods["teleport.run"]!({ spaceId: "s", plan: { json }, runId: "r", consent: { approved: true } }, {} as never);
  const planFiles = async (files: string[]) => methods["teleport.plan"]!({ spaceId: "s", entry: { id: "slack" }, move: "app_with_files", files }, {} as never);
  return { planning, planned, runs, ran, plan, planFiles, run, offers: fileOffers(model as never) };
}

const flush = () => new Promise((r) => setTimeout(r, 0));

describe("the plan a Space runs", () => {
  it("is the last one asked for, though an earlier one is made later", async () => {
    const t = teleport();
    const first = t.plan();
    await flush();
    const second = t.plan();
    await flush();
    t.planning[1]!("new");
    await second;
    t.planning[0]!("old");
    await first;
    // The page shows the new one.
    const run = t.run("new");
    run.catch(() => {});
    await flush();
    expect(t.runs).toEqual(["new"]);
    t.ran[0]!();
    await expect(run).resolves.toMatchObject({ launched: true });
  });

  it("runs once, though it is sent again while it runs", async () => {
    const t = teleport();
    const planned = t.plan();
    await flush();
    t.planning[0]!("p");
    await planned;
    const run = t.run("p");
    await flush();
    const again = t.run("p");
    again.catch(() => {});
    await flush();
    expect(t.runs).toEqual(["p"]);
    t.ran[0]!();
    await run;
    await expect(again).rejects.toThrow("Plan the teleport again");
  });
});

describe("the files a plan sends", () => {
  it("are refused when the person did not pick or drop them", async () => {
    const t = teleport();
    t.offers.offer(["/tmp/picked.txt"]);
    for (const files of [["/home/ada/.ssh/id_ed25519"], ["/tmp/picked.txt", "/home/ada/.ssh/id_ed25519"], ["/tmp/../tmp/picked.txt"]]) {
      const asked = t.planFiles(files);
      asked.catch(() => {});
      await flush();
      expect(t.planned, files.join()).toEqual([]);
      await expect(asked).rejects.toMatchObject({ code: "forbidden" });
    }
  });

  it("are the ones picked or dropped here, and a refused ask leaves the plan shown", async () => {
    const t = teleport();
    t.offers.offer(["/tmp/a.txt", "/tmp/folder"]);
    const planned = t.planFiles(["/tmp/a.txt", "/tmp/folder"]);
    await flush();
    expect(t.planned).toEqual([["/tmp/a.txt", "/tmp/folder"]]);
    await expect(t.planFiles(["/etc/passwd"])).rejects.toMatchObject({ code: "forbidden" });
    t.planning[0]!("p");
    await planned;
    const run = t.run("p");
    await flush();
    t.ran[0]!();
    await expect(run).resolves.toMatchObject({ launched: true });
  });
});
