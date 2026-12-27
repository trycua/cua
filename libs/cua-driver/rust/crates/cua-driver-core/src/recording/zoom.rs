// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Zoom regions around the clicks of a recording. Cross-platform by
//! construction: no OS dependencies, only `f64` arithmetic.

pub mod defaults {
    pub const TRANSITION_WINDOW_MS: f64 = 1015.05;
    pub const ZOOM_IN_WINDOW_MS: f64 = 1522.575;
    pub const CHAINED_ZOOM_PAN_GAP_MS: f64 = 1500.0;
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

/// One region per click; a click soon after the previous region extends it.
pub fn generate_zoom_regions(clicks: &[ClickEvent], default_scale: f64) -> Vec<ZoomRegion> {
    let mut sorted = clicks.to_vec();
    sorted.sort_by(|a, b| a.t_ms.total_cmp(&b.t_ms));

    let mut out: Vec<ZoomRegion> = Vec::with_capacity(sorted.len());
    for click in sorted {
        let start_ms = click.t_ms - defaults::PRE_CLICK_LEAD_IN_MS;
        let end_ms = click.t_ms + defaults::POST_CLICK_HOLD_MS;
        match out.last_mut() {
            Some(last) if start_ms - last.end_ms < defaults::CHAINED_ZOOM_PAN_GAP_MS => {
                last.end_ms = end_ms;
            }
            _ => out.push(ZoomRegion {
                start_ms,
                end_ms,
                focus_x: click.x,
                focus_y: click.y,
                scale: default_scale,
                zoom_in_duration_ms: defaults::ZOOM_IN_WINDOW_MS,
                zoom_out_duration_ms: defaults::TRANSITION_WINDOW_MS,
            }),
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
}
