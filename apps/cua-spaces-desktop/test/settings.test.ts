// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Saved shell settings (`settings.json` in userData): damaged or non-object
// files read as empty so startup never throws and later patches stay objects,
// a damaged file is kept as `.damaged`, one that could not be read is never
// written over, and writes use a PID-scoped temp file before renaming into place.
import { chmodSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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
    expect(readdirSync(userData).sort()).toEqual(["settings.json", "settings.json.damaged", "settings.json.tmp"]);
  });

  it("keeps a damaged file beside the new one, so what it held is not lost", async () => {
    const truncated = '{"autoUpdate": false, "updateChannel": "nightly", "globalSho';
    const { readSettings, writeSettings } = await load(truncated);
    expect(readSettings()).toEqual({});
    writeSettings({ windowBounds: { width: 800, height: 600 } });
    expect(readFileSync(path.join(userData, "settings.json.damaged"), "utf8")).toBe(truncated);
    expect(JSON.parse(readFileSync(path.join(userData, "settings.json"), "utf8"))).toEqual({ windowBounds: { width: 800, height: 600 } });
  });

  it("keeps nothing for a missing or a good file", async () => {
    for (const raw of [undefined, JSON.stringify({ autoUpdate: false })]) {
      const { readSettings, writeSettings } = await load(raw);
      readSettings();
      writeSettings({ themeSource: "dark" });
      expect(existsSync(path.join(userData, "settings.json.damaged"))).toBe(false);
    }
  });

  // Mode 0 stops neither Windows nor root from reading.
  it.skipIf(process.platform === "win32" || process.getuid?.() === 0)(
    "never writes over a file it could not read, and saves the changes once it can",
    async () => {
      const good = JSON.stringify({ autoUpdate: false, updateChannel: "nightly" });
      const { readSettings, writeSettings } = await load(good);
      const file = path.join(userData, "settings.json");
      chmodSync(file, 0o000);
      expect(readSettings()).toEqual({});
      writeSettings({ themeSource: "dark" });
      // The change holds for this run.
      expect(readSettings()).toEqual({ themeSource: "dark" });
      chmodSync(file, 0o600);
      expect(readFileSync(file, "utf8")).toBe(good);
      writeSettings({ lastUpdateCheck: 5 });
      const all = { autoUpdate: false, updateChannel: "nightly", themeSource: "dark", lastUpdateCheck: 5 };
      expect(readSettings()).toEqual(all);
      expect(JSON.parse(readFileSync(file, "utf8"))).toEqual(all);
    },
  );
});
