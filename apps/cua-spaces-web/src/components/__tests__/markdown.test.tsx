// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { cleanup, render } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";

import { Markdown } from "@/components/markdown";

afterEach(cleanup);

it("shows a command block under a numbered step with its lines", () => {
  const { container } = render(<Markdown text={"1. Install:\n   ```bash\n   cd app\n   pnpm install\n   ```\n2. Start it."} />);
  expect(container.querySelector("li pre")?.textContent).toBe("cd app\npnpm install");
  expect([...container.querySelectorAll("ol > li")].map((li) => li.querySelector("p")?.textContent ?? li.textContent)).toEqual(["Install:", "Start it."]);
});

it("shows a nested list inside its item", () => {
  const { container } = render(<Markdown text={"- a\n  - b\n- c"} />);
  expect(container.querySelector("li > ul > li")?.textContent).toBe("b");
  expect(container.querySelectorAll(".markdown > ul > li")).toHaveLength(2);
});
