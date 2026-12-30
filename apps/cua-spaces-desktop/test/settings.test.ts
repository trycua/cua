// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Saved shell settings (`settings.json` in userData): damaged or non-object
// files read as empty so startup never throws and later patches stay objects,
// and writes use a PID-scoped temp file before renaming into place.
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";

let userData = "";
vi.mock("electron", () => ({ app: { getPath: () => userData } }));

describe("settings", () => {
  const dirs: string[] = [];
  const load = async (raw?: string) => {
    userData = mkdtempSync(path.join(tmpdir(), "cua-settings-"));
    dirs.push(userData);
    if (raw !== undefined) writeFileSync(path.join(userData, "settings.json"), raw);
    vi.resetModules();
    return import("../src/settings");
  };
  afterEach(() => dirs.splice(0).forEach((d) => rmSync(d, { recursive: true, force: true })));

  it("returns an empty object when the file is missing, invalid JSON, or not a plain object", async () => {
    for (const raw of [undefined, "", "{", "null", "[]", "[1, 2]", '"oops"', "42", "true", "false"]) {
      const { readSettings } = await load(raw);
      expect(readSettings(), String(raw)).toEqual({});
      expect(readSettings().gpuFailure).toBeUndefined();
    }
  });

  it("keeps a valid object and caches it", async () => {
    const { readSettings } = await load(JSON.stringify({ themeSource: "dark" }));
    expect(readSettings()).toEqual({ themeSource: "dark" });
    writeFileSync(path.join(userData, "settings.json"), "{}");
    expect(readSettings()).toEqual({ themeSource: "dark" });
  });

  it("writes a clean object after a non-object file and uses a PID-scoped temp file", async () => {
    const { writeSettings } = await load("[]");
    const sharedTmp = path.join(userData, "settings.json.tmp");
    writeFileSync(sharedTmp, "other");
    writeSettings({ themeSource: "dark" });
    expect(JSON.parse(readFileSync(path.join(userData, "settings.json"), "utf8"))).toEqual({ themeSource: "dark" });
    expect(readFileSync(sharedTmp, "utf8")).toBe("other");
    expect(readdirSync(userData).sort()).toEqual(["settings.json", "settings.json.tmp"]);
  });
});
