// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { afterEach, describe, expect, it } from "vitest";

import { ENGLISH_FILES } from "./english-files";
import { changeLocale, currentLocale, LANGUAGES, NAMESPACES, t, tMsg } from "./index";
import { detectLocale } from "./languages";
import { savedLocaleChoice, setLocaleChoice } from "./preference";
import { thisComputerLabel, thisComputerText } from "@/lib/host-labels";
import { relativeTime } from "@/lib/utils";

afterEach(async () => {
  await setLocaleChoice("system");
  await changeLocale("en");
});

describe("t", () => {
  it("finds a key in its area's file and fills ICU variables", () => {
    expect(t("settings.general.language")).toBe("Language");
    expect(t("settings.general.language_system", { language: "English" })).toBe("System (English)");
    expect(tMsg({ code: "spaces.status.stopped_reason", vars: { reason: "no disk" } })).toBe("Stopped: no disk");
  });

  it("shows an unknown key as it is", () => {
    expect(t("nowhere.at.all")).toBe("nowhere.at.all");
  });

  it("switches to pseudo-localized English and back, live", async () => {
    await changeLocale("pseudo");
    expect(currentLocale()).toBe("pseudo");
    expect(t("settings.general.language")).toMatch(/^\[Ļáñĝûáĝé ·+\]$/);
    expect(document.documentElement.lang).toBe("en-XA");
    await changeLocale("en");
    expect(t("settings.general.language")).toBe("Language");
    expect(document.documentElement.lang).toBe("en");
  });

  it("switches to zh-Hans and formats ICU messages, live", async () => {
    expect(detectLocale(null, ["zh-CN"], LANGUAGES)).toBe("en");
    expect(detectLocale("zh-Hans", ["en-US"], LANGUAGES)).toBe("zh-Hans");
    await setLocaleChoice("zh-Hans");
    expect(savedLocaleChoice()).toBe("zh-Hans");
    expect(currentLocale()).toBe("zh-Hans");
    expect(document.documentElement.lang).toBe("zh-Hans");
    expect(t("settings.general.language")).toBe("语言");
    expect(t("settings.general.language_system", { language: "简体中文" })).toBe("跟随系统（简体中文）");
    expect(tMsg({ code: "spaces.status.stopped_reason", vars: { reason: "磁盘空间不足" } })).toBe("已停止：磁盘空间不足");
    expect(t("home.sections.turn_failed", { state: "on", name: "Linux" })).toBe("无法开启 Linux");
    expect(t("home.sections.turn_failed", { state: "off", name: "Linux" })).toBe("无法关闭 Linux");
    expect(t("shell.update.restart_description", { count: 1 })).toContain("将其停止");
    expect(t("shell.update.restart_description", { count: 3 })).toContain("将它们停止");
    expect(t("home.where.ready_in", { kind: "linux", time: "2 分钟", size: "455 MB" })).toBe("适合代码和测试。预计 2 分钟 就绪（455 MB）。");
    expect(t("home.where.ready_in", { kind: "macos", time: "3 分钟", size: "none" })).toBe("适合 Mac 应用和 Safari。预计 3 分钟 就绪。");
    expect(t("home.pool.line_online", { count: 2 })).toBe("当前有 2 台在线。");
    expect(t("home.pool.line_free", { count: 2, cores: t("home.pool.cores", { count: 21 }), memory: "50 GB" })).toBe(
      "当前有 2 台在线，有 21 个核心和 50 GB 空闲可用于新作业。",
    );
    expect(t("home.task.imported_detail", { name: "Claude", ago: t("home.pick_up.ago_now") })).toBe("Claude，上次使用：刚刚");
    expect(thisComputerLabel("MacIntel")).toBe("这台 Mac");
    expect(thisComputerText("Win32")).toBe("这台 PC");
    expect(relativeTime(100_000, 100_000)).toBe("刚刚");
    expect(relativeTime(100_000 - 5 * 60_000, 100_000)).toBe("5分钟前");
    await setLocaleChoice("system");
    expect(savedLocaleChoice()).toBe("system");
    expect(t("settings.general.language")).toBe("Language");
    expect(document.documentElement.lang).toBe("en");
  });
});

describe("english-files", () => {
  it("lists every English catalog file, for code that runs outside Vite", () => {
    expect(
      Object.keys(ENGLISH_FILES)
        .map((p) => /([^/]+)\.json$/.exec(p)![1])
        .sort(),
    ).toEqual([...NAMESPACES]);
  });
});
