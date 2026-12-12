// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Guards live locale switching under React Compiler memoization: components
// compiled with babel-plugin-react-compiler must re-render with zh-Hans words
// when changeLocale("zh-Hans") runs, without staying stuck on English.

import { act, cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { WelcomeScreen } from "@/components/first-run-new/first-run-new";
import { PrepareLine } from "@/components/prepare/prepare-line";
import { CopyButton } from "@/components/prompt-line";
import { WorkingFor } from "@/components/space-thread/live-row";
import { changeLocale } from "./index";
import { leavesLine } from "@/lib/host-labels";

afterEach(async () => {
  cleanup();
  await changeLocale("en");
});

describe("live locale switching under React Compiler", () => {
  it("re-renders WelcomeScreen, WorkingFor, CopyButton and PrepareLine live when switching en -> zh-Hans -> en", async () => {
    const fixedNow = () => 65_000;
    const { container } = render(
      <div>
        <WelcomeScreen onAdd={() => {}} />
        <WorkingFor sinceMs={0} now={fixedNow} />
        <CopyButton text="hello" label="Copy" />
        <PrepareLine view={{ phase: "failed", title: "", line: null, steps: [], queued: [], composerHint: null, action: null }} />
      </div>,
    );

    expect(container.textContent).toContain("Add this computer");
    expect(container.textContent).toContain("Working for 1m 05s");
    expect(container.textContent).toContain("Copy");
    expect(container.textContent).toContain("Preparing stopped");
    expect(leavesLine("191 KB leaves this Mac", "win32")).toBe("191 KB leaves this PC");

    await act(async () => {
      await changeLocale("zh-Hans");
    });

    expect(container.textContent).toContain("添加这台电脑");
    expect(container.textContent).toContain("你的电脑由你的团队和智能体共享");
    expect(container.textContent).toContain("已运行 1分 05秒");
    expect(container.textContent).toContain("复制");
    expect(container.textContent).toContain("准备已停止");
    expect(leavesLine("191 KB leaves this Mac", "darwin")).toBe("191 KB 将离开这台 Mac");
    expect(leavesLine("191 KB leaves this Mac", "win32")).toBe("191 KB 将离开这台 PC");

    await act(async () => {
      await changeLocale("en");
    });

    expect(container.textContent).toContain("Add this computer");
    expect(container.textContent).toContain("Working for 1m 05s");
  });
});
