// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Zoom regions around the clicks of a recording. Cross-platform by
//! construction: no OS dependencies, only `f64` arithmetic.

pub mod defaults {
    pub const TRANSITION_WINDOW_MS: f64 = 1015.05;
    pub const ZOOM_IN_WINDOW_MS: f64 = 1522.575;
    pub const CHAINED_ZOOM_PAN_GAP_MS: f64 = 1500.0;
    /// Maximum Euclidean distance (in points) between a new click and the
    /// region's focus for them to merge. Farther clicks need their own zoom
    /// region: at 2x zoom the viewport is roughly half the screen, so a
    /// click more than 200 pt away would be invisible in the zoomed view.
    pub const CHAINED_MAX_DISTANCE: f64 = 200.0;
    /// Pre-click lead-in (zoom starts this many ms before the click).
    pub const PRE_CLICK_LEAD_IN_MS: f64 = 600.0;
    /// Post-click hold (zoom-out starts this many ms after the click).
    pub const POST_CLICK_HOLD_MS: f64 = 1500.0;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClickEvent {
    pub t_ms: f64,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ZoomRegion {
    pub start_ms: f64,
    pub end_ms: f64,
    pub focus_x: f64,
    pub focus_y: f64,
    pub scale: f64,
    pub zoom_in_duration_ms: f64,
    pub zoom_out_duration_ms: f64,
}

impl ZoomRegion {
    /// Returns the effective zoom-in / zoom-out durations after shrinking
    /// to fit within the region's total length, if necessary.
    pub fn effective_durations(&self) -> (f64, f64) {
        let duration = (self.end_ms - self.start_ms).max(0.0);
        let mut zi = self.zoom_in_duration_ms;
        let mut zo = self.zoom_out_duration_ms;
        let combined = zi + zo;
        if combined > duration && combined > 0.0 {
            let shrink = duration / combined;
            zi *= shrink;
            zo *= shrink;
        }
        (zi, zo)
    }
}

struct ClusterState {
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
    prev_click_t: f64,
}

/// One region per click; a click soon after the previous region extends it.
///
/// Guarantees: regions are in chronological order and never overlap
/// (`regions[i].end_ms <= regions[i+1].start_ms`).
pub fn generate_zoom_regions(clicks: &[ClickEvent], default_scale: f64) -> Vec<ZoomRegion> {
    let mut sorted = clicks.to_vec();
    sorted.sort_by(|a, b| a.t_ms.total_cmp(&b.t_ms));

    let mut out: Vec<ZoomRegion> = Vec::with_capacity(sorted.len());
    let mut cluster: Option<ClusterState> = None;

    for click in sorted {
        let start_ms = click.t_ms - defaults::PRE_CLICK_LEAD_IN_MS;
        let end_ms = click.t_ms + defaults::POST_CLICK_HOLD_MS;

        let can_merge = match (out.last(), cluster.as_ref()) {
            (Some(last), Some(cs)) => {
                start_ms - last.end_ms < defaults::CHAINED_ZOOM_PAN_GAP_MS && {
                    let new_min_x = cs.min_x.min(click.x);
                    let new_max_x = cs.max_x.max(click.x);
                    let new_min_y = cs.min_y.min(click.y);
                    let new_max_y = cs.max_y.max(click.y);
                    let half_diag =
                        ((new_max_x - new_min_x) * 0.5).hypot((new_max_y - new_min_y) * 0.5);
                    half_diag <= defaults::CHAINED_MAX_DISTANCE
                }
            }
            _ => false,
        };

        if can_merge {
            let last = out.last_mut().unwrap();
            let cs = cluster.as_mut().unwrap();
            cs.min_x = cs.min_x.min(click.x);
            cs.max_x = cs.max_x.max(click.x);
            cs.min_y = cs.min_y.min(click.y);
            cs.max_y = cs.max_y.max(click.y);
            cs.prev_click_t = click.t_ms;
            last.end_ms = end_ms;
            last.focus_x = (cs.min_x + cs.max_x) * 0.5;
            last.focus_y = (cs.min_y + cs.max_y) * 0.5;
        } else {
            let mut actual_start = start_ms;
            if let (Some(last), Some(cs)) = (out.last_mut(), cluster.as_ref()) {
                if actual_start < last.end_ms {
                    let cut =
                        ((cs.prev_click_t + click.t_ms) * 0.5).clamp(actual_start, last.end_ms);
                    last.end_ms = cut;
                    actual_start = cut;
                }
            }
            out.push(ZoomRegion {
                start_ms: actual_start,
                end_ms,
                focus_x: click.x,
                focus_y: click.y,
                scale: default_scale,
                zoom_in_duration_ms: defaults::ZOOM_IN_WINDOW_MS,
                zoom_out_duration_ms: defaults::TRANSITION_WINDOW_MS,
            });
            cluster = Some(ClusterState {
                min_x: click.x,
                max_x: click.x,
                min_y: click.y,
                max_y: click.y,
                prev_click_t: click.t_ms,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_becomes_a_region() {
        let regions = generate_zoom_regions(
            &[ClickEvent {
                t_ms: 5000.0,
                x: 100.0,
                y: 200.0,
            }],
            2.0,
        );
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        assert_eq!(r.focus_x, 100.0);
        assert_eq!(r.focus_y, 200.0);
        assert_eq!(r.scale, 2.0);
        assert_eq!(r.start_ms, 5000.0 - defaults::PRE_CLICK_LEAD_IN_MS);
        assert_eq!(r.end_ms, 5000.0 + defaults::POST_CLICK_HOLD_MS);
    }

    #[test]
    fn close_clicks_merge_into_chained_region() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 1000.0,
                    x: 100.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 2000.0,
                    x: 200.0,
                    y: 200.0,
                },
            ],
            2.0,
        );
        assert_eq!(regions.len(), 1, "close clicks should merge");
        assert_eq!(regions[0].end_ms, 2000.0 + defaults::POST_CLICK_HOLD_MS);
    }

    #[test]
    fn far_apart_clicks_dont_merge() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 1000.0,
                    x: 100.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 10000.0,
                    x: 200.0,
                    y: 200.0,
                },
            ],
            2.0,
        );
        assert_eq!(regions.len(), 2);
    }

    #[test]
    fn temporally_close_but_spatially_distant_clicks_get_separate_regions() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 1000.0,
                    x: 50.0,
                    y: 50.0,
                },
                ClickEvent {
                    t_ms: 2000.0,
                    x: 800.0,
                    y: 600.0,
                },
            ],
            2.0,
        );
        assert_eq!(
            regions.len(),
            2,
            "clicks close in time but far apart on screen must not merge"
        );
        assert_eq!(regions[0].focus_x, 50.0);
        assert_eq!(regions[1].focus_x, 800.0);
    }

    #[test]
    fn merged_region_focuses_on_cluster_center() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 1000.0,
                    x: 100.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 2000.0,
                    x: 200.0,
                    y: 200.0,
                },
            ],
            2.0,
        );
        assert_eq!(regions.len(), 1, "close clicks should merge");
        assert_eq!(
            (regions[0].focus_x, regions[0].focus_y),
            (150.0, 150.0),
            "merged region should zoom to the center of all clicks"
        );
    }

    #[test]
    fn temporally_close_but_spatially_distant_clicks_get_separate_non_overlapping_regions() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 1000.0,
                    x: 50.0,
                    y: 50.0,
                },
                ClickEvent {
                    t_ms: 2000.0,
                    x: 800.0,
                    y: 600.0,
                },
            ],
            2.0,
        );
        assert_eq!(regions.len(), 2);
        assert_eq!(
            regions[0].end_ms, regions[1].start_ms,
            "regions must share a boundary at the midpoint, not overlap"
        );
        assert_eq!(regions[0].end_ms, 1500.0);
        assert!(
            1000.0 >= regions[0].start_ms && 1000.0 <= regions[0].end_ms,
            "click 1 must be inside region 0"
        );
        assert!(
            2000.0 >= regions[1].start_ms && 2000.0 <= regions[1].end_ms,
            "click 2 must be inside region 1"
        );
        assert_eq!((regions[0].focus_x, regions[0].focus_y), (50.0, 50.0));
        assert_eq!((regions[1].focus_x, regions[1].focus_y), (800.0, 600.0));
    }

    #[test]
    fn same_timestamp_distant_clicks_do_not_overlap() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 5000.0,
                    x: 0.0,
                    y: 0.0,
                },
                ClickEvent {
                    t_ms: 5000.0,
                    x: 900.0,
                    y: 900.0,
                },
            ],
            2.0,
        );
        assert_eq!(regions.len(), 2);
        assert!(
            regions[0].end_ms <= regions[1].start_ms,
            "regions must not overlap even with identical timestamps"
        );
    }

    #[test]
    fn chained_clicks_center_focus_and_split_before_drifting_past_limit() {
        let regions = generate_zoom_regions(
            &[
                ClickEvent {
                    t_ms: 1000.0,
                    x: 100.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 2000.0,
                    x: 250.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 3000.0,
                    x: 400.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 4000.0,
                    x: 550.0,
                    y: 100.0,
                },
                ClickEvent {
                    t_ms: 5000.0,
                    x: 700.0,
                    y: 100.0,
                },
            ],
            2.0,
        );
        assert!(
            regions.len() >= 2,
            "chain should split rather than drifting 600 pt off click 1"
        );
        for w in regions.windows(2) {
            assert!(
                w[0].end_ms <= w[1].start_ms,
                "all regions must be non-overlapping"
            );
        }
        let clicks = [
            (1000.0, 100.0, 100.0),
            (2000.0, 250.0, 100.0),
            (3000.0, 400.0, 100.0),
            (4000.0, 550.0, 100.0),
            (5000.0, 700.0, 100.0),
        ];
        for (t, cx, cy) in clicks {
            let r = regions
                .iter()
                .find(|r| t >= r.start_ms && t <= r.end_ms)
                .unwrap_or_else(|| panic!("click at t={t} not inside any region"));
            let dist = (cx - r.focus_x).hypot(cy - r.focus_y);
            assert!(
                dist <= defaults::CHAINED_MAX_DISTANCE,
                "click ({cx},{cy}) is {dist:.1} pt from focus ({:.1},{:.1}), limit is {}",
                r.focus_x,
                r.focus_y,
                defaults::CHAINED_MAX_DISTANCE,
            );
        }
    }
}
