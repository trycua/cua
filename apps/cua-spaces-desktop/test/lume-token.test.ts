// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { lumeAuthHeaders } from "../src/model/backend";

describe("the Lume API token", () => {
  let home: string;
  beforeEach(() => {
    home = mkdtempSync(join(tmpdir(), "lume-token-"));
    mkdirSync(join(home, ".lume"));
  });
  afterEach(() => rmSync(home, { recursive: true }));

  it("comes from the variable, else the Lume home, for this Mac only", () => {
    const local = "http://127.0.0.1:7777";
    expect(lumeAuthHeaders(local, {}, home)).toEqual({});
    writeFileSync(join(home, ".lume", "server.token"), "file-token\n");
    const file = { Authorization: "Bearer file-token" };
    expect(lumeAuthHeaders(local, {}, home)).toEqual(file);
    expect(lumeAuthHeaders("http://[::1]:7777", {}, home)).toEqual(file);
    expect(lumeAuthHeaders(local, { LUME_HOME: join(home, "none") }, home)).toEqual(file);
    expect(lumeAuthHeaders("http://mac.example:7777", {}, home)).toEqual({});
    expect(lumeAuthHeaders("http://mac.example:7777", { LUME_API_TOKEN: "given" }, home)).toEqual({
      Authorization: "Bearer given",
    });
  });
});
