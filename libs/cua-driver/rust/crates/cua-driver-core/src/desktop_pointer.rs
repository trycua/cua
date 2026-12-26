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

use crate::{
    delivery::{background_unavailable_result, DeliveryMode},
    protocol::ToolResult,
};
use serde_json::json;

/// The window under a desktop point, as the guard needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowUnderPoint {
    pub pid: i32,
    pub window_id: u64,
    pub app_name: String,
    /// The browser tools can act on its pages.
    pub chromium: bool,
}

/// Like [`check`], returning `Ok(Some(windows))` with the captured window list
/// when the guard ran and admitted every point, `Ok(None)` when the guard was
/// skipped (`delivery.is_foreground()` or empty `points`) or its worker failed,
/// or `Err(refusal)` when a point landed on a background app.
pub async fn check_keeping_windows<W>(
    tool: &'static str,
    points: Vec<(f64, f64)>,
    delivery: DeliveryMode,
    frontmost: fn() -> Option<i32>,
    windows: impl FnOnce() -> W + Send + 'static,
    under: fn(&W, (f64, f64)) -> Option<WindowUnderPoint>,
) -> Result<Option<W>, ToolResult>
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

/// Guard a desktop-target pointer action whose events land at `points`
/// (screen points): the refusal for the first point over a background app, or
/// `None` when every point may proceed. `windows` is read once for all of them.
/// The native reads run on a blocking worker.
pub async fn check<W>(
    tool: &'static str,
    points: Vec<(f64, f64)>,
    delivery: DeliveryMode,
    frontmost: fn() -> Option<i32>,
    windows: impl FnOnce() -> W + Send + 'static,
    under: fn(&W, (f64, f64)) -> Option<WindowUnderPoint>,
) -> Option<ToolResult>
where
    W: 'static,
{
    if delivery.is_foreground() || points.is_empty() {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let (frontmost, windows) = (frontmost(), windows());
        points
            .into_iter()
            .find_map(|point| refusal(tool, point, &under(&windows, point)?, frontmost))
    })
    .await
    .ok()
    .flatten()
}

fn refusal(
    tool: &str,
    (x, y): (f64, f64),
    under: &WindowUnderPoint,
    frontmost: Option<i32>,
) -> Option<ToolResult> {
    if frontmost == Some(under.pid) {
        return None;
    }
    let event_kind = match tool {
        "hover" => "pointer_move",
        "drag" => "drag",
        "scroll" => "scroll",
        _ => "click",
    };
    let lead = format!(
        "{tool} with a desktop target moves the user's real pointer, and ({x:.0}, {y:.0}) is over \
         {app} (pid {pid}, window {wid}), which is not the app in front, so this would do \
         background work with the user's pointer. Nothing was sent.",
        app = under.app_name,
        pid = under.pid,
        wid = under.window_id,
    );
    let window = json!({
        "pid": under.pid,
        "window_id": under.window_id,
        "app_name": under.app_name,
    });
    if under.chromium {
        let message = format!(
            "{lead} {app} is a web browser: act on the page with the browser tools, which leave \
             the user's pointer alone. Call get_browser_state with pid {pid} and window_id {wid}, \
             then browser_cdp (Input.dispatchMouseEvent or Input.insertText) with its target_id and tab_id. If get_browser_state refuses, make the \
             browser_prepare call in its detail.next_call. If browser_prepare refuses too, this \
             page cannot be driven in the background right now: say so rather than taking the \
             user's pointer.",
            app = under.app_name,
            pid = under.pid,
            wid = under.window_id,
        );
        return Some(ToolResult::error(message).with_structured(json!({
                "code": "background_unavailable",
                "event_kind": event_kind,
                "window": window,
                "suggestion": "Use the browser tools: get_browser_state, then browser_cdp.",
                "escalation": {
                    "recommended": "page",
                    "reason": "the point is on a background web browser page; the browser tools act on it without the user's pointer",
                },
                "next_call": {
                    "tool": "get_browser_state",
                    "arguments": { "pid": under.pid, "window_id": under.window_id },
                },
            })));
    }
    let message = format!(
        "{lead} Use a window target instead: target {{kind:\"window\", pid:{pid}, \
         window_id:{wid}}} with x,y in that window's screenshot pixels{move_note}. Retry with \
         delivery_mode:\"foreground\" only when nobody is using this screen or the user agreed \
         to hand over the pointer.",
        pid = under.pid,
        wid = under.window_id,
        move_note = if tool == "hover" {
            " (it moves only the agent cursor and hovers through a background route where one \
             exists)"
        } else {
            ""
        },
    );
    Some(background_unavailable_result(
        message,
        "background_unavailable",
        "the desktop point is over a background app; a desktop-target pointer action would move the user's pointer",
        json!({ "event_kind": event_kind, "window": window }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn text(result: &ToolResult) -> String {
        serde_json::to_value(result).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_desktop_move_over_a_background_chrome_names_the_browser_route() {
        let refusal = refusal("hover", (384.0, 490.0), &chrome(), Some(1)).expect("refuses");
        assert_eq!(refusal.is_error, Some(true));
        let message = text(&refusal);
        assert!(message.contains("Nothing was sent"));
        assert!(message.contains("get_browser_state with pid 8601 and window_id 659"));
        assert!(message.contains("browser_cdp (Input.dispatchMouseEvent"));
        assert!(message.contains("detail.next_call"));
        assert!(!message.contains("delivery_mode:\"foreground\""));
        let structured = refusal.structured_content.unwrap();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["event_kind"], "pointer_move");
        assert_eq!(structured["escalation"]["recommended"], "page");
        assert_eq!(structured["next_call"]["tool"], "get_browser_state");
        assert_eq!(structured["next_call"]["arguments"]["window_id"], 659);
    }

    #[test]
    fn a_desktop_pointer_action_over_another_background_app_offers_a_window_target() {
        for (tool, kind) in [
            ("hover", "pointer_move"),
            ("click", "click"),
            ("drag", "drag"),
            ("scroll", "scroll"),
        ] {
            let refusal = refusal(tool, (10.0, 10.0), &editor(), Some(1)).expect("refuses");
            let message = text(&refusal);
            assert!(message.starts_with(tool), "{message}");
            assert!(message.contains("target {kind:\"window\", pid:4242, window_id:77}"));
            assert!(message.contains("delivery_mode:\"foreground\" only when"));
            let structured = refusal.structured_content.unwrap();
            assert_eq!(structured["code"], "background_unavailable");
            assert_eq!(structured["event_kind"], kind);
            assert_eq!(structured["escalation"]["recommended"], "foreground");
            assert_eq!(structured["window"]["pid"], 4242);
        }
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
        assert!(run(&[own, bare], background).await.is_none());
        // One point over another app is enough to refuse.
        assert!(run(&[own, bare, other], background).await.is_some());
        // The caller explicitly accepted using the real pointer.
        let foreground = DeliveryMode::Foreground;
        assert!(run(&[other], foreground).await.is_none());
        // Without a point, or with foreground delivery, nothing is read.
        let unread = || -> () { panic!("no window list needed") };
        for (points, delivery) in [(vec![], background), (vec![other], foreground)] {
            let refusal = check("hover", points, delivery, EDITOR_FRONT, unread, |(), _| {
                None
            });
            assert!(refusal.await.is_none());
        }
    }

    #[tokio::test]
    async fn check_keeping_windows_returns_snapshot_none_or_refusal() {
        const EDITOR_FRONT: fn() -> Option<i32> = || Some(4242);
        let under =
            |list: &Vec<WindowUnderPoint>, (x, _): (f64, f64)| (x < 100.0).then(|| list[0].clone());
        let background = DeliveryMode::BackgroundPreferred;

        // Admitted desktop point returns the captured window list.
        let kept = check_keeping_windows(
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
        let err = check_keeping_windows(
            "click",
            vec![(10.0, 10.0)],
            background,
            EDITOR_FRONT,
            || vec![chrome()],
            under,
        )
        .await
        .expect_err("background app must be refused");
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "background_unavailable"
        );

        // Foreground delivery and empty points return Ok(None) without reading.
        for (points, delivery) in [
            (vec![], background),
            (vec![(10.0, 10.0)], DeliveryMode::Foreground),
        ] {
            let skipped = check_keeping_windows(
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
