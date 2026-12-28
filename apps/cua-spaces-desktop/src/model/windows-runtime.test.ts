// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { describe, expect, it } from "vitest";
import {
  ELEVATE_WSL_SETUP,
  WSL_SETUP_ARGS,
  WindowsRuntime,
  parseFeatures,
  parseSetupExit,
  parseVirtualization,
  setupFailedText,
  windowsRuntimeAdvice,
  type WindowsRuntimeFacts,
  type WindowsSystem,
} from "./windows-runtime";

const CLEAN: WindowsRuntimeFacts = {
  wslReady: false,
  virtualization: "on",
  restartPending: false,
  features: { editionId: null, virtualMachinePlatform: "unknown", hypervisorPlatform: "unknown", subsystemLinux: "unknown" },
};
const IDLE = { kind: "idle" } as const;

describe("windowsRuntimeAdvice", () => {
  it("offers one click of Linux support on a clean PC, never Docker Desktop", () => {
    const a = windowsRuntimeAdvice(CLEAN, IDLE);
    expect(a.reason).toMatch(/built-in Linux support \(WSL 2\)/);
    expect(a.fix).toMatchObject({ action: "setup-wsl", label: "Set up Linux support", busy: false, termsUrl: null });
    expect(a.fix?.note).toMatch(/administrator approval/);
    expect(JSON.stringify(a)).not.toMatch(/docker/i);
  });

  it("says virtualization is off and offers nothing to install", () => {
    const a = windowsRuntimeAdvice({ ...CLEAN, virtualization: "off" }, IDLE);
    expect(a.reason).toMatch(/virtualization is turned off/);
    expect(a.reason).toMatch(/another machine/);
    expect(a.fix).toBeNull();
  });

  it("asks for a restart after the setup, with no button, and says Cua Spaces carries on by itself", () => {
    const a = windowsRuntimeAdvice({ ...CLEAN, wslReady: true, restartPending: true }, IDLE);
    expect(a.reason).toMatch(/^Restart this PC/);
    expect(a.reason).toMatch(/opens again by itself/);
    expect(a.fix).toBeNull();
  });

  it("shows the setup running as a busy button", () => {
    const a = windowsRuntimeAdvice(CLEAN, { kind: "installing" });
    expect(a.fix).toMatchObject({ action: null, busy: true });
  });

  it("offers the setup again, with the reason, when it failed", () => {
    const a = windowsRuntimeAdvice(CLEAN, { kind: "failed", message: "boom" });
    expect(a.reason).toBe("boom");
    expect(a.fix?.action).toBe("setup-wsl");
  });

  it("offers the setup when WSL answers but Windows features are off", () => {
    const features = { ...CLEAN.features, virtualMachinePlatform: "disabled" as const };
    expect(windowsRuntimeAdvice({ ...CLEAN, wslReady: true, features }, IDLE).fix?.action).toBe("setup-wsl");
  });

  it("offers nothing once WSL 2 is ready: the built-in runtime takes over", () => {
    const a = windowsRuntimeAdvice({ ...CLEAN, wslReady: true }, IDLE);
    expect(a.fix).toBeNull();
  });
});

describe("parsers", () => {
  it("reads the virtualization answer", () => {
    expect(parseVirtualization("True|False")).toBe("on");
    expect(parseVirtualization("False|True")).toBe("on");
    expect(parseVirtualization("False|False")).toBe("off");
    expect(parseVirtualization("")).toBe("unknown");
  });

  it("reads the Windows features", () => {
    expect(parseFeatures('{"virtualMachinePlatform":2,"subsystemLinux":1,"editionId":"Core"}')).toMatchObject({
      virtualMachinePlatform: "disabled",
      subsystemLinux: "enabled",
      editionId: "Core",
    });
    expect(parseFeatures("nonsense").virtualMachinePlatform).toBe("unknown");
  });

  it("reads the elevated wsl.exe's exit code", () => {
    expect(parseSetupExit("exit:0\r\n")).toBe(0);
    expect(parseSetupExit("exit:3010\r\n")).toBe(3010);
    expect(parseSetupExit("exit:-1\n")).toBe(-1);
    expect(parseSetupExit("exit:\r\n")).toBeNull();
    expect(parseSetupExit("")).toBeNull();
  });

  it("turns on WSL 2 with no distribution and no Docker", () => {
    expect(WSL_SETUP_ARGS).toEqual(["--install", "--no-distribution", "--web-download"]);
    expect(ELEVATE_WSL_SETUP).not.toMatch(/docker/i);
  });

  it("elevates only Windows' own wsl.exe, by its full path, with fixed arguments", () => {
    expect(ELEVATE_WSL_SETUP.split("\n")).toEqual([
      "$ErrorActionPreference = 'Stop'",
      "$system = [Environment]::SystemDirectory",
      "$p = Start-Process -FilePath ([IO.Path]::Combine($system, 'wsl.exe')) -ArgumentList '--install','--no-distribution','--web-download' -WorkingDirectory $system -Verb RunAs -WindowStyle Hidden -Wait -PassThru",
      '"exit:$($p.ExitCode)"',
    ]);
    // No script, result file or folder the user can change (their environment included).
    expect(ELEVATE_WSL_SETUP).not.toMatch(/powershell|\.ps1|-File\b|ExecutionPolicy|Set-Content|Out-File|>|\$env:|temp/i);
  });

  it("words a declined prompt plainly", () => {
    expect(setupFailedText(new Error("cancelled"))).toMatch(/prompt was declined/);
    expect(setupFailedText(new Error("boom"))).toMatch(/wsl --install --no-distribution/);
  });
});

function fakeSystem(state: {
  wsl?: boolean;
  hv?: string;
  features?: string;
  rebootPending?: boolean;
  resumeEntry?: boolean;
  /** The elevated wsl.exe's exit code. */
  exit?: number;
  /** What the setup leaves behind, as Windows answers afterwards. */
  after?: { wsl?: boolean; rebootPending?: boolean };
  /** The prompt was declined, or the setup never started. */
  elevated?: { code: number; stderr?: string };
}) {
  const ran: string[] = [];
  const sys: WindowsSystem = {
    async powershell(script) {
      ran.push(script);
      if (script.includes("--version")) return { code: state.wsl ? 0 : 1, stdout: "", stderr: "" };
      if (script.includes("Win32_OptionalFeature")) return { code: 0, stdout: state.features ?? "{}", stderr: "" };
      if (script.includes("Win32_ComputerSystem")) return { code: 0, stdout: state.hv ?? "True|True", stderr: "" };
      if (script.includes("RebootPending")) return { code: 0, stdout: state.rebootPending ? "pending" : "clear", stderr: "" };
      if (script.includes("Get-ItemProperty") && script.includes("RunOnce")) return { code: 0, stdout: state.resumeEntry ? "wanted" : "no", stderr: "" };
      if (script.includes("RunOnce")) return { code: 0, stdout: "", stderr: "" };
      if (script.includes("-Verb RunAs")) {
        if (state.elevated) return { code: state.elevated.code, stdout: "", stderr: state.elevated.stderr ?? "" };
        Object.assign(state, state.after);
        return { code: 0, stdout: `exit:${state.exit ?? ""}\r\n`, stderr: "" };
      }
      return { code: 1, stdout: "", stderr: "unexpected" };
    },
    launch(path) {
      ran.push(`launch ${path}`);
    },
  };
  return { sys, ran };
}

const settle = () => new Promise((r) => setTimeout(r, 0));
const settleAll = async () => {
  for (let i = 0; i < 6; i++) await settle();
};

describe("WindowsRuntime", () => {
  it("reads WSL, virtualization, restart and features from the PC", async () => {
    const f = fakeSystem({ wsl: false, hv: "False|False", rebootPending: true, features: '{"virtualMachinePlatform":2}' });
    const facts = await new WindowsRuntime(f.sys).facts();
    expect(facts).toMatchObject({ wslReady: false, virtualization: "off", restartPending: true });
    expect(facts.features.virtualMachinePlatform).toBe("disabled");
  });

  it("sets WSL 2 up through one UAC prompt and is done when WSL answers", async () => {
    const f = fakeSystem({ exit: 0, after: { wsl: true } });
    const w = new WindowsRuntime(f.sys);
    expect((await w.advice()).fix?.action).toBe("setup-wsl");
    w.run("setup-wsl");
    await settleAll();
    const at = f.ran.findIndex((s) => s.includes("-Verb RunAs"));
    expect(f.ran.filter((s) => s.includes("-Verb RunAs"))).toEqual([ELEVATE_WSL_SETUP]);
    // Whether WSL answers is asked again afterwards, without elevation.
    expect(f.ran.slice(at + 1).some((s) => s.includes("wsl.exe --version"))).toBe(true);
    expect(f.ran.some((s) => /\.ps1|Set-Content|Out-File/i.test(s))).toBe(false);
    expect((await w.advice()).reason).toBe("Cua Spaces is preparing its local runtime.");
    expect(f.ran.some((s) => s.includes("New-ItemProperty"))).toBe(false);
    expect(f.ran.some((s) => s.startsWith("launch "))).toBe(false);
  });

  it("asks for a restart and registers Cua Spaces to open again when Windows turned features on", async () => {
    const f = fakeSystem({ exit: 0 });
    const w = new WindowsRuntime(f.sys, "C:\\Apps\\Cua Spaces.exe");
    w.run("setup-wsl");
    await settleAll();
    const a = await w.advice();
    expect(a.reason).toMatch(/^Restart this PC/);
    expect(a.fix).toBeNull();
    const resume = f.ran.find((s) => s.includes("New-ItemProperty"))!;
    expect(resume).toContain("CuaSpacesResume");
    expect(resume).toContain("C:\\Apps\\Cua Spaces.exe");
  });

  it("knows a restart is wanted only from its own setup, not from any pending update", async () => {
    // WSL answers `--version` once installed, before the Virtual Machine Platform has restarted.
    const idle = new WindowsRuntime(fakeSystem({ rebootPending: true }).sys);
    expect(await idle.restartWanted()).toBe(false);
    // The setup left its resume entry: still wanted after the app itself reopens.
    expect(await new WindowsRuntime(fakeSystem({ resumeEntry: true }).sys).restartWanted()).toBe(true);
    // And right after the setup asked, in this process.
    const f = fakeSystem({ exit: 0 });
    const w = new WindowsRuntime(f.sys);
    w.run("setup-wsl");
    await settleAll();
    expect(await w.restartWanted()).toBe(true);
    expect((await new WindowsRuntime(fakeSystem({ resumeEntry: true, wsl: true }).sys).advice()).reason).toMatch(/^Restart this PC/);
  });

  it("asks for a restart when the setup exits with the restart code", async () => {
    const f = fakeSystem({ exit: 3010, after: { wsl: true } });
    const w = new WindowsRuntime(f.sys);
    w.run("setup-wsl");
    await settleAll();
    expect((await w.advice()).reason).toMatch(/^Restart this PC/);
  });

  it("says so when the UAC prompt is declined, and offers the setup again", async () => {
    const f = fakeSystem({ elevated: { code: 1, stderr: "This command cannot be run due to the error: The operation was canceled by the user." } });
    const w = new WindowsRuntime(f.sys);
    w.run("setup-wsl");
    await settleAll();
    const a = await w.advice();
    expect(a.reason).toMatch(/prompt was declined/);
    expect(a.fix?.action).toBe("setup-wsl");
  });

  it("asks for a restart when Windows waits for one, whatever wsl.exe exited with", async () => {
    for (const exit of [0, 1]) {
      const w = new WindowsRuntime(fakeSystem({ exit, after: { wsl: true, rebootPending: true } }).sys);
      w.run("setup-wsl");
      await settleAll();
      expect(await w.restartWanted()).toBe(true);
    }
  });

  it("reports a failed setup instead of asking for a restart that would not help", async () => {
    for (const wsl of [false, true]) {
      const f = fakeSystem({ exit: -1, after: { wsl } });
      const w = new WindowsRuntime(f.sys);
      w.run("setup-wsl");
      await settleAll();
      const a = await w.advice();
      expect(a.reason).toMatch(/Windows reported error -1/);
      expect(a.fix?.action).toBe("setup-wsl");
      expect(f.ran.some((s) => s.includes("New-ItemProperty"))).toBe(false);
    }
  });

  it("reports a setup that gave no exit code", async () => {
    const f = fakeSystem({});
    const w = new WindowsRuntime(f.sys);
    w.run("setup-wsl");
    await settleAll();
    expect((await w.advice()).reason).toMatch(/Couldn't set up Linux support: the setup didn't finish/);
  });

  it("forgets the fix once a runtime answers", async () => {
    const f = fakeSystem({ elevated: { code: 1, stderr: "canceled by the user" } });
    const w = new WindowsRuntime(f.sys);
    w.run("setup-wsl");
    await settleAll();
    expect((await w.advice()).reason).toMatch(/declined/);
    w.settled();
    expect((await w.advice()).reason).not.toMatch(/declined/);
  });

  it("opens the Windows features dialog on request", async () => {
    const f = fakeSystem({});
    new WindowsRuntime(f.sys).run("open-windows-features");
    expect(f.ran).toContain("launch optionalfeatures.exe");
  });
});
