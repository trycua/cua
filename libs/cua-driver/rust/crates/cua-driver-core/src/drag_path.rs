// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The points of a straight or multi-point drag, the same on every OS. Adapters
//! map them to their own pixels and send them.

use std::time::Duration;

/// A drag cut short goes back to where it began before the button comes up:
/// let go on the way, a file would land in whatever folder is under the
/// pointer. This is the time the target gets to see it back there.
pub const CUT_SETTLE: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq)]
pub struct DragPath {
    waypoints: Vec<(f64, f64)>,
    steps: usize,
    /// How far the pointer moves before the OS calls it a drag.
    slop: (f64, f64),
}

impl DragPath {
    pub fn new(from: impl Into<(f64, f64)>, to: impl Into<(f64, f64)>, steps: usize) -> Self {
        Self::through(vec![from.into(), to.into()], steps)
    }

    /// A continuous drag through two or more ordered waypoints.
    ///
    /// Every waypoint is visited in order. When `steps` exceeds the segment
    /// count (`waypoints.len() - 1`), extra steps are distributed across
    /// segments proportionally to arc length.
    pub fn through(mut waypoints: Vec<(f64, f64)>, steps: usize) -> Self {
        match waypoints.len() {
            0 => waypoints.extend([(0.0, 0.0), (0.0, 0.0)]),
            1 => waypoints.push(waypoints[0]),
            _ => {}
        }
        Self {
            waypoints,
            steps: steps.max(1),
            slop: (0.0, 0.0),
        }
    }

    /// Copy the waypoints and slop with a different step budget.
    pub fn with_steps(&self, steps: usize) -> Self {
        Self {
            waypoints: self.waypoints.clone(),
            steps: steps.max(1),
            slop: self.slop,
        }
    }

    /// Transform every waypoint into another coordinate space while preserving
    /// step count and drag slop.
    pub fn map_points(&self, mut map: impl FnMut((f64, f64)) -> (f64, f64)) -> Self {
        Self {
            waypoints: self.waypoints.iter().copied().map(&mut map).collect(),
            steps: self.steps,
            slop: self.slop,
        }
    }

    /// Leave the rectangle of `slop` around the press with the first move, so
    /// that the target starts dragging from where it was pressed.
    pub fn past(mut self, slop: (f64, f64)) -> Self {
        self.slop = slop;
        self
    }

    /// Ordered waypoints from press to release (always at least 2).
    pub fn waypoints(&self) -> &[(f64, f64)] {
        &self.waypoints
    }

    /// The press point (`waypoints[0]`).
    pub fn start(&self) -> (f64, f64) {
        self.waypoints[0]
    }

    /// The release point (`*waypoints.last()`).
    pub fn end(&self) -> (f64, f64) {
        *self
            .waypoints
            .last()
            .expect("DragPath always holds at least two waypoints")
    }

    /// Total motion steps along the path (at least one per segment).
    pub fn step_count(&self) -> usize {
        self.steps.max(self.waypoints.len() - 1)
    }

    /// The point `part` of the way along by arc length, from 0 to 1.
    pub fn at(&self, part: f64) -> (f64, f64) {
        if part <= 0.0 {
            return self.start();
        }
        if part >= 1.0 {
            return self.end();
        }
        if self.waypoints.len() == 2 {
            return lerp(self.waypoints[0], self.waypoints[1], part);
        }
        let lengths = self.segment_lengths();
        let total: f64 = lengths.iter().sum();
        if !total.is_finite() || total <= 0.0 {
            let scaled = part * (self.waypoints.len() - 1) as f64;
            let idx = (scaled.floor() as usize).min(self.waypoints.len() - 2);
            return lerp(
                self.waypoints[idx],
                self.waypoints[idx + 1],
                scaled - idx as f64,
            );
        }
        let target = total * part;
        let mut walked = 0.0;
        for (idx, &len) in lengths.iter().enumerate() {
            let next = walked + len;
            if target <= next || idx + 1 == lengths.len() {
                let frac = if len > 0.0 {
                    ((target - walked) / len).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                return lerp(self.waypoints[idx], self.waypoints[idx + 1], frac);
            }
            walked = next;
        }
        self.end()
    }

    fn segment_lengths(&self) -> Vec<f64> {
        self.waypoints
            .windows(2)
            .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
            .collect()
    }

    /// Allocate `self.step_count()` across segments so every segment gets at
    /// least one step and extra steps track arc length.
    fn segment_steps(&self) -> Vec<usize> {
        let segments = self.waypoints.len() - 1;
        if segments == 1 {
            return vec![self.steps];
        }
        let total_steps = self.step_count();
        let extra = total_steps - segments;
        let mut counts = vec![1usize; segments];
        if extra == 0 {
            return counts;
        }
        let lengths = self.segment_lengths();
        let total_len: f64 = lengths.iter().sum();
        if !total_len.is_finite() || total_len <= 0.0 {
            let base = extra / segments;
            let rem = extra % segments;
            for (idx, count) in counts.iter_mut().enumerate() {
                *count += base + usize::from(idx < rem);
            }
            return counts;
        }
        let mut assigned = 0usize;
        let mut remainders: Vec<(usize, f64)> = Vec::with_capacity(segments);
        for (idx, &len) in lengths.iter().enumerate() {
            let exact = extra as f64 * (len / total_len);
            let whole = exact.floor() as usize;
            counts[idx] += whole;
            assigned += whole;
            remainders.push((idx, exact - whole as f64));
        }
        remainders.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for &(idx, _) in remainders.iter().take(extra.saturating_sub(assigned)) {
            counts[idx] += 1;
        }
        counts
    }

    /// The part of segment `(from -> to)` that just leaves `slop`, if its first
    /// step does not.
    fn segment_lead(
        from: (f64, f64),
        to: (f64, f64),
        steps: usize,
        slop: (f64, f64),
    ) -> Option<f64> {
        let far = (to.0 - from.0, to.1 - from.1);
        let step = 1.0 / steps as f64;
        let outside = |part: f64| {
            (far.0 * part).round().abs() > slop.0 || (far.1 * part).round().abs() > slop.1
        };
        if slop == (0.0, 0.0) || outside(step) {
            return None;
        }
        [(far.0, slop.0), (far.1, slop.1)]
            .into_iter()
            .filter(|(delta, _)| *delta != 0.0)
            .map(|(delta, slop)| (slop + 1.0) / delta.abs())
            .min_by(f64::total_cmp)
            .filter(|lead| *lead < 1.0)
    }

    /// Every point after the press. Visits every waypoint in order; the last
    /// point is the end itself.
    pub fn points(&self) -> std::vec::IntoIter<(f64, f64)> {
        let counts = self.segment_steps();
        let mut out = Vec::with_capacity(self.step_count() + 1);
        for (idx, seg_steps) in counts.into_iter().enumerate() {
            let from = self.waypoints[idx];
            let to = self.waypoints[idx + 1];
            let lead = if idx == 0 {
                Self::segment_lead(from, to, seg_steps, self.slop)
            } else {
                None
            };
            if let Some(lead) = lead {
                out.push(lerp(from, to, lead));
                let remaining = seg_steps - 1;
                for step in 1..remaining {
                    let part = lead + (1.0 - lead) * step as f64 / remaining as f64;
                    out.push(lerp(from, to, part));
                }
                if remaining > 0 {
                    out.push(to);
                }
            } else {
                for step in 1..=seg_steps {
                    if step == seg_steps {
                        out.push(to);
                    } else {
                        out.push(lerp(from, to, step as f64 / seg_steps as f64));
                    }
                }
            }
        }
        out.into_iter()
    }

    /// The time between two points of a drag that takes `duration`.
    pub fn pause(&self, duration: Duration) -> Duration {
        let steps = u32::try_from(self.step_count()).unwrap_or(u32::MAX);
        duration / steps
    }
}

fn lerp(from: (f64, f64), to: (f64, f64), part: f64) -> (f64, f64) {
    if part >= 1.0 {
        return to;
    }
    let along = |a: f64, b: f64| a + (b - a) * part;
    (along(from.0, to.0), along(from.1, to.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(path: &DragPath) -> Vec<(f64, f64)> {
        path.points().collect()
    }

    #[test]
    fn a_drag_moves_in_equal_steps_and_ends_on_the_drop() {
        let path = DragPath::new((0.0, 0.0), (100.0, -10.0), 4);
        let expected = [(25.0, -2.5), (50.0, -5.0), (75.0, -7.5), (100.0, -10.0)];
        assert_eq!(points(&path), expected);
        assert_eq!(path.pause(Duration::from_millis(500)).as_millis(), 125);
        // Float steps must not miss the drop, and no step count sends nothing.
        for steps in [0, 1, 3, 7, 200] {
            let path = DragPath::new((0.1, 0.2), (0.3, 1e9), steps);
            assert_eq!(points(&path).last(), Some(&(0.3, 1e9)));
        }
    }

    #[test]
    fn the_first_move_leaves_the_drag_rectangle() {
        let slow = DragPath::new((-200.0, 10.0), (-100.0, 60.0), 50).past((4.0, 4.0));
        let moves = points(&slow);
        assert_eq!(moves[0], (-195.0, 12.5));
        assert!(moves.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(moves.last(), Some(&(-100.0, 60.0)));
        // One step is far enough, or the whole drag is too short to be one.
        let fast = DragPath::new((0.0, 0.0), (100.0, 0.0), 4);
        assert_eq!(points(&fast.clone().past((4.0, 4.0))), points(&fast));
        let short = DragPath::new((0.0, 0.0), (3.0, 3.0), 3);
        assert_eq!(points(&short.clone().past((4.0, 4.0))), points(&short));
    }

    #[test]
    fn a_lead_past_multiple_steps_keeps_the_full_step_count() {
        let path = DragPath::new((0.0, 0.0), (100.0, 60.0), 50).past((4.0, 4.0));
        let emitted = points(&path);
        assert_eq!(
            emitted.len(),
            path.step_count(),
            "slop lead must not drop motion steps"
        );
        assert_eq!(emitted.last(), Some(&(100.0, 60.0)));
        assert!(emitted.windows(2).all(|pair| pair[0].0 < pair[1].0));

        for steps in [4, 10, 20, 100] {
            let path = DragPath::new((0.0, 0.0), (10.0, 0.0), steps).past((4.0, 4.0));
            let emitted = points(&path);
            assert_eq!(
                emitted.len(),
                path.step_count(),
                "steps={steps}: slop lead must preserve step count"
            );
            assert_eq!(emitted.last(), Some(&(10.0, 0.0)));
        }
    }

    #[test]
    fn a_multipoint_drag_hits_every_waypoint_in_order() {
        let corner = DragPath::through(vec![(0.0, 0.0), (100.0, 0.0), (100.0, 100.0)], 4);
        assert_eq!(
            points(&corner),
            [(50.0, 0.0), (100.0, 0.0), (100.0, 50.0), (100.0, 100.0)]
        );
        assert_eq!(corner.start(), (0.0, 0.0));
        assert_eq!(corner.end(), (100.0, 100.0));
        assert_eq!(corner.at(0.5), (100.0, 0.0));

        // A dense curve with more segments than `steps` still visits every waypoint.
        let curve: Vec<(f64, f64)> = (0..100).map(|i| (f64::from(i), f64::from(i * i))).collect();
        let dense = DragPath::through(curve.clone(), 20);
        assert_eq!(dense.step_count(), 99);
        assert_eq!(points(&dense), curve[1..]);

        // Transforming waypoints preserves multi-point geometry and step count.
        let shifted = corner.map_points(|(x, y)| (x + 10.0, y - 5.0));
        assert_eq!(
            points(&shifted),
            [(60.0, -5.0), (110.0, -5.0), (110.0, 45.0), (110.0, 95.0)]
        );
    }

    #[test]
    fn closed_loops_and_duplicate_waypoints_do_not_drop_vertices() {
        let triangle =
            DragPath::through(vec![(0.0, 0.0), (100.0, 0.0), (50.0, 100.0), (0.0, 0.0)], 3);
        assert_eq!(points(&triangle), [(100.0, 0.0), (50.0, 100.0), (0.0, 0.0)]);

        let zero = DragPath::through(vec![(5.0, 5.0), (5.0, 5.0), (5.0, 5.0)], 4);
        assert_eq!(points(&zero).len(), 4);
        assert!(points(&zero).into_iter().all(|p| p == (5.0, 5.0)));
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn pause_does_not_panic_when_step_count_overflows_u32() {
        for steps in [1usize << 32, (1usize << 32) + 1, usize::MAX] {
            let path = DragPath::new((0.0, 0.0), (100.0, 0.0), steps);
            let _pause = path.pause(Duration::from_secs(10));
        }
        let normal = DragPath::new((0.0, 0.0), (100.0, 0.0), 4);
        assert_eq!(normal.pause(Duration::from_millis(500)).as_millis(), 125);
    }
}
