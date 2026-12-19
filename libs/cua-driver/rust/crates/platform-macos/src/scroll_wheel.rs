// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS wheel routing and per-notch deltas, independent of WindowServer.

use cua_driver_core::delivery::DeliveryMode;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WheelRoute {
    ForegroundHid(u32),
    BackgroundReveal,
    Pid,
}

pub(crate) fn wheel_route(
    delivery: DeliveryMode,
    window: Option<u32>,
    background_needs_reveal: bool,
) -> WheelRoute {
    if delivery.is_foreground() {
        // Global input needs an exact window to activate. Keep PID routing
        // for element targets without a window.
        window.map_or(WheelRoute::Pid, WheelRoute::ForegroundHid)
    } else if background_needs_reveal {
        WheelRoute::BackgroundReveal
    } else {
        WheelRoute::Pid
    }
}

pub(crate) fn wheel_step(by: &str) -> i32 {
    if by == "page" {
        600
    } else {
        120
    }
}

/// Logical (vertical, horizontal) deltas. PID posts use these signs directly.
pub(crate) fn wheel_delta(direction: &str, step: i32) -> (i32, i32) {
    match direction {
        "up" => (step, 0),
        "right" => (0, -step),
        "left" => (0, step),
        _ => (-step, 0),
    }
}

/// WindowServer reverses both axes at the HID tap when Natural Scrolling
/// is enabled (the macOS default). Scale before negating to keep this bounded.
pub(crate) fn hid_pixel_delta(y: i32, x: i32, natural: Option<bool>) -> (i32, i32) {
    let sign = if natural.unwrap_or(true) { -1 } else { 1 };
    let pixels = |delta: i32| (delta / 12).clamp(-100, 100) * sign;
    (pixels(y), pixels(x))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_window_bypasses_background_reveal_and_pid_delivery() {
        for needs_reveal in [false, true] {
            assert_eq!(
                wheel_route(DeliveryMode::Foreground, Some(7), needs_reveal),
                WheelRoute::ForegroundHid(7)
            );
            assert_eq!(
                wheel_route(DeliveryMode::Foreground, None, needs_reveal),
                WheelRoute::Pid
            );
        }
        for mode in [
            DeliveryMode::BackgroundPreferred,
            DeliveryMode::BackgroundStrict,
        ] {
            assert_eq!(
                wheel_route(mode, Some(7), true),
                WheelRoute::BackgroundReveal
            );
            assert_eq!(wheel_route(mode, Some(7), false), WheelRoute::Pid);
        }
    }

    #[test]
    fn only_hid_compensates_for_natural_scrolling_on_both_axes() {
        for (direction, y, x) in [
            ("down", -1, 0),
            ("up", 1, 0),
            ("right", 0, -1),
            ("left", 0, 1),
        ] {
            for (by, step, pixels) in [("line", 120, 10), ("page", 600, 50)] {
                let (dy, dx) = wheel_delta(direction, wheel_step(by));
                assert_eq!((dy, dx), (y * step, x * step));
                assert_eq!(
                    hid_pixel_delta(dy, dx, Some(false)),
                    (y * pixels, x * pixels)
                );
                for natural in [Some(true), None] {
                    assert_eq!(hid_pixel_delta(dy, dx, natural), (-y * pixels, -x * pixels));
                }
            }
        }
        assert_eq!(hid_pixel_delta(i32::MIN, i32::MAX, None), (100, -100));
    }
}
