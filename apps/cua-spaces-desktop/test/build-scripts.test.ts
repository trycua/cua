// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The build scripts run on macOS, Linux and Windows (cmd.exe), and a local
// package build packs only the arches it has a native layer for.
import { createRequire } from "node:module";
import * as path from "node:path";
import { pathToFileURL } from "node:url";
import { describe, expect, it } from "vitest";

const require = createRequire(import.meta.url);
const pkg = require("../package.json");
const { packageArchs } = require("../packaging/archs.cjs");
const root = path.join(import.meta.dirname, "..");

describe("the scripts on Windows", () => {
  it("use no POSIX-only commands cmd.exe lacks", () => {
    for (const name of ["build", "dist:win", "native", "test", "typecheck"]) {
      expect(pkg.scripts[name], name).not.toMatch(/\brm -|\bcp -|\bmkdir -p\b/);
    }
  });

  it("run npm as npm.cmd, through the shell, with arguments quoted", async () => {
    const script = pathToFileURL(path.join(root, "scripts/build-native.mjs")).href;
    const { shellCommand } = (await import(/* @vite-ignore */ script)) as { shellCommand: (command: string, args: string[]) => string };
    expect(shellCommand("npm.cmd", ["ci", "--ignore-scripts"])).toBe("npm.cmd ci --ignore-scripts");
    expect(shellCommand("C:\\a b\\ubrn.cmd", ["--library", "C:\\x y\\lib.dll"])).toBe('"C:\\a b\\ubrn.cmd" --library "C:\\x y\\lib.dll"');
  });

  it("build cua-netgw.exe directly with go for Windows x64 and arm64 and validate PE machine headers", async () => {
    const script = pathToFileURL(path.join(root, "scripts/build-native.mjs")).href;
    const mod = (await import(/* @vite-ignore */ script)) as {
      netgwBuildSpec: (
        platform: string,
        arch: string,
        dir: string,
        version: string,
        env?: Record<string, string | undefined>,
      ) => { output: string; goArch: string; machine: number; args: string[]; env: Record<string, string | undefined> } | null;
      netgwVersion: (cuaDir?: string, env?: Record<string, string | undefined>) => string;
      peMachine: (bytes: Buffer) => number | null;
    };

    expect(mod.netgwBuildSpec("linux", "x64", "/out", "1.2.3", {})).toBeNull();
    expect(mod.netgwBuildSpec("darwin", "arm64", "/out", "1.2.3", {})).toBeNull();

    for (const [arch, goArch, machine] of [
      ["x64", "amd64", 0x8664],
      ["arm64", "arm64", 0xaa64],
    ] as const) {
      const spec = mod.netgwBuildSpec("win32", arch, "/out", "1.2.3", {});
      expect(spec).not.toBeNull();
      expect(spec!.goArch).toBe(goArch);
      expect(spec!.machine).toBe(machine);
      expect(spec!.output).toBe(path.join("/out", "cua-netgw.exe"));
      expect(spec!.env).toMatchObject({ CGO_ENABLED: "0", GOOS: "windows", GOARCH: goArch });
      expect(spec!.env.GOPROXY).toContain("https://proxy.golang.org");
      expect(spec!.args).toEqual(["build", "-trimpath", "-buildvcs=false", "-ldflags", "-s -w -X main.version=1.2.3", "-o", spec!.output, "./cmd/cua-netgw"]);
    }

    expect(mod.netgwVersion(undefined, { CUA_NETGW_VERSION: " 9.9.9 " })).toBe("9.9.9");
    expect(mod.netgwVersion(undefined, {})).toMatch(/^\d+\.\d+\.\d+/);

    const makePe = (machine: number) => {
      const buf = Buffer.alloc(0x90);
      buf.write("MZ", 0, "ascii");
      buf.writeUInt32LE(0x80, 0x3c);
      buf.write("PE\0\0", 0x80, "ascii");
      buf.writeUInt16LE(machine, 0x84);
      return buf;
    };
    expect(mod.peMachine(makePe(0x8664))).toBe(0x8664);
    expect(mod.peMachine(makePe(0xaa64))).toBe(0xaa64);
    expect(mod.peMachine(Buffer.from("not-a-pe"))).toBeNull();
    expect(mod.peMachine(Buffer.alloc(0x80))).toBeNull();
  });
});

describe("the arches a package is made for", () => {
  const folders =
    (...dirs: string[]) =>
    (dir: string) =>
      dirs.includes(dir);

  it("are all of them in a release, which refuses any without its native layer", () => {
    expect(packageArchs("linux", ["x64", "arm64"], undefined, folders())).toEqual(["x64", "arm64"]);
    expect(packageArchs("linux", ["x64", "arm64"], "", folders())).toEqual(["x64", "arm64"]);
  });

  it("are those with a native folder when CUA_SPACES_ARCHS=native", () => {
    expect(packageArchs("linux", ["x64", "arm64"], "native", folders("linux-x64"))).toEqual(["x64"]);
    expect(packageArchs("win32", ["x64", "arm64"], "native", folders("win32-arm64", "linux-x64"))).toEqual(["arm64"]);
    // A universal mac build merges both darwin folders.
    expect(packageArchs("darwin", ["arm64", "universal"], "native", folders("darwin-arm64"))).toEqual(["arm64"]);
    expect(packageArchs("darwin", ["arm64", "universal"], "native", folders("darwin-arm64", "darwin-x64"))).toEqual(["arm64", "universal"]);
  });

  it("are the listed ones, and all of them when the setting leaves none (the build says which layer is missing)", () => {
    expect(packageArchs("linux", ["x64", "arm64"], "x64", folders())).toEqual(["x64"]);
    expect(packageArchs("linux", ["x64", "arm64"], " arm64 , x64 ", folders())).toEqual(["x64", "arm64"]);
    expect(packageArchs("linux", ["x64", "arm64"], "native", folders())).toEqual(["x64", "arm64"]);
    expect(packageArchs("linux", ["x64", "arm64"], "riscv64", folders())).toEqual(["x64", "arm64"]);
  });
});
