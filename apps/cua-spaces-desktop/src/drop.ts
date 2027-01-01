// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The preload's part of the drop well (bridge/files.ts): a request for
// `spaces.droppedFiles` carries the last drop's paths, as the preload read
// them from the drop, in place of anything the page sent. No Electron here.

export function withDroppedPaths(request: unknown, paths: readonly string[]): unknown {
  const r = request as { method?: unknown; args?: unknown } | null;
  if (!r || typeof r !== "object" || r.method !== "spaces.droppedFiles") return request;
  const args = r.args && typeof r.args === "object" && !Array.isArray(r.args) ? (r.args as Record<string, unknown>) : {};
  return { ...r, args: { ...args, paths: [...paths] } };
}

/**
 * Whether a bridge request reads the last drop's paths. The preload clears
 * the paths after such a request, so the drop goes out once, as the notch
 * drop does (`FileOffers.takeNotchDrop`): a later request without a new
 * drop never re-offers a stale path from an earlier one.
 */
export function consumesDroppedPaths(request: unknown): boolean {
  return !!request && typeof request === "object" && (request as { method?: unknown }).method === "spaces.droppedFiles";
}
