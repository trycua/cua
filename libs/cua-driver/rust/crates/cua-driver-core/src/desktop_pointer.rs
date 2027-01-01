// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop-target pointer input drives the user's real pointer.
//!
//! `hover`, `click`, `drag` and `scroll` with a desktop target post
//! their events at a screen point through the real pointer. Over a window of
//! the app the user is in (the frontmost one), that is ordinary foreground
//! work. Over a window of another app it is background work done with the
//! user's pointer: the pointer jumps out from under the user, and a click also
//! activates that app.
//!
//! So a desktop-target pointer action whose point lands on a window of an
//! app that is not frontmost refuses with `background_unavailable`, before
//! any event, unless the caller passed `delivery_mode:"foreground"`. Over a
//! Chromium browser the refusal names the browser tools, which act on the
//! page without the user's pointer, instead of recommending foreground.
//! Points over no window, or over the frontmost app, are unchanged.

use crate::{action_record::EscalationKind, command::DeliveryMode, os::Refusal};

impl crate::command::Call {
    /// Quantize a resolved point only at an integer input boundary. Keep
    /// the default desktop's native rounding convention. For a named
    /// monitor use the pixel containing the point: rounding -0.25 to zero
    /// would send input to its neighbour across the right edge.
    pub fn desktop_pixel(&self, (x, y): (f64, f64), default: fn(f64) -> f64) -> (i32, i32) {
        let pixel = if self.display_id() == "primary" {
            default
        } else {
            f64::floor
        };
        (pixel(x) as i32, pixel(y) as i32)
    }
}

/// The window under a desktop point, as the guard needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowUnderPoint {
    pub pid: i32,
    pub window_id: u64,
    pub app_name: String,
    /// The browser tools can act on its pages.
    pub chromium: bool,
}

/// Guard a desktop-target pointer action whose events land at `points`
/// (screen points): refuse the first point over a background app. `windows` is
/// read once for all of them, on a blocking worker, and returned when every
/// point may proceed; `None` when the guard was skipped or its worker failed.
pub async fn check<W>(
    tool: &'static str,
    points: Vec<(f64, f64)>,
    delivery: DeliveryMode,
    frontmost: fn() -> Option<i32>,
    windows: impl FnOnce() -> W + Send + 'static,
    under: fn(&W, (f64, f64)) -> Option<WindowUnderPoint>,
) -> Result<Option<W>, Refusal>
where
    W: Send + 'static,
{
    if delivery.is_foreground() || points.is_empty() {
        return Ok(None);
    }
    match tokio::task::spawn_blocking(move || {
        let (frontmost, windows) = (frontmost(), windows());
        let refused = points
            .into_iter()
            .find_map(|point| refusal(tool, point, &under(&windows, point)?, frontmost));
        match refused {
            Some(refusal) => Err(refusal),
            None => Ok(windows),
        }
    })
    .await
    {
        Ok(Ok(windows)) => Ok(Some(windows)),
        Ok(Err(refusal)) => Err(refusal),
        Err(_) => Ok(None),
    }
}

fn refusal(
    tool: &str,
    (x, y): (f64, f64),
    under: &WindowUnderPoint,
    frontmost: Option<i32>,
) -> Option<Refusal> {
    if frontmost == Some(under.pid) {
        return None;
    }
    let app = &under.app_name;
    let refusal = Refusal::background(format!(
        "a desktop {tool} moves the user's pointer, and ({x:.0}, {y:.0}) is over {app}, which is \
         behind the app in front; target that window instead"
    ));
    let way = if under.chromium {
        EscalationKind::RetryWithPageAction
    } else {
        EscalationKind::RetryWithForegroundDelivery
    };
    Some(
        refusal
            .escalate(way)
            .target(under.pid as u32, under.window_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_pixels_stay_on_the_selected_side_of_a_monitor_boundary() {
        let mut call = crate::command::Call::default();
        let at = (-0.25, 5.9);
        assert_eq!(call.desktop_pixel(at, f64::trunc), (0, 5));
        call.display_id = Some("primary".into());
        assert_eq!(call.desktop_pixel(at, f64::round), (0, 6));
        call.display_id = Some("above-left".into());
        assert_eq!(call.desktop_pixel(at, f64::round), (-1, 5));
        assert_eq!(call.desktop_pixel((-100.1, -0.25), f64::trunc), (-101, -1));
    }

    fn chrome() -> WindowUnderPoint {
        WindowUnderPoint {
            pid: 8601,
            window_id: 659,
            app_name: "Google Chrome".into(),
            chromium: true,
        }
    }

    fn editor() -> WindowUnderPoint {
        WindowUnderPoint {
            pid: 4242,
            window_id: 77,
            app_name: "Editor".into(),
            chromium: false,
        }
    }

    #[test]
    fn a_desktop_move_over_a_background_chrome_names_the_browser_route() {
        let refusal = refusal("hover", (384.0, 490.0), &chrome(), Some(1)).expect("refuses");
        let structured = refusal.fields();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["escalation"]["recommended"], "page");
        assert_eq!(structured["window_id"], 659);
        assert!(!refusal.to_string().contains("delivery_mode"));
    }

    #[test]
    fn a_desktop_pointer_action_over_another_background_app_offers_a_window_target() {
        let refusal = refusal("drag", (10.0, 10.0), &editor(), Some(1)).expect("refuses");
        let message = refusal.to_string();
        assert!(message.contains("a desktop drag") && message.contains("over Editor"));
        let structured = refusal.fields();
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert_eq!(
            (&structured["pid"], &structured["window_id"]),
            (&4242.into(), &77.into())
        );
    }

    #[test]
    fn an_unknown_frontmost_app_still_refuses_over_a_window() {
        assert!(refusal("click", (1.0, 1.0), &editor(), None).is_some());
    }

    #[tokio::test]
    async fn the_frontmost_app_foreground_delivery_and_bare_desktop_are_unchanged() {
        const EDITOR_FRONT: fn() -> Option<i32> = || Some(4242);
        // An editor on the left, a browser on the right, nothing below them.
        let windows = || (editor(), chrome());
        let under = |(left, right): &(WindowUnderPoint, WindowUnderPoint), (x, y): (f64, f64)| {
            (y < 100.0).then(|| if x < 100.0 { left } else { right }.clone())
        };
        let run = |points: &[(f64, f64)], delivery| {
            check(
                "hover",
                points.to_vec(),
                delivery,
                EDITOR_FRONT,
                windows,
                under,
            )
        };
        let (own, other, bare) = ((1.0, 1.0), (200.0, 1.0), (1.0, 200.0));
        let background = DeliveryMode::BackgroundPreferred;
        // The app the user is in is ordinary foreground work.
        assert!(run(&[own, bare], background).await.is_ok());
        // One point over another app is enough to refuse.
        assert!(run(&[own, bare, other], background).await.is_err());
        // The caller explicitly accepted using the real pointer.
        let foreground = DeliveryMode::Foreground;
        assert!(run(&[other], foreground).await.is_ok());
        // Without a point, or with foreground delivery, nothing is read.
        let unread = || -> () { panic!("no window list needed") };
        for (points, delivery) in [(vec![], background), (vec![other], foreground)] {
            let refusal = check("hover", points, delivery, EDITOR_FRONT, unread, |(), _| {
                None
            });
            assert!(refusal.await.is_ok());
        }
    }

    #[tokio::test]
    async fn check_returns_snapshot_none_or_refusal() {
        const EDITOR_FRONT: fn() -> Option<i32> = || Some(4242);
        let under =
            |list: &Vec<WindowUnderPoint>, (x, _): (f64, f64)| (x < 100.0).then(|| list[0].clone());
        let background = DeliveryMode::BackgroundPreferred;

        // Admitted desktop point returns the captured window list.
        let kept = check(
            "click",
            vec![(10.0, 10.0)],
            background,
            EDITOR_FRONT,
            || vec![editor()],
            under,
        )
        .await
        .expect("admitted")
        .expect("snapshot retained");
        assert_eq!(kept, vec![editor()]);

        // Refused desktop point over another app returns Err(refusal).
        let err = check(
            "click",
            vec![(10.0, 10.0)],
            background,
            EDITOR_FRONT,
            || vec![chrome()],
            under,
        )
        .await
        .expect_err("background app must be refused");
        assert_eq!(err.code(), "background_unavailable");

        // Foreground delivery and empty points return Ok(None) without reading.
        for (points, delivery) in [
            (vec![], background),
            (vec![(10.0, 10.0)], DeliveryMode::Foreground),
        ] {
            let skipped = check(
                "click",
                points,
                delivery,
                EDITOR_FRONT,
                || -> Vec<WindowUnderPoint> { panic!("must not capture when skipped") },
                under,
            )
            .await
            .expect("skipped");
            assert!(skipped.is_none());
        }
    }
}
