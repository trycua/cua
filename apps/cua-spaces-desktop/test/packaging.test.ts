// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { createHash } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { afterEach, describe, expect, it } from "vitest";
import { LINUX_WINDOW_ICON, windowIconPath } from "../src/icon";

const require = createRequire(import.meta.url);
const config = require("../electron-builder.config.cjs");
const { normalizeModes } = require("../packaging/linux-permissions.cjs");
const { FUSE_SENTINEL } = require("../packaging/fuses.cjs") as { FUSE_SENTINEL: Buffer };
const { PIN_MAGIC, PIN_SLOT_SIZE, PIN_VERSION, assertReleaseElectronFuses, readLinuxBundlePin, stampLinuxBundlePin, unsealedPinSlot } =
  require("../packaging/linux-bundle-pin.cjs") as {
    PIN_MAGIC: Buffer;
    PIN_SLOT_SIZE: number;
    PIN_VERSION: number;
    assertReleaseElectronFuses: (filePath: string, chunkSize?: number) => void;
    readLinuxBundlePin: (buf: Buffer) => {
      appExe: { len: bigint; sha256: string };
      appAsar: { len: bigint; sha256: string };
      ffiLib: { len: bigint; sha256: string };
      nodeRt: { len: bigint; sha256: string };
    } | null;
    stampLinuxBundlePin: (appOutDir: string, executableName: string, options?: { checkFuses?: boolean }) => unknown;
    unsealedPinSlot: () => Buffer;
  };

const repo = path.join(import.meta.dirname, "../../..");
const readJson = (file: string) => JSON.parse(readFileSync(path.join(repo, file), "utf8"));

describe("packaging", () => {
  it("follows the Cua Spaces version (Release Please bumps both)", () => {
    const manifest = readJson(".release-please-manifest.json");
    expect(readJson("apps/cua-spaces-desktop/package.json").version).toBe(manifest["apps/cua-spaces-macos"]);
    const extras = readJson("release-please-config.json").packages["apps/cua-spaces-macos"]["extra-files"];
    expect(extras).toContainEqual({ type: "json", path: "/apps/cua-spaces-desktop/package.json", jsonpath: "$.version" });
  });

  it("installs under the product's own name, not the npm scope", () => {
    // electron-builder names the Windows install folder and the updater cache after `name`.
    expect(config.extraMetadata.name).toBe("cua-spaces");
    expect(config.extraMetadata.name).toMatch(/^[a-z0-9-]+$/);
    expect(config.extraMetadata.desktopName).toBe("cua-spaces.desktop");
  });

  it("uses cua-spaces-app for the Linux executable while keeping StartupWMClass on cua-spaces", () => {
    // Keeps /usr/bin/cua-spaces free for the cua-spaces CLI without changing window matching.
    expect(config.linux.executableName).toBe("cua-spaces-app");
    expect(config.linux.desktop.entry.StartupWMClass).toBe("cua-spaces");
  });

  it("ships the Linux window icon next to the tray icon", () => {
    const filter = config.linux.extraResources.flatMap((r: { to: string; filter: string[] }) => (r.to === "tray" ? r.filter : []));
    expect(filter).toContain(LINUX_WINDOW_ICON);
    expect(filter).toContain("32x32.png");
  });

  it("ships a light and a dark one-colour tray glyph for Linux panels", () => {
    const res = config.linux.extraResources.find((r: { to: string; from: string }) => r.to === "tray" && r.from === "packaging/linux-tray");
    expect(res.filter.sort()).toEqual(["tray-dark.png", "tray-light.png"]);
    for (const f of res.filter) expect(existsSync(path.join(import.meta.dirname, "..", res.from, f))).toBe(true);
  });

  it("keeps Chromium's en-US strings: without them menu accelerators lose their modifier on Linux", () => {
    // en-US.pak holds "Ctrl" and "Alt"; "en" alone matches no pak (CUA-1530).
    expect(config.electronLanguages).toContain("en-US");
  });
});

describe("the .deb's removal script (CUA-1521)", () => {
  const script = path.join(import.meta.dirname, "../packaging/linux/prerm.sh");

  it("runs before the package is removed", () => {
    // An option goes before the first `source=target` path: after it, fpm reads everything as a path.
    const args: string[] = config.deb.fpm;
    expect(args.slice(0, 2)).toEqual(["--before-remove", script]);
    expect(args.findIndex((a) => a.includes("="))).toBeGreaterThan(1);
  });

  it("is valid shell and turns off the host service, the daemon and the relay entry", () => {
    execFileSync("sh", ["-n", script]);
    const text = readFileSync(script, "utf8");
    expect(text).toContain("host remove --force --uninstalling");
    expect(text).toContain("daemon stop");
    expect(text).toContain("autostart/cua-spaces.desktop");
    expect(statSync(script).mode & 0o111).not.toBe(0);
  });

  it("leaves an upgrade alone", () => {
    // Only remove and purge turn anything off; an upgrade replaces the files and keeps the host running.
    for (const action of ["upgrade", "failed-upgrade", "deconfigure"]) {
      expect(execFileSync("sh", [script, action]).toString()).toBe("");
    }
  });

  const dirs: string[] = [];
  afterEach(() => dirs.splice(0).forEach((d) => rmSync(d, { recursive: true, force: true })));
  const tmp = () => {
    const d = mkdtempSync(path.join(tmpdir(), "cua-prerm-"));
    dirs.push(d);
    return d;
  };

  it("never signals by a name or command-line pattern", () => {
    const code = readFileSync(script, "utf8").replace(/^\s*#.*$/gm, "");
    expect(code).not.toMatch(/\b(pkill|killall|pgrep)\b|kill [^\n]*-- -/);
  });

  it("does each user's cleanup as that user, with none of root's environment", () => {
    const bin = tmp();
    const home = tmp();
    mkdirSync(path.join(home, ".local/share/cua-spaces/daemon"), { recursive: true });
    const stub = (name: string, body: string) => writeFileSync(path.join(bin, name), `#!/bin/sh\n${body}\n`, { mode: 0o755 });
    stub(
      "getent",
      `printf '%s\\n' 'daemon:x:1:1::${home}:/bin/sh' 'ada:x:1001:1001::${home}:/bin/sh' 'gone:x:1002:1002::${home}/none:/bin/sh' 'slash:x:1003:1003::/:/bin/sh'`,
    );
    stub("setsid", 'shift; exec "$@"');
    stub("timeout", 'shift 3; exec "$@"');
    stub("runuser", `printf '%s\\n' "$@" >> '${bin}/ran'`);
    const r = spawnSync("sh", [script, "remove"], {
      env: { PATH: `${bin}:/usr/bin:/bin`, HOME: "/root", XDG_DATA_HOME: "/root/data", LD_PRELOAD: "" },
      encoding: "utf8",
    });
    expect(r.status).toBe(0);
    // One user only: not a system account, not one without a home.
    const ran = readFileSync(path.join(bin, "ran"), "utf8").trim().split("\n");
    expect(ran.slice(0, 5)).toEqual(["-u", "ada", "--", "env", "-i"]);
    expect(ran.filter((l) => l === "-u")).toHaveLength(1);
    expect(ran).toContain(`HOME=${home}`);
    expect(ran.some((l) => l.includes("XDG_DATA_HOME") || l.includes("/root"))).toBe(false);
    expect(ran.slice(-3).map((l) => path.basename(l))).toEqual(["sh", "prerm.sh", "--as-user"]);
    // Root itself removed nothing.
    expect(existsSync(path.join(home, ".local/share/cua-spaces/daemon"))).toBe(true);
  });

  describe.skipIf(process.platform === "win32")("process matching and daemon-dir guards", () => {
    const runHarness = (home: string, body: string) => {
      const full = readFileSync(script, "utf8");
      const marker = '\ncase "${1:-}" in\n';
      const idx = full.indexOf(marker);
      expect(idx).toBeGreaterThan(0);
      const lib = path.join(tmp(), "prerm-lib.sh");
      const log = path.join(tmp(), "log");
      writeFileSync(lib, `${full.slice(0, idx)}\n`);
      const r = spawnSync("sh", ["-c", `LIB="$1"\nLOG="$2"\n. "$LIB"\nCUA=/nonexistent\n${body}\n`, "sh", lib, log], {
        env: { PATH: process.env.PATH ?? "/usr/bin:/bin", HOME: home, XDG_DATA_HOME: "/nonexistent" },
        encoding: "utf8",
      });
      return {
        ...r,
        log: existsSync(log) ? readFileSync(log, "utf8").trim().split("\n").filter(Boolean) : [],
      };
    };

    const procStubs = `
pid=$(($$ + 1))
readlink() { printf 'readlink:%s\\n' "$1" >> "$LOG"; echo /usr/bin/unrelated; }
sed() { echo 1000; }
id() { echo 1000; }
kill() { printf 'kill:%s\\n' "$*" >> "$LOG"; }
sleep() { :; }
`;

    it("refuses empty, root, and relative folder paths in runs_from and stop_running", () => {
      const home = tmp();
      const bad = runHarness(
        home,
        `${procStubs}
for dir in "" "/" "." "relative" "usr/bin"; do
  if runs_from "$pid" "$dir"; then printf 'matched:%s\\n' "$dir" >> "$LOG"; fi
done
running_from() { printf 'scan:%s\\n' "$1" >> "$LOG"; echo "$pid"; }
for dir in "" "/" "." "relative" "usr/bin"; do
  stop_running "$dir"
done
`,
      );
      expect(bad.status).toBe(0);
      expect(bad.log).toEqual([]);

      const good = runHarness(
        home,
        `${procStubs}
if runs_from "$pid" /usr/bin; then echo matched >> "$LOG"; fi
running_from() {
  printf 'scan:%s\\n' "$1" >> "$LOG"
  if [ ! -f "$LOG.stopped" ]; then echo "$pid"; fi
}
kill() {
  printf 'kill:%s\\n' "$*" >> "$LOG"
  : > "$LOG.stopped"
}
stop_running /usr/bin
`,
      );
      expect(good.status).toBe(0);
      expect(good.log).toContain("matched");
      expect(good.log).toContain("scan:/usr/bin");
      expect(good.log.some((l) => /^kill:-s TERM \d+$/.test(l))).toBe(true);
    });

    it("does not call stop_running or signal unrelated processes when the daemon folder is missing", () => {
      const home = tmp();
      const direct = runHarness(home, 'stop_running() { printf "stop:%s\\n" "$1" >> "$LOG"; }\nclean_home\n');
      expect(direct.status).toBe(0);
      expect(direct.log).toEqual([]);

      const full = runHarness(
        home,
        `${procStubs}
running_from() {
  printf 'scan:%s\\n' "$1" >> "$LOG"
  if runs_from "$pid" "$1"; then echo "$pid"; fi
}
as_user
`,
      );
      expect(full.status).toBe(0);
      expect(full.log.filter((l) => l.startsWith("scan:"))).toEqual(["scan:/opt/Cua Spaces"]);
      expect(full.log.some((l) => l.startsWith("kill:"))).toBe(false);
    });

    it.skipIf(process.getuid?.() === 0)("does not call stop_running or signal unrelated processes when the daemon folder is unsearchable", () => {
      const home = tmp();
      const daemon = path.join(home, ".local/share/cua-spaces/daemon");
      mkdirSync(daemon, { recursive: true });
      writeFileSync(path.join(daemon, "cua"), "x");
      chmodSync(daemon, 0o000);
      try {
        const direct = runHarness(home, 'stop_running() { printf "stop:%s\\n" "$1" >> "$LOG"; }\nclean_home || true\n');
        expect(direct.status).toBe(0);
        expect(direct.log).toEqual([]);
        expect(direct.stderr).not.toContain("cd:");

        const full = runHarness(
          home,
          `${procStubs}
running_from() {
  printf 'scan:%s\\n' "$1" >> "$LOG"
  if runs_from "$pid" "$1"; then echo "$pid"; fi
}
as_user || true
`,
        );
        expect(full.status).toBe(0);
        expect(full.log.filter((l) => l.startsWith("scan:"))).toEqual(["scan:/opt/Cua Spaces"]);
        expect(full.log.some((l) => l.startsWith("kill:"))).toBe(false);
        expect(full.stderr).not.toContain("cd:");
      } finally {
        if (existsSync(daemon)) chmodSync(daemon, 0o700);
      }
    });
  });

  // The user's stage looks for a running app: not on a computer that has one installed.
  describe.skipIf(process.platform === "win32" || existsSync("/opt/Cua Spaces"))("as the user", () => {
    const run = (home: string) => {
      const r = spawnSync("sh", [script, "--as-user"], {
        env: { PATH: process.env.PATH ?? "/usr/bin:/bin", HOME: home, XDG_DATA_HOME: "/nonexistent" },
        encoding: "utf8",
      });
      expect(r.status).toBe(0);
      return r.stderr;
    };
    const put = (file: string, text = "x") => {
      mkdirSync(path.dirname(file), { recursive: true });
      writeFileSync(file, text);
    };

    it("removes what the app wrote and keeps everything else", () => {
      const home = tmp();
      put(path.join(home, ".config/autostart/cua-spaces.desktop"), "Exec=cua-spaces");
      put(path.join(home, ".local/share/cua-spaces/daemon/1/cua"));
      put(path.join(home, ".local/share/cua-spaces/other"));
      put(path.join(home, ".cua/config.toml"));
      put(path.join(home, ".local/bin/cua-spaces"), "the user's own");
      symlinkSync("/opt/Cua Spaces/resources/native/cua", path.join(home, ".local/bin/cua"));
      run(home);
      expect(existsSync(path.join(home, ".config/autostart/cua-spaces.desktop"))).toBe(false);
      expect(existsSync(path.join(home, ".local/share/cua-spaces/daemon"))).toBe(false);
      expect(() => lstatSync(path.join(home, ".local/bin/cua"))).toThrow();
      for (const kept of [".local/share/cua-spaces/other", ".cua/config.toml", ".local/bin/cua-spaces"]) expect(existsSync(path.join(home, kept))).toBe(true);
    });

    it("deletes nothing through a symlink", () => {
      for (const link of [".local", ".local/share/cua-spaces", ".local/share/cua-spaces/daemon"]) {
        const home = tmp();
        const target = tmp();
        const rest = path.relative(link, ".local/share/cua-spaces/daemon");
        put(path.join(target, rest, "precious"));
        mkdirSync(path.dirname(path.join(home, link)), { recursive: true });
        symlinkSync(target, path.join(home, link));
        expect(run(home)).toContain("is a symlink");
        expect(existsSync(path.join(target, rest, "precious"))).toBe(true);
      }
      const home = tmp();
      const target = tmp();
      put(path.join(target, "cua-spaces.desktop"), "Exec=cua-spaces");
      mkdirSync(path.join(home, ".config"));
      symlinkSync(target, path.join(home, ".config/autostart"));
      run(home);
      expect(existsSync(path.join(target, "cua-spaces.desktop"))).toBe(true);
    });

    it.runIf(process.platform === "linux")("ends a host driver by the program it runs, not one that only names it", async () => {
      const home = tmp();
      const driver = path.join(home, ".cua/host/bin/cua-spacesd");
      mkdirSync(path.dirname(driver), { recursive: true });
      // Node itself: a coreutils `sleep` may be a multi-call program that needs its own name.
      copyFileSync(process.execPath, driver);
      chmodSync(driver, 0o755);
      const idle = ["-e", "setTimeout(() => {}, 60000)", driver];
      const real = spawn(driver, idle, { stdio: "ignore" });
      const other = spawn(process.execPath, idle, { stdio: "ignore" });
      try {
        await Promise.all([real, other].map((p) => new Promise((resolve) => p.once("spawn", resolve))));
        const ended = new Promise((resolve) => real.once("exit", (_code, signal) => resolve(signal)));
        run(home);
        expect(await ended).toBe("SIGTERM");
        expect(other.exitCode ?? other.signalCode).toBeNull();
      } finally {
        real.kill("SIGKILL");
        other.kill("SIGKILL");
      }
    });

    it.skipIf(process.getuid?.() === 0)("exits cleanly without cd errors when the daemon folder is unsearchable", () => {
      const home = tmp();
      const daemon = path.join(home, ".local/share/cua-spaces/daemon");
      put(path.join(daemon, "cua"));
      chmodSync(daemon, 0o000);
      try {
        expect(run(home)).not.toContain("cd:");
      } finally {
        if (existsSync(daemon)) chmodSync(daemon, 0o700);
      }
    });

    it.runIf(process.platform === "linux" && process.getuid?.() !== 0)(
      "leaves unrelated processes running when the daemon folder is missing or unsearchable",
      async () => {
        const missingHome = tmp();
        const lockedHome = tmp();
        const daemon = path.join(lockedHome, ".local/share/cua-spaces/daemon");
        put(path.join(daemon, "cua"));
        chmodSync(daemon, 0o000);
        const other = spawn(process.execPath, ["-e", "setTimeout(() => {}, 60000)"], { stdio: "ignore" });
        try {
          await new Promise((resolve) => other.once("spawn", resolve));
          run(missingHome);
          run(lockedHome);
          expect(other.exitCode ?? other.signalCode).toBeNull();
        } finally {
          if (existsSync(daemon)) chmodSync(daemon, 0o700);
          other.kill("SIGKILL");
        }
      },
    );
  });
});

describe("the Linux install tree", () => {
  const dirs: string[] = [];
  afterEach(() => dirs.splice(0).forEach((d) => rmSync(d, { recursive: true, force: true })));
  const mode = (p: string) => statSync(p).mode & 0o7777;

  /** A synthetic Electron binary carrying either stock (pre-fuse) or flipped release fuse bytes. */
  function fakeElectronExe(states: string, pad = 4): Buffer {
    return Buffer.concat([
      Buffer.from("\x7fELF"),
      Buffer.alloc(pad, 0x90),
      FUSE_SENTINEL,
      Buffer.from([1, states.length]),
      Buffer.from(states),
      Buffer.from("tail"),
    ]);
  }
  const STOCK_FUSE_STATES = "10110001";
  const RELEASE_FUSE_STATES = "01001100";

  /** A packager stub whose `doAddElectronFuses` flips `cua-spaces-app` to release fuse bytes. */
  function linuxPackager(flip?: (ctx: { appOutDir: string }) => Promise<void> | void) {
    return {
      appInfo: { productFilename: "Cua Spaces" },
      doAddElectronFuses:
        flip ??
        (async (ctx: { appOutDir: string }) => {
          writeFileSync(path.join(ctx.appOutDir, "cua-spaces-app"), fakeElectronExe(RELEASE_FUSE_STATES));
        }),
    };
  }

  /** An unpacked app as a build machine with umask 002 leaves it. */
  function groupWritableApp(): string {
    const root = mkdtempSync(path.join(tmpdir(), "cua-linux-unpacked-"));
    dirs.push(root);
    const native = path.join(root, "resources", "native");
    mkdirSync(native, { recursive: true });
    const files = {
      "cua-spaces-app": 0o775,
      "resources.pak": 0o664,
      "resources/app.asar": 0o664,
      "resources/native/cua": 0o775,
      "resources/native/libcua_spaces_ffi.so": 0o664,
      "resources/native/cua_node_runtime.node": 0o664,
      "resources/native/cua-spacesd-linux-x86_64": 0o775,
    };
    for (const [f, m] of Object.entries(files)) {
      const content =
        f === "resources/native/cua"
          ? Buffer.concat([Buffer.from("\x7fELF"), unsealedPinSlot(), Buffer.from("tail")])
          : f === "cua-spaces-app"
            ? fakeElectronExe(RELEASE_FUSE_STATES)
            : Buffer.from("x");
      writeFileSync(path.join(root, f), content);
      chmodSync(path.join(root, f), m);
    }
    for (const d of [root, path.join(root, "resources"), native]) chmodSync(d, 0o775);
    symlinkSync("cua-spaces-app", path.join(root, "link"));
    return root;
  }

  it("is writable by its owner only, executables kept executable", () => {
    const root = groupWritableApp();
    normalizeModes(root);
    // What the Keyvault asks of every folder above the bundled cua (cua-keyvault `root_protected`).
    for (const d of [root, path.join(root, "resources"), path.join(root, "resources/native")]) expect(mode(d)).toBe(0o755);
    expect(mode(path.join(root, "resources/native/cua"))).toBe(0o755);
    expect(mode(path.join(root, "cua-spaces-app"))).toBe(0o755);
    expect(mode(path.join(root, "resources/native/libcua_spaces_ffi.so"))).toBe(0o644);
    expect(mode(path.join(root, "resources.pak"))).toBe(0o644);
  });

  it("ships chrome-sandbox setuid (4755) for electron-builder's after-install to settle per host", () => {
    const root = groupWritableApp();
    writeFileSync(path.join(root, "chrome-sandbox"), "x");
    chmodSync(path.join(root, "chrome-sandbox"), 0o775);
    normalizeModes(root);
    expect(mode(path.join(root, "chrome-sandbox"))).toBe(0o4755);
    // Stable on a second pass, and nothing else gets the setuid bit.
    normalizeModes(root);
    expect(mode(path.join(root, "chrome-sandbox"))).toBe(0o4755);
    expect(mode(path.join(root, "cua-spaces-app"))).toBe(0o755);
  });

  it("keeps electron-builder's own after-install script (its userns-aware chrome-sandbox chmod)", () => {
    expect(config.linux.afterInstall ?? config.deb.afterInstall).toBeUndefined();
  });

  it("is fixed by afterPack before the deb and the AppImage are made", async () => {
    const root = groupWritableApp();
    writeFileSync(path.join(root, "cua-spaces-app"), fakeElectronExe(STOCK_FUSE_STATES));
    chmodSync(path.join(root, "cua-spaces-app"), 0o775);
    await config.afterPack({ electronPlatformName: "linux", arch: 1, appOutDir: root, packager: linuxPackager() });
    expect(mode(path.join(root, "resources/native"))).toBe(0o755);
    expect(mode(path.join(root, "resources/native/cua"))).toBe(0o755);
    expect(mode(path.join(root, "resources/native/cua-spacesd-linux-x86_64"))).toBe(0o755);
    expect(readLinuxBundlePin(readFileSync(path.join(root, "resources/native/cua")))).not.toBeNull();
  });

  it("flips Electron fuses before stamping the Linux Keyvault bundle pin into cua", async () => {
    const root = groupWritableApp();
    const cua = path.join(root, "resources/native/cua");
    expect(readLinuxBundlePin(readFileSync(cua))).toBeNull();
    const sha = (data: Buffer | string) => createHash("sha256").update(data).digest("hex");
    const postFuseExe = fakeElectronExe(RELEASE_FUSE_STATES, 12);
    writeFileSync(path.join(root, "cua-spaces-app"), fakeElectronExe(STOCK_FUSE_STATES, 12));
    writeFileSync(path.join(root, "resources/app.asar"), "asar-payload");
    writeFileSync(path.join(root, "resources/native/libcua_spaces_ffi.so"), "ffi-payload");
    writeFileSync(path.join(root, "resources/native/cua_node_runtime.node"), "rt-payload");

    const packager = linuxPackager(async (ctx) => {
      writeFileSync(path.join(ctx.appOutDir, "cua-spaces-app"), postFuseExe);
    });
    await config.afterPack({ electronPlatformName: "linux", arch: 1, appOutDir: root, packager });

    expect(readLinuxBundlePin(readFileSync(cua))).toEqual({
      appExe: { len: BigInt(postFuseExe.length), sha256: sha(postFuseExe) },
      appAsar: { len: BigInt("asar-payload".length), sha256: sha("asar-payload") },
      ffiLib: { len: BigInt("ffi-payload".length), sha256: sha("ffi-payload") },
      nodeRt: { len: BigInt("rt-payload".length), sha256: sha("rt-payload") },
    });
    // Re-stamping with identical files is idempotent.
    expect(() => stampLinuxBundlePin(root, "cua-spaces-app")).not.toThrow();
    // Re-stamping after a sibling changes is refused.
    writeFileSync(path.join(root, "resources/app.asar"), "tampered");
    expect(() => stampLinuxBundlePin(root, "cua-spaces-app")).toThrow(/different Linux Keyvault bundle pin/);
  });

  it("fails hard when doAddElectronFuses is missing or fuses are not flipped unless CUA_SPACES_NO_FUSES=1", async () => {
    const prev = process.env.CUA_SPACES_NO_FUSES;
    delete process.env.CUA_SPACES_NO_FUSES;
    try {
      const missingFn = groupWritableApp();
      await expect(
        config.afterPack({ electronPlatformName: "linux", arch: 1, appOutDir: missingFn, packager: { appInfo: { productFilename: "Cua Spaces" } } }),
      ).rejects.toThrow(/missing doAddElectronFuses/);

      const preFuse = groupWritableApp();
      writeFileSync(path.join(preFuse, "cua-spaces-app"), fakeElectronExe(STOCK_FUSE_STATES));
      // Simulate electron-builder reordering/no-op where fuses were not flipped before stamping.
      await expect(
        config.afterPack({ electronPlatformName: "linux", arch: 1, appOutDir: preFuse, packager: linuxPackager(async () => undefined) }),
      ).rejects.toThrow(/does not have release Electron fuses flipped/);
      expect(() => stampLinuxBundlePin(preFuse, "cua-spaces-app")).toThrow(/runAsNode: on, expected off/);

      const noWire = groupWritableApp();
      writeFileSync(path.join(noWire, "cua-spaces-app"), "no-sentinel-here");
      expect(() => stampLinuxBundlePin(noWire, "cua-spaces-app")).toThrow(/no fuse wire found/);

      // Streaming fuse scan still finds a sentinel split across a chunk boundary.
      const split = groupWritableApp();
      const splitExe = path.join(split, "cua-spaces-app");
      writeFileSync(splitExe, fakeElectronExe(RELEASE_FUSE_STATES, 20));
      expect(() => assertReleaseElectronFuses(splitExe, 32)).not.toThrow();
      writeFileSync(splitExe, fakeElectronExe(STOCK_FUSE_STATES, 20));
      expect(() => assertReleaseElectronFuses(splitExe, 32)).toThrow(/runAsNode: on, expected off/);

      // Explicit opt-out CUA_SPACES_NO_FUSES=1 allows unflipped fuses and skips doAddElectronFuses.
      process.env.CUA_SPACES_NO_FUSES = "1";
      const optOut = groupWritableApp();
      writeFileSync(path.join(optOut, "cua-spaces-app"), fakeElectronExe(STOCK_FUSE_STATES));
      await expect(
        config.afterPack({ electronPlatformName: "linux", arch: 1, appOutDir: optOut, packager: { appInfo: { productFilename: "Cua Spaces" } } }),
      ).resolves.toBeUndefined();
      expect(readLinuxBundlePin(readFileSync(path.join(optOut, "resources/native/cua")))).not.toBeNull();
    } finally {
      if (prev === undefined) delete process.env.CUA_SPACES_NO_FUSES;
      else process.env.CUA_SPACES_NO_FUSES = prev;
    }
  });

  it("refuses to stamp a cua binary without a unique, valid bundle-pin slot or with symlink/empty siblings", () => {
    const missing = groupWritableApp();
    writeFileSync(path.join(missing, "resources/native/cua"), "no slot here");
    expect(() => stampLinuxBundlePin(missing, "cua-spaces-app")).toThrow(/missing the Linux Keyvault bundle-pin slot/);

    const dup = groupWritableApp();
    writeFileSync(path.join(dup, "resources/native/cua"), Buffer.concat([unsealedPinSlot(), unsealedPinSlot()]));
    expect(() => stampLinuxBundlePin(dup, "cua-spaces-app")).toThrow(/more than one Linux Keyvault bundle-pin slot/);

    const empty = groupWritableApp();
    writeFileSync(path.join(empty, "resources/app.asar"), "");
    expect(() => stampLinuxBundlePin(empty, "cua-spaces-app")).toThrow(/must not be empty/);

    const sym = groupWritableApp();
    const target = path.join(sym, "real.asar");
    writeFileSync(target, "x");
    rmSync(path.join(sym, "resources/app.asar"));
    symlinkSync(target, path.join(sym, "resources/app.asar"));
    expect(() => stampLinuxBundlePin(sym, "cua-spaces-app")).toThrow(/expected a regular file/);
  });

  it("matches the Linux Keyvault bundle-pin constants in Rust", () => {
    const rust = readFileSync(path.join(repo, "libs/cua/crates/cua-keyvault/src/linux_appimage.rs"), "utf8");
    expect(PIN_MAGIC.length).toBe(32);
    expect(PIN_VERSION).toBe(1);
    expect(PIN_SLOT_SIZE).toBe(196);
    expect(rust).toContain(`b"${PIN_MAGIC.toString("ascii")}"`);
    expect(rust).toContain(`PIN_VERSION: u8 = ${PIN_VERSION}`);
    expect(rust).toContain(`assert_eq!(PIN_SLOT_SIZE, ${PIN_SLOT_SIZE})`);
  });

  it("refuses a Linux package without the static cua-spacesd next to cua", async () => {
    const root = groupWritableApp();
    rmSync(path.join(root, "resources/native/cua-spacesd-linux-x86_64"));
    const pack = { electronPlatformName: "linux", appOutDir: root, packager: { appInfo: { productFilename: "Cua Spaces" } } };
    await expect(config.afterPack({ ...pack, arch: 1 })).rejects.toThrow(/cua-spacesd-linux-x86_64/);
    // arm64 wants its own architecture's binary.
    writeFileSync(path.join(root, "resources/native/cua-spacesd-linux-x86_64"), "x");
    await expect(config.afterPack({ ...pack, arch: 3 })).rejects.toThrow(/cua-spacesd-linux-aarch64/);
  });

  it("describes the app in the desktop entry and the package, not the shell it is built with", () => {
    // electron-builder writes the description over an entry's own Comment.
    expect(config.linux.desktop.entry.Comment).toBeUndefined();
    expect(config.linux.description).not.toMatch(/electron/i);
  });
});

describe("the Windows install tree", () => {
  const dirs: string[] = [];
  afterEach(() => dirs.splice(0).forEach((d) => rmSync(d, { recursive: true, force: true })));

  function windowsApp(files: string[]): string {
    const root = mkdtempSync(path.join(tmpdir(), "cua-win-unpacked-"));
    dirs.push(root);
    const native = path.join(root, "resources", "native");
    mkdirSync(native, { recursive: true });
    for (const f of files) writeFileSync(path.join(native, f), "x");
    return root;
  }

  it("requires cua-netgw.exe beside cua.exe on both x64 and arm64", async () => {
    const packager = { appInfo: { productFilename: "Cua Spaces" }, signIf: async () => undefined };
    const x64 = ["cua_spaces_ffi.dll", "cua_node_runtime.node", "cua.exe", "cua-microvm-init"];
    await expect(config.afterPack({ electronPlatformName: "win32", arch: 1, appOutDir: windowsApp(x64), packager })).rejects.toThrow(/cua-netgw\.exe/);
    await expect(
      config.afterPack({ electronPlatformName: "win32", arch: 1, appOutDir: windowsApp([...x64, "cua-netgw.exe"]), packager }),
    ).resolves.toBeUndefined();

    const arm64 = ["cua_spaces_ffi.dll", "cua_node_runtime.node", "cua.exe"];
    await expect(config.afterPack({ electronPlatformName: "win32", arch: 3, appOutDir: windowsApp(arm64), packager })).rejects.toThrow(/cua-netgw\.exe/);
    await expect(
      config.afterPack({ electronPlatformName: "win32", arch: 3, appOutDir: windowsApp([...arm64, "cua-netgw.exe"]), packager }),
    ).resolves.toBeUndefined();
  });
});

describe("windowIconPath", () => {
  const base = { packaged: true, resourcesPath: "/opt/Cua Spaces/resources", devIconsDir: "/src/icons", exists: () => true };

  it("gives Linux windows the packaged icon", () => {
    expect(windowIconPath({ ...base, platform: "linux" })).toBe(path.join("/opt/Cua Spaces/resources", "tray", LINUX_WINDOW_ICON));
    expect(windowIconPath({ ...base, platform: "linux", packaged: false })).toBe(path.join("/src/icons", LINUX_WINDOW_ICON));
  });

  it("leaves Windows and macOS to the exe and the bundle, and skips a missing file", () => {
    expect(windowIconPath({ ...base, platform: "win32" })).toBeUndefined();
    expect(windowIconPath({ ...base, platform: "darwin" })).toBeUndefined();
    expect(windowIconPath({ ...base, platform: "linux", exists: () => false })).toBeUndefined();
  });
});
