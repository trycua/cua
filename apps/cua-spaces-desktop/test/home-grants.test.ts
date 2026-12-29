// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// An agent home's grants reach the daemon through a file in the cua home (CUA-2630).
import { spawn } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { pathToFileURL } from "node:url";
import { afterAll, describe, expect, it } from "vitest";
import { spacesMethods } from "../src/bridge/spaces";
import { homeGrantsOf, writeHomeGrants } from "../src/model/home-grants";

const dir = mkdtempSync(path.join(tmpdir(), "cua-home-grants-"));
afterAll(() => rmSync(dir, { recursive: true, force: true }));
const read = () => JSON.parse(readFileSync(path.join(dir, "agent-home", "grants.json"), "utf8"));

describe("a home's grants file", () => {
  it("reads the request's grants and ignores the wrong types", () => {
    expect(homeGrantsOf({ listAll: true, machines: ["b", "a", "a", 3, ""] })).toEqual({ listAll: true, machines: ["a", "b"] });
    expect(homeGrantsOf({ listAll: "yes" })).toBeNull();
    expect(homeGrantsOf(null)).toBeNull();
    expect(homeGrantsOf([])).toBeNull();
  });

  it("is written per Space, owner only, and keeps what the other homes hold", async () => {
    await writeHomeGrants(dir, "local:home-a", { listAll: true });
    await writeHomeGrants(dir, "local:home-b", { machines: ["m-air"] });
    await writeHomeGrants(dir, "local:home-a", { machines: ["m-mini"] });
    expect(read()).toEqual({
      "local:home-a": { list_all: true, machines: ["m-mini"] },
      "local:home-b": { list_all: false, machines: ["m-air"] },
    });
    if (process.platform !== "win32") expect(statSync(path.join(dir, "agent-home", "grants.json")).mode & 0o077).toBe(0);
  });

  it("keeps what later requests @mention, adding to it and never forgetting it", async () => {
    expect(homeGrantsOf({ mentions: ["ci", "local:ci", "ci", 4] })).toEqual({ mentions: ["ci", "local:ci"] });
    await writeHomeGrants(dir, "local:home-m", { mentions: ["ci", "local:ci"] });
    await writeHomeGrants(dir, "local:home-m", { mentions: ["studio"] });
    await writeHomeGrants(dir, "local:home-m", { listAll: true });
    expect(read()["local:home-m"]).toEqual({ list_all: true, machines: [], mentions: ["ci", "local:ci", "studio"] });
  });

  it("goes to the cua home this environment's daemon reads: CUA_HOME, staging's own, else ~/.cua", async () => {
    const home = mkdtempSync(path.join(dir, "env-"));
    const write = (env: NodeJS.ProcessEnv, spaceId: string) => {
      const methods = spacesMethods({ model: { native: {}, backend: {} }, env } as unknown as Parameters<typeof spacesMethods>[0]);
      return methods["spaces.setAccess"]!({ spaceId, home: { listAll: true } }, {} as never);
    };
    const spacesIn = (cua: string) => {
      const file = path.join(cua, "agent-home", "grants.json");
      return existsSync(file) ? Object.keys(JSON.parse(readFileSync(file, "utf8"))) : [];
    };
    await write({ CUA_HOME: path.join(home, "chosen") }, "local:chosen");
    await write({ HOME: home, CUA_ENV: "staging" }, "local:staging");
    expect(spacesIn(path.join(home, "chosen"))).toEqual(["local:chosen"]);
    expect(spacesIn(path.join(home, ".cua", "envs", "staging"))).toEqual(["local:staging"]);
    // Production's homes got none of it.
    expect(spacesIn(path.join(home, ".cua"))).toEqual([]);
    await write({ HOME: home }, "local:production");
    expect(spacesIn(path.join(home, ".cua"))).toEqual(["local:production"]);
  });
});

describe("writers that share a cua home", () => {
  const mod = pathToFileURL(path.join(import.meta.dirname, "../src/model/home-grants.ts")).href;
  const fresh = () => {
    const home = mkdtempSync(path.join(dir, "shared-"));
    const agentHome = path.join(home, "agent-home");
    return { home, agentHome, file: path.join(agentHome, "grants.json") };
  };
  /** Another app: a separate process running this same module. */
  const app = (code: string, ...args: string[]) =>
    spawn(
      process.execPath,
      ["--no-warnings", "--input-type=module", "-e", `const { writeHomeGrants } = await import(${JSON.stringify(mod)});\n${code}`, ...args],
      {
        stdio: ["ignore", "pipe", "inherit"],
      },
    );
  const exit = (c: ReturnType<typeof app>) => new Promise<number | null>((r) => c.once("exit", (code) => r(code)));

  it("applies one app's calls in the order they were made", async () => {
    const { home, file } = fresh();
    await Promise.all(
      Array.from({ length: 30 }, (_, i) => writeHomeGrants(home, i % 2 ? "local:a" : "local:b", { machines: [`m-${i}`], mentions: [`s-${i}`] })),
    );
    const all = JSON.parse(readFileSync(file, "utf8"));
    expect([all["local:a"].machines, all["local:b"].machines]).toEqual([["m-29"], ["m-28"]]);
    expect([all["local:a"].mentions.length, all["local:b"].mentions.length]).toEqual([15, 15]);
  });

  it("loses no grant when several apps write at once", async () => {
    const { home, agentHome, file } = fresh();
    const code =
      "const [home, n] = process.argv.slice(1); for (let i = 0; i < 15; i++) await writeHomeGrants(home, 'local:shared', { mentions: [`${n}-${i}`] });";
    const codes = await Promise.all(["a", "b", "c", "d"].map((n) => exit(app(code, home, n))));
    expect(codes).toEqual([0, 0, 0, 0]);
    expect(JSON.parse(readFileSync(file, "utf8"))["local:shared"].mentions).toHaveLength(60);
    expect(readdirSync(agentHome).sort()).toEqual(["grants.json", "grants.json.lock"]);
  }, 30_000);

  it("goes on after an app died in the middle of a write", async () => {
    const { home, agentHome, file } = fresh();
    await writeHomeGrants(home, "local:a", { listAll: true });
    // The other app's rename never comes: it is killed holding the lock, with its temporary file there.
    const child = app(
      `import fsp from "node:fs/promises"; import { syncBuiltinESMExports } from "node:module";
       fsp.rename = () => { console.log("held"); return new Promise(() => setInterval(() => {}, 1000)); };
       syncBuiltinESMExports();
       await writeHomeGrants(process.argv[1], "local:b", { listAll: true });`,
      home,
    );
    let write: Promise<unknown>;
    try {
      await new Promise((r) => child.stdout.once("data", r));
      expect(existsSync(`${file}.tmp`)).toBe(true);
      let written = false;
      write = writeHomeGrants(home, "local:c", { listAll: true }).then(() => (written = true));
      await new Promise((r) => setTimeout(r, 200));
      expect(written).toBe(false);
    } finally {
      child.kill("SIGKILL");
    }
    await write;
    expect(Object.keys(JSON.parse(readFileSync(file, "utf8")))).toEqual(["local:a", "local:c"]);
    expect(readdirSync(agentHome).sort()).toEqual(["grants.json", "grants.json.lock"]);
  }, 30_000);

  it.skipIf(process.platform === "win32")("makes the directory and its files private, also ones that were not", async () => {
    const { home, agentHome, file } = fresh();
    mkdirSync(agentHome);
    writeFileSync(file, "{}");
    writeFileSync(`${file}.lock`, "");
    chmodSync(agentHome, 0o755);
    chmodSync(file, 0o644);
    chmodSync(`${file}.lock`, 0o644);
    await writeHomeGrants(home, "local:a", { listAll: true });
    expect([agentHome, file, `${file}.lock`].map((f) => statSync(f).mode & 0o777)).toEqual([0o700, 0o600, 0o600]);
  });

  it.skipIf(process.platform === "win32")("refuses a symlink for the directory, the file or the lock, and replaces a planted temporary file", async () => {
    for (const name of ["grants.json", "grants.json.lock"]) {
      const { home, agentHome } = fresh();
      mkdirSync(agentHome);
      const target = path.join(home, "target");
      writeFileSync(target, "untouched", { mode: 0o644 });
      symlinkSync(target, path.join(agentHome, name));
      await expect(writeHomeGrants(home, "local:a", { listAll: true })).rejects.toThrow(/not a regular file/);
      expect(readFileSync(target, "utf8")).toBe("untouched");
      expect(statSync(target).mode & 0o777).toBe(0o644);
    }
    const linked = fresh();
    mkdirSync(path.join(linked.home, "elsewhere"));
    symlinkSync(path.join(linked.home, "elsewhere"), linked.agentHome);
    await expect(writeHomeGrants(linked.home, "local:a", { listAll: true })).rejects.toThrow(/not a directory/);
    expect(readdirSync(path.join(linked.home, "elsewhere"))).toEqual([]);

    const { home, agentHome, file } = fresh();
    mkdirSync(agentHome);
    const target = path.join(home, "target");
    writeFileSync(target, "untouched");
    symlinkSync(target, `${file}.tmp`);
    await writeHomeGrants(home, "local:a", { listAll: true });
    expect(readFileSync(target, "utf8")).toBe("untouched");
    expect(JSON.parse(readFileSync(file, "utf8"))["local:a"].list_all).toBe(true);
  });

  it("refuses to overwrite a corrupt or non-object grants file", async () => {
    for (const [raw, pattern] of [
      ["{bad", SyntaxError],
      ["[]", /not a JSON object/],
    ] as const) {
      const { home, agentHome, file } = fresh();
      mkdirSync(agentHome);
      writeFileSync(file, raw);
      await expect(writeHomeGrants(home, "local:a", { listAll: true })).rejects.toThrow(pattern);
      expect(readFileSync(file, "utf8")).toBe(raw);
      expect(readdirSync(agentHome).sort()).toEqual(["grants.json", "grants.json.lock"]);
    }
  });

  it.skipIf(process.platform === "win32" || process.geteuid?.() === 0)("refuses to overwrite an unreadable grants file", async () => {
    const { home, agentHome, file } = fresh();
    mkdirSync(agentHome);
    const raw = '{"local:keep":{"list_all":true,"machines":[]}}';
    writeFileSync(file, raw);
    chmodSync(file, 0o000);
    try {
      await expect(writeHomeGrants(home, "local:a", { listAll: true })).rejects.toMatchObject({ code: "EACCES" });
      expect(statSync(file).mode & 0o777).toBe(0o000);
      expect(readdirSync(agentHome).sort()).toEqual(["grants.json", "grants.json.lock"]);
    } finally {
      chmodSync(file, 0o600);
    }
    expect(readFileSync(file, "utf8")).toBe(raw);
  });
});
