// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// What an upgrade or an uninstall leaves: the daemon stopped before files
// are replaced, launch at login, the app's own CLI copy and the host service
// removed with the app, the user's data kept; and an AppImage's daemon runs from a copy, so
// it does not keep the AppImage mounted.
import { chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("electron", () => ({ app: { isPackaged: true }, shell: {} }));

const { appImageCua, appImageDaemonRoot } = await import("../src/model/appimage-cua");
const { WINDOWS_APP_KEY, cliRecordArgs, recordCliInstall } = await import("../src/model/environment");
const { WINDOWS_RUN_NAME } = await import("../src/login-item");

const require = createRequire(import.meta.url);
const config = require("../electron-builder.config.cjs");
const root = path.join(import.meta.dirname, "..");
const nsh = readFileSync(path.join(root, "packaging/installer.nsh"), "utf8");

/** The body of an NSIS macro in the include. */
const macro = (name: string) => {
  const match = new RegExp(`!macro ${name}\\n([\\s\\S]*?)!macroend`).exec(nsh);
  if (!match) throw new Error(`no macro ${name}`);
  return match[1]!;
};

describe("the Windows installer and uninstaller", () => {
  it("include packaging/installer.nsh", () => {
    expect(config.nsis.include).toBe("packaging/installer.nsh");
  });

  it("stop the daemon after the app is closed and before any file is written or removed", () => {
    // CHECK_APP_RUNNING runs in the installer's section before the old
    // version's uninstaller and the new files, and in the uninstaller's init.
    expect(
      macro("customCheckAppRunning")
        .trim()
        .split("\n")
        .map((l) => l.trim()),
    ).toEqual(["!insertmacro IS_POWERSHELL_AVAILABLE", "!insertmacro _CHECK_APP_RUNNING", "!insertmacro stopCuaDaemon"]);
    const stop = macro("stopCuaDaemon");
    expect(stop).toContain(`"$INSTDIR\\resources\\native\\cua.exe" daemon stop`);
    expect(stop).toContain("StartsWith('$INSTDIR\\'");
  });

  it("rely on electron-builder's own check, as the pinned templates define it", () => {
    const appBuilder = path.dirname(require.resolve("app-builder-lib/package.json", { paths: [require.resolve("electron-builder")] }));
    const templates = path.join(appBuilder, "templates", "nsis");
    const check = readFileSync(path.join(templates, "include", "allowOnlyOneInstallerInstance.nsh"), "utf8");
    for (const m of ["!macro _CHECK_APP_RUNNING", "!macro IS_POWERSHELL_AVAILABLE", "!insertmacro customCheckAppRunning"]) expect(check).toContain(m);
    // With a customCheckAppRunning these are left to the include.
    expect(check).toMatch(/!ifmacrondef customCheckAppRunning\s+!include "getProcessInfo.nsh"\s+Var pid\s+!endif/);
    expect(nsh).toContain('!include "getProcessInfo.nsh"\nVar pid');
    const installSection = readFileSync(path.join(templates, "installSection.nsh"), "utf8");
    const order = ["CHECK_APP_RUNNING", "uninstallOldVersion", "installApplicationFiles"].map((m) => installSection.indexOf(`!insertmacro ${m}`));
    expect(order.every((i) => i >= 0)).toBe(true);
    expect([...order].sort((a, b) => a - b)).toEqual(order);
    expect(readFileSync(path.join(templates, "uninstaller.nsh"), "utf8")).toContain("call un.checkAppRunning");
  });

  it("remove launch at login and the app's own CLI on uninstall, not on upgrade, and keep the user's data", () => {
    const un = macro("customUnInstall");
    expect(un.trim().startsWith("${ifNot} ${isUpdated}")).toBe(true);
    expect(un).toContain(`"Software\\Microsoft\\Windows\\CurrentVersion\\Run" "\${CUA_SPACES_RUN_NAME}"`);
    expect(un).toContain(`StartupApproved\\Run" "\${CUA_SPACES_RUN_NAME}"`);
    expect(nsh).toContain(`!define CUA_SPACES_RUN_NAME "${WINDOWS_RUN_NAME}"`);
    expect(`HKCU\\${/!define CUA_SPACES_KEY "([^"]+)"/.exec(nsh)![1]}`).toBe(WINDOWS_APP_KEY);
    expect(macro("removeAppCli")).toContain('ReadRegStr $0 HKCU "${CUA_SPACES_KEY}" "CliInstalled"');
    // Of the user's files, only the host service's own folder goes.
    const code = nsh
      .split("\n")
      .filter((l) => !l.trim().startsWith(";"))
      .join("\n");
    const home = code
      .split("\n")
      .filter((l) => /[\\/]\.cua\b|\$APPDATA|\$PROFILE|RMDir \/r/.test(l))
      .map((l) => l.trim());
    expect(home).toEqual(['RMDir /r "$PROFILE\\.cua\\host"', '${IfNot} ${FileExists} "$PROFILE\\.cua\\host\\*.*"']);
  });

  it("turn off unattended access on uninstall, not on upgrade (CUA-1740)", () => {
    const un = macro("customUnInstall")
      .trim()
      .split("\n")
      .map((l) => l.trim());
    // Inside the ${ifNot} ${isUpdated} block: an upgrade keeps the host running.
    expect(un[0]).toBe("${ifNot} ${isUpdated}");
    expect(un.indexOf("!insertmacro removeHostService")).toBeGreaterThan(0);
    expect(un.indexOf("!insertmacro removeHostService")).toBeLessThan(un.lastIndexOf("${endIf}"));

    const host = macro("removeHostService");
    // The removal the .deb uses: unregister from the relay, delete the task, remove ~/.cua/host.
    expect(host).toContain(`"$INSTDIR\\resources\\native\\cua.exe" host remove --force --uninstalling`);
    // Bounded, and its result is popped and ignored: an offline relay never blocks the uninstall.
    expect(host).toMatch(/nsExec::Exec \/TIMEOUT=\d+ '"\$INSTDIR\\resources\\native\\cua\.exe" host remove/);
    expect(host).not.toMatch(/Abort|Quit|MessageBox/);
    // cua may start the daemon to turn provided Spaces off: stopped again before files go.
    expect(host.indexOf("host remove")).toBeLessThan(host.indexOf("!insertmacro stopCuaDaemon"));
    // The fallback for what cua could not reach.
    expect(host).toContain('/End /TN "${CUA_HOST_TASK}"');
    expect(host).toContain('/Delete /TN "${CUA_HOST_TASK}" /F');
    expect(host).toContain('DeleteRegValue HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Run" "${CUA_HOST_RUN_NAME}"');
    expect(host).toContain("\\host\\bin\\cua-spacesd.exe");
    expect(host.trim().split("\n").at(-1)!.trim()).toBe("!insertmacro removeHostFolder");
  });

  it("leave no driver.log behind: stop the process tree that holds it, then remove ~/.cua/host until it is gone (CUA-1749)", () => {
    // cua-host runs the driver as `conhost --headless cmd.exe /d /c … cua-spacesd.exe … >> driver.log`:
    // cmd.exe holds the log open, so it and its children are killed by command line, not only the driver.
    const service = readFileSync(path.join(root, "../../libs/cua/crates/cua-host/src/service.rs"), "utf8");
    expect(service).toContain(`format!("{system_root}\\\\System32\\\\cmd.exe")`);
    const host = macro("removeHostService");
    const kill = host.split("\n").find((l) => l.includes("Win32_Process"))!;
    expect(kill).toContain("$$_.CommandLine -like '*\\host\\driver.log*'");
    expect(kill).toContain("$$_.CommandLine -like '*\\host\\bin\\cua-spacesd.exe*'");
    expect(kill).toContain("taskkill.exe /T /F /PID");
    expect(kill).toContain("$$_.ProcessId -ne $$PID");
    // Stopped and waited for (bounded) until none is left, before the folder goes.
    expect(kill).toMatch(/for \(\$\$i = 0; \$\$i -lt \d+;/);
    expect(kill).toContain("if (-not $$h) { break }");
    expect(kill).toContain("Start-Sleep");
    // Killed after the task is ended and deleted (so it cannot restart), before the folder goes.
    expect(host.indexOf("/Delete /TN")).toBeLessThan(host.indexOf(kill));
    expect(host.indexOf(kill)).toBeLessThan(host.indexOf("!insertmacro removeHostFolder"));

    // The folder is removed again until it is gone, bounded (Windows frees a killed process's files late).
    const folder = macro("removeHostFolder")
      .trim()
      .split("\n")
      .map((l) => l.trim());
    expect(folder).toEqual([
      "StrCpy $1 0",
      "${Do}",
      "Sleep 500",
      'RMDir /r "$PROFILE\\.cua\\host"',
      '${IfNot} ${FileExists} "$PROFILE\\.cua\\host\\*.*"',
      "${Break}",
      "${EndIf}",
      "IntOp $1 $1 + 1",
      "${LoopUntil} $1 >= 20",
    ]);
  });

  it("name the task and logon entry cua-host creates", () => {
    const service = readFileSync(path.join(root, "../../libs/cua/crates/cua-host/src/service.rs"), "utf8");
    const task = /!define CUA_HOST_TASK "([^"]+)"/.exec(nsh)![1]!;
    const run = /!define CUA_HOST_RUN_NAME "([^"]+)"/.exec(nsh)![1]!;
    expect(service).toContain(`pub const WINDOWS_TASK_NAME: &str = "${task.replaceAll("\\", "\\\\")}";`);
    expect(service).toContain(`pub const WINDOWS_RUN_VALUE: &str = "${run}";`);
  });
});

describe("the CLI the app puts on PATH", () => {
  it("is recorded on Windows, with the PATH entry only when the app added it", async () => {
    const target = "C:\\Users\\me\\AppData\\Local\\Programs\\cua\\bin\\cua.exe";
    const calls: string[][] = [];
    await recordCliInstall(target, true, "win32", async (args) => void calls.push(args));
    expect(calls).toEqual([
      ["add", WINDOWS_APP_KEY, "/v", "CliInstalled", "/t", "REG_SZ", "/d", target, "/f"],
      ["add", WINDOWS_APP_KEY, "/v", "CliPathAdded", "/t", "REG_SZ", "/d", "C:\\Users\\me\\AppData\\Local\\Programs\\cua\\bin", "/f"],
    ]);
    expect(cliRecordArgs(target, false)).toHaveLength(1);
  });

  it("is not recorded elsewhere (the .deb's is a link into the app)", async () => {
    const calls: string[][] = [];
    await recordCliInstall("/home/me/.local/bin/cua", true, "linux", async (args) => void calls.push(args));
    expect(calls).toEqual([]);
  });
});

describe("an AppImage's daemon", () => {
  const dirs: string[] = [];
  afterEach(() => dirs.splice(0).forEach((d) => rmSync(d, { recursive: true, force: true })));
  const scratch = () => {
    const d = mkdtempSync(path.join(tmpdir(), "cua-appimage-"));
    dirs.push(d);
    return d;
  };

  it("lives in the user's data folder", () => {
    expect(appImageDaemonRoot({ XDG_DATA_HOME: "/x/data" })).toBe(path.join("/x/data", "cua-spaces", "daemon"));
  });

  it("runs from a copy out of the mount, one per build, the others removed", () => {
    const dir = scratch();
    const mount = path.join(dir, "mount");
    mkdirSync(mount);
    const bundled = path.join(mount, "cua");
    writeFileSync(bundled, "build one");
    const daemons = path.join(dir, "daemon");
    mkdirSync(path.join(daemons, "0.7.1-1-1"), { recursive: true });

    const copy = appImageCua(bundled, daemons, "0.7.2");
    expect(path.dirname(path.dirname(copy))).toBe(daemons);
    expect(readFileSync(copy, "utf8")).toBe("build one");
    expect(statSync(copy).mode & 0o777).toBe(0o755);
    expect(existsSync(path.join(daemons, "0.7.1-1-1"))).toBe(false);
    // The same build again uses the copy it made.
    expect(appImageCua(bundled, daemons, "0.7.2")).toBe(copy);

    writeFileSync(bundled, "build two, longer");
    const next = appImageCua(bundled, daemons, "0.7.2");
    expect(next).not.toBe(copy);
    expect(readFileSync(next, "utf8")).toBe("build two, longer");
    expect(existsSync(path.dirname(copy))).toBe(false);
  });

  it("replaces a tampered same-size copy or symlink and keeps the daemon directory 0700", () => {
    const dir = scratch();
    const mount = path.join(dir, "mount");
    mkdirSync(mount);
    const bundled = path.join(mount, "cua");
    writeFileSync(bundled, "build one");
    const daemons = path.join(dir, "daemon");

    const copy = appImageCua(bundled, daemons, "0.7.2");
    expect(statSync(daemons).mode & 0o777).toBe(0o700);
    expect(statSync(path.dirname(copy)).mode & 0o777).toBe(0o700);

    // Tamper with the exact same byte length and loosen the directory mode.
    writeFileSync(copy, "EVIL! ONE");
    chmodSync(path.dirname(copy), 0o755);
    expect(appImageCua(bundled, daemons, "0.7.2")).toBe(copy);
    expect(readFileSync(copy, "utf8")).toBe("build one");
    expect(statSync(path.dirname(copy)).mode & 0o777).toBe(0o700);

    // Replace the copy with a symlink to a same-size decoy: the symlink is
    // replaced atomically without modifying the decoy target.
    const decoy = path.join(dir, "decoy");
    writeFileSync(decoy, "DECOY ONE");
    rmSync(copy);
    symlinkSync(decoy, copy);
    expect(appImageCua(bundled, daemons, "0.7.2")).toBe(copy);
    expect(lstatSync(copy).isSymbolicLink()).toBe(false);
    expect(readFileSync(copy, "utf8")).toBe("build one");
    expect(readFileSync(decoy, "utf8")).toBe("DECOY ONE");
  });

  it("tightens permissions of a reused copy back to 0755 and leaves no partial files", () => {
    const dir = scratch();
    const mount = path.join(dir, "mount");
    mkdirSync(mount);
    const bundled = path.join(mount, "cua");
    writeFileSync(bundled, "build one");
    const daemons = path.join(dir, "daemon");

    const copy = appImageCua(bundled, daemons, "0.7.2");
    for (const badMode of [0o775, 0o644]) {
      chmodSync(copy, badMode);
      expect(appImageCua(bundled, daemons, "0.7.2")).toBe(copy);
      expect(statSync(copy).mode & 0o777).toBe(0o755);
      expect(readFileSync(copy, "utf8")).toBe("build one");
      expect(readdirSync(path.dirname(copy))).toEqual(["cua"]);
    }
  });

  it("runs from the mount when no copy can be made", () => {
    const dir = scratch();
    const bundled = path.join(dir, "cua");
    writeFileSync(bundled, "x");
    const blocked = path.join(dir, "file");
    writeFileSync(blocked, "");
    vi.spyOn(console, "warn").mockImplementation(() => {});
    expect(appImageCua(bundled, path.join(blocked, "daemon"), "0.7.2")).toBe(bundled);
  });
});
