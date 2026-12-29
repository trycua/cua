// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/// One announced ei_device::Region — a single monitor's pixel rectangle
/// inside the seat's logical coordinate space. Multi-monitor sessions
/// announce one Region per output; we route each absolute (x, y) to the
/// region containing it so the cursor lands on the correct monitor.
#[derive(Clone, Copy, Debug)]
pub(super) struct RegionRect {
    pub(super) offset_x: f32,
    pub(super) offset_y: f32,
    pub(super) width: f32,
    pub(super) height: f32,
}

impl RegionRect {
    pub(super) fn contains(&self, x: f64, y: f64) -> bool {
        let xf = x as f32;
        let yf = y as f32;
        xf >= self.offset_x
            && xf < self.offset_x + self.width
            && yf >= self.offset_y
            && yf < self.offset_y + self.height
    }
}

/// First candidate whose regions contain `(x, y)`. `Ok(None)` means no
/// candidate announced any region (caller falls back). Regions that exist but
/// exclude the point are an error: EIS would silently discard the motion and
/// the button would land at the stale pointer position. A negative layout
/// point is always an error, even on an output: region offsets are unsigned,
/// and KWin drops such a motion with the same result.
pub(super) fn route_absolute<'a, K>(
    candidates: impl IntoIterator<Item = (K, &'a [RegionRect])>,
    x: f64,
    y: f64,
) -> anyhow::Result<Option<K>> {
    if x < 0.0 || y < 0.0 {
        anyhow::bail!(
            "libei: ({x}, {y}) is left of or above the layout origin, which libei cannot address"
        );
    }
    let mut announced = false;
    for (key, regions) in candidates {
        if regions.iter().any(|r| r.contains(x, y)) {
            return Ok(Some(key));
        }
        announced |= !regions.is_empty();
    }
    if announced {
        anyhow::bail!("libei: ({x}, {y}) lies outside every announced pointer region");
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(offset_x: f32) -> RegionRect {
        RegionRect {
            offset_x,
            offset_y: 0.0,
            width: 3840.0,
            height: 2160.0,
        }
    }

    #[test]
    fn absolute_point_on_second_monitor_routes_to_its_region() {
        let (l, r) = ([region(0.0)], [region(3840.0)]);
        let one = [("abs", &[l[0], r[0]][..])];
        assert_eq!(route_absolute(one, 6237.0, 1014.0).unwrap(), Some("abs"));
        let two = [("left", &l[..]), ("right", &r[..])];
        assert_eq!(route_absolute(two, 6237.0, 1014.0).unwrap(), Some("right"));
    }

    #[test]
    fn point_outside_announced_regions_is_an_error() {
        let both = [region(0.0), region(3840.0)];
        for x in [8000.0, 7680.0] {
            let err = route_absolute([("abs", &both[..])], x, 100.0).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("libei: ({x}, 100) lies outside every announced pointer region")
            );
        }
    }

    #[test]
    fn unmatched_point_cannot_escape_through_an_empty_candidate() {
        let l = [region(0.0)];
        let none: [RegionRect; 0] = [];
        let mixed = [("empty", &none[..]), ("left", &l[..])];
        let err = route_absolute(mixed, 6237.0, 1014.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "libei: (6237, 1014) lies outside every announced pointer region"
        );
    }

    #[test]
    fn a_negative_layout_point_is_refused_even_inside_a_region() {
        let wrapped = RegionRect {
            offset_x: -1920.0,
            offset_y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let regions = [wrapped];
        let err = route_absolute([("left", &regions[..])], -100.0, 10.0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "libei: (-100, 10) is left of or above the layout origin, which libei cannot address"
        );
    }

    #[test]
    fn no_announced_regions_falls_back() {
        let none: [RegionRect; 0] = [];
        assert_eq!(
            route_absolute([("abs", &none[..])], 6237.0, 1.0).unwrap(),
            None
        );
    }
}
