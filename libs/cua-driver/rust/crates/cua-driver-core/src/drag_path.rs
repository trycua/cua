// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The points of a straight drag, the same on every OS. Adapters map them to
//! their own pixels and send them.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DragPath {
    from: (f64, f64),
    to: (f64, f64),
    steps: usize,
    /// How far the pointer moves before the OS calls it a drag.
    slop: (f64, f64),
}

impl DragPath {
    pub fn new(from: impl Into<(f64, f64)>, to: impl Into<(f64, f64)>, steps: usize) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            steps: steps.max(1),
            slop: (0.0, 0.0),
        }
    }

    /// Leave the rectangle of `slop` around the press with the first move, so
    /// that the target starts dragging from where it was pressed.
    pub fn past(mut self, slop: (f64, f64)) -> Self {
        self.slop = slop;
        self
    }

    /// The point `part` of the way along, from 0 to 1.
    pub fn at(&self, part: f64) -> (f64, f64) {
        if part >= 1.0 {
            return self.to;
        }
        let along = |from: f64, to: f64| from + (to - from) * part;
        (along(self.from.0, self.to.0), along(self.from.1, self.to.1))
    }

    /// The part of the way that just leaves the slop, if one step does not.
    fn lead(&self) -> Option<f64> {
        let far = (self.to.0 - self.from.0, self.to.1 - self.from.1);
        let step = 1.0 / self.steps as f64;
        let outside = |part: f64| {
            (far.0 * part).round().abs() > self.slop.0 || (far.1 * part).round().abs() > self.slop.1
        };
        if self.slop == (0.0, 0.0) || outside(step) {
            return None;
        }
        [(far.0, self.slop.0), (far.1, self.slop.1)]
            .into_iter()
            .filter(|(delta, _)| *delta != 0.0)
            .map(|(delta, slop)| (slop + 1.0) / delta.abs())
            .min_by(f64::total_cmp)
            .filter(|lead| *lead < 1.0)
    }

    /// Every point after the press. The last one is the end itself.
    pub fn points(self) -> impl Iterator<Item = (f64, f64)> {
        let lead = self.lead();
        let steps = (1..=self.steps)
            .map(move |step| step as f64 / self.steps as f64)
            .filter(move |part| lead.is_none_or(|lead| *part > lead));
        lead.into_iter().chain(steps).map(move |part| self.at(part))
    }

    /// The time between two points of a drag that takes `duration`.
    pub fn pause(&self, duration: Duration) -> Duration {
        duration / self.steps as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(path: DragPath) -> Vec<(f64, f64)> {
        path.points().collect()
    }

    #[test]
    fn a_drag_moves_in_equal_steps_and_ends_on_the_drop() {
        let path = DragPath::new((0.0, 0.0), (100.0, -10.0), 4);
        let expected = [(25.0, -2.5), (50.0, -5.0), (75.0, -7.5), (100.0, -10.0)];
        assert_eq!(points(path), expected);
        assert_eq!(path.pause(Duration::from_millis(500)).as_millis(), 125);
        // Float steps must not miss the drop, and no step count sends nothing.
        for steps in [0, 1, 3, 7, 200] {
            let path = DragPath::new((0.1, 0.2), (0.3, 1e9), steps);
            assert_eq!(points(path).last(), Some(&(0.3, 1e9)));
        }
    }

    #[test]
    fn the_first_move_leaves_the_drag_rectangle() {
        let slow = DragPath::new((-200.0, 10.0), (-100.0, 60.0), 50).past((4.0, 4.0));
        let moves = points(slow);
        assert_eq!(moves[0], (-195.0, 12.5));
        assert!(moves.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(moves.last(), Some(&(-100.0, 60.0)));
        // One step is far enough, or the whole drag is too short to be one.
        let fast = DragPath::new((0.0, 0.0), (100.0, 0.0), 4);
        assert_eq!(points(fast.past((4.0, 4.0))), points(fast));
        let short = DragPath::new((0.0, 0.0), (3.0, 3.0), 3);
        assert_eq!(points(short.past((4.0, 4.0))), points(short));
    }
}
