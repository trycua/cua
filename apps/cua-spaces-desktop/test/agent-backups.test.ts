// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Agent setup keeps a copy of a config file the first time it edits it
// (`<file>.cua-backup-<time>`) and records it; while the record stands it makes
// no other. So the app never deletes one: not while Cua is in the file, and not
// after a removal, which leaves the record.
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { CodingAgents, LiveAgentSetup } from "../src/model/agents";
import type { AgentSetupLike, AgentSetupOutcome } from "../src/native/generated/index";
import type { Native } from "../src/native/load";

const native = {
  appAgentSetupStatus: (info: unknown) => info,
  appAgentSetupOutcome: (outcome: unknown) => outcome,
  appAgentSettingsRows: () => [{ agent: "codex", installed: true, configured: true, detail: "" }],
  appAgentSetupSummary: (outcomes: AgentSetupOutcome[]) => ({ failed: outcomes.filter((o) => String(o.change) === "failed").map((o) => o.detail) }),
} as unknown as Native;

describe("the copies agent setup keeps of config files", () => {
  let dir: string;
  let config: string;
  let backup: string;
  let removal: () => { change: string; detail: string }[];
  let coding: CodingAgents;

  beforeEach(() => {
    dir = mkdtempSync(path.join(os.tmpdir(), "cua-backups-"));
    config = path.join(dir, "config.toml");
    backup = `${config}.cua-backup-20261025T101500Z`;
    writeFileSync(config, "with cua");
    writeFileSync(backup, "before cua");
    removal = () => [];
    const inner = {
      detect: () => [{ id: "codex", mcpConfig: config }],
      skills: () => [],
      remove: async () => removal(),
    } as unknown as AgentSetupLike;
    coding = new CodingAgents(native, new LiveAgentSetup(native, inner, null));
  });
  afterEach(() => rmSync(dir, { recursive: true, force: true }));

  it("stay while Cua is in the file", async () => {
    await coding.reload();
    await coding.reload();
    expect(readFileSync(backup, "utf8")).toBe("before cua");
  });

  it("stay when a removal fails", async () => {
    removal = () => [{ change: "failed", detail: "config.toml is not valid TOML" }];
    await coding.act(["codex"], true);
    expect(coding.rows?.[0]?.detail).toBe("config.toml is not valid TOML");
    removal = () => {
      throw new Error("disk full");
    };
    await coding.act(["codex"], true);
    expect(coding.rows?.[0]?.detail).toContain("disk full");
    expect(readFileSync(backup, "utf8")).toBe("before cua");
  });

  it("stay after a removal, as setup's record of them does", async () => {
    removal = () => [{ change: "removed", detail: "removed" }];
    await coding.act(["codex"], true);
    expect(readFileSync(backup, "utf8")).toBe("before cua");
  });
});
