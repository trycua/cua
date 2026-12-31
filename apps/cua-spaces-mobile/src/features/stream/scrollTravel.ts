// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/** The points in one wheel line, as the computer counts them. */
export const LINE_POINTS = 40;

export interface ScrollTravel {
  /** The fingers touched down: what was left of the scroll before is not part of this one. */
  begin(): void;
  /** The fingers moved. The scroll that is due now, or null while they have not yet covered a line. */
  move(changeX: number, changeY: number): { dx: number; dy: number } | null;
}

/**
 * The way two fingers went, as whole wheel lines. The computer rounds each scroll it is sent to lines by itself: one of a
 * few points is no line on Linux, and on a Mac or PC a whole one, downwards when it is nothing. So the few points of each
 * touch event add up here, and only full lines leave the phone. The content follows the fingers.
 */
export function createScrollTravel(): ScrollTravel {
  let x = 0;
  let y = 0;
  // Adding 0 turns -0 into 0.
  const lines = (points: number) => Math.trunc(points / LINE_POINTS) * LINE_POINTS + 0;
  return {
    begin() {
      x = 0;
      y = 0;
    },
    move(changeX, changeY) {
      x -= changeX;
      y -= changeY;
      const dx = lines(x);
      const dy = lines(y);
      x -= dx;
      y -= dy;
      return dx || dy ? { dx, dy } : null;
    },
  };
}
