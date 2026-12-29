// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { jobOfSpace } from "@/lib/job-space";
import { SpaceIcon } from "./gpu-icon";

describe("a child Space's icon", () => {
  it("draws the dual-fan card for a GPU job", () => {
    const { container } = render(<SpaceIcon os="linux" gpu={jobOfSpace({ jobName: "logo-grower", jobGpu: true })?.gpu} />);
    const svg = container.querySelector("svg[data-gpu-icon]");
    expect(svg).not.toBeNull();
    expect(svg?.getAttribute("aria-label")).toBe("GPU");
  });

  it("keeps the OS logo for a job without a GPU and for any other Space", () => {
    const job = render(<SpaceIcon os="linux" gpu={jobOfSpace({ jobName: "logo-grower" })?.gpu} />);
    expect(job.container.querySelector("svg[data-gpu-icon]")).toBeNull();
    expect(job.container.querySelector("svg")?.getAttribute("aria-label")).toBe("Linux");
    const plain = render(<SpaceIcon os="macos" />);
    expect(plain.container.querySelector("svg")?.getAttribute("aria-label")).toBe("macOS");
  });
});
