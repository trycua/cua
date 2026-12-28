// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * Settings tabs keep their place: some are long (General, Connections and
 * Advanced scroll at 1000 px), while Account and About fit without scrolling.
 * The page's scrollbar must not take width from the column on one tab and not
 * the other, or the tab bar and content jump sideways when you switch.
 */

import type { Page } from "@playwright/test";

import { expect, test } from "./host";

const ROOT_HEIGHT = 1000;
const READY_TIMEOUT = 15_000;

const TABS = [
  {
    label: "Account",
    path: "/settings",
    panel: '[data-settings-tab="account"]',
    ready: ["[data-relay-usage]"],
  },
  {
    label: "General",
    path: "/settings/general",
    panel: '[data-settings-tab="general"]',
    ready: ['[data-setting-row="telemetry"]', '[data-setting-row="launch-at-login"]', '[data-settings-group="repo-cache"]', "[data-default-space-group]"],
  },
  {
    label: "Connections",
    path: "/settings/connections",
    panel: '[data-settings-tab="connections"]',
    ready: ["[data-connectors-redesign]", "[data-connectors-github]"],
  },
  {
    label: "Advanced",
    path: "/settings/advanced",
    panel: '[data-settings-tab="advanced"]',
    ready: ["[data-self-hosting]"],
  },
  {
    label: "About",
    path: "/settings/about",
    panel: "[data-about]",
    ready: ["[data-about-welcome]"],
  },
] as const;

type Edges = { heading: number; nav: number; content: number; scrollHeight: number; clientHeight: number; scrolls: boolean };

const normalizePath = (pathname: string) => pathname.replace(/\/+$/, "") || "/";

/** Wait for the active tab's panel to occupy the outlet slot and for its edges and height to hold steady across two polls. */
async function measureSettledTab(page: Page, panelSelector: string): Promise<Edges> {
  await page.evaluate(() => document.fonts?.ready);
  let previous: string | null = null;
  let settled: Edges | null = null;
  await expect
    .poll(
      async () => {
        const snapshot = await page.evaluate((selector) => {
          const nav = document.querySelector('nav[aria-label="Settings"]');
          const scroller = nav?.closest(".scroll-y-stable");
          const heading = document.querySelector("h1");
          const first = nav?.nextElementSibling ?? null;
          if (!nav || !scroller || !heading || !first || !first.matches(selector)) return null;
          if (scroller.clientHeight <= 0 || scroller.querySelector('[aria-busy="true"]')) return null;
          const firstRect = first.getBoundingClientRect();
          if (firstRect.height <= 0) return null;
          const inner = scroller.firstElementChild;
          return {
            heading: heading.getBoundingClientRect().left,
            nav: nav.getBoundingClientRect().left,
            content: firstRect.left,
            scrollHeight: scroller.scrollHeight,
            clientHeight: scroller.clientHeight,
            innerHeight: inner ? inner.getBoundingClientRect().height : scroller.scrollHeight,
            scrolls: scroller.scrollHeight > scroller.clientHeight,
          };
        }, panelSelector);
        if (!snapshot) {
          previous = null;
          return false;
        }
        const key = JSON.stringify(snapshot);
        const stable = key === previous;
        previous = key;
        if (stable) {
          const { innerHeight: _, ...edges } = snapshot;
          settled = edges;
        }
        return stable;
      },
      { message: `Settings tab ${panelSelector} layout did not settle`, intervals: [50, 100, 100, 200], timeout: READY_TIMEOUT },
    )
    .toBe(true);
  return settled!;
}

// A window height that fits Account and About while General, Connections and Advanced scroll; a Settings tab bar and heading to measure.
test.use({
  viewport: { width: 1100, height: 1100 },
  // Headless Chromium hides scrollbars by default; a Mac window with a mouse
  // (or "always show scrollbars") shows them, and they take width.
  launchOptions: { ignoreDefaultArgs: ["--hide-scrollbars"] },
});

test("Settings: the heading, tab bar and content keep their left edge across tabs", async ({ page }) => {
  await page.goto("/settings?bridge=demo&parity");
  // The window's own size is the host's (the Electron window ignores the viewport): fix the page's height here.
  await page.addStyleTag({
    content: `html, body, #root { height: ${ROOT_HEIGHT}px !important; max-height: ${ROOT_HEIGHT}px !important; overflow: hidden !important; }`,
  });
  const nav = page.getByRole("tablist", { name: "Settings" });
  await nav.waitFor();
  const scroller = page.locator(".scroll-y-stable").filter({ has: nav });
  await expect.poll(() => page.evaluate(() => document.getElementById("root")?.clientHeight)).toBe(ROOT_HEIGHT);

  const edges: Record<string, Edges> = {};
  for (const { label, path, panel, ready } of TABS) {
    // Clicking a tab updates location.pathname and aria-selected before the
    // code-split route swaps into <Outlet />, and each tab loads its own host
    // data asynchronously, so wait for the route, active panel and sections.
    const tab = nav.getByRole("tab", { name: label, exact: true });
    await tab.click();
    await expect(tab).toHaveAttribute("aria-selected", "true");
    await expect(page).toHaveURL((url) => normalizePath(url.pathname) === path);
    const panelEl = page.locator(panel);
    await expect(panelEl).toBeVisible({ timeout: READY_TIMEOUT });
    for (const selector of ready) {
      await expect(panelEl.locator(selector)).toBeVisible({ timeout: READY_TIMEOUT });
    }
    await expect(scroller.locator('[aria-busy="true"]')).toHaveCount(0, { timeout: READY_TIMEOUT });
    await expect(page.locator(`${panel} > [aria-hidden="true"]`)).toHaveCount(0, { timeout: READY_TIMEOUT });
    edges[label] = await measureSettledTab(page, panel);
  }

  // The test only means something if the tabs differ in length.
  const scrolling = Object.values(edges).map((e) => e.scrolls);
  const summary = Object.entries(edges)
    .map(([label, e]) => `${label}: ${e.scrolls} (${e.scrollHeight}/${e.clientHeight})`)
    .join(", ");
  expect(scrolling, summary).toContain(true);
  expect(scrolling, summary).toContain(false);

  const base = edges.Account!;
  expect(base.content, "Account").toBeGreaterThanOrEqual(0);
  for (const { label } of TABS) {
    const e = edges[label]!;
    expect({ heading: e.heading, nav: e.nav }, label).toEqual({ heading: base.heading, nav: base.nav });
    expect(e.content, label).toBe(base.content);
  }
});
