// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Put the keyboard focus on the widget at a pixel.

use super::{
    click::link::holds,
    gate::admit_background,
    guarded::{hold_focus, run_input},
    px_frame, text, Native,
};
use crate::{
    ax::{
        bindings::{kAXErrorSuccess, set_bool_attr_true, AXUIElementRef},
        snapshot::RetainedElement,
    },
    events::{AxSignal, AxWait},
    key_focus_guard::KEY_FOCUS,
};
use cua_driver_core::{
    background_input::BackgroundAction,
    desktop_state::{spawn_blocking, DesktopMode, Dispatch},
    os::{FocusClick, FocusClickMode, Refusal},
};
use std::time::{Duration, Instant};

/// Focus the widget at a point, keeping its selection when it already has the focus. Only
/// foreground delivery may fall back to a real click. `false`: it had the focus already, and nothing
/// was sent.
pub(crate) async fn focus_by_pixel(
    os: &Native,
    click: FocusClick<'_>,
    foreground: bool,
    target: Option<&RetainedElement>,
) -> Result<bool, Refusal> {
    let pid = click.pid as i32;
    let window_id = click.window_id.map(|id| id as u32);
    let point = click.point;
    let focused = |wait| check_focus(pid, window_id, point, target, foreground, wait);
    let arm = || AxWait::arm(pid, &[AxSignal::FocusedElement, AxSignal::KeyWindow]);
    let background = window_id.filter(|_| !foreground);
    if let (Some(wid), Some(element)) = (background, target) {
        admit_background(
            pid,
            wid,
            Some(element.as_ptr()),
            BackgroundAction::AxSemantic,
        )
        .await?;
    }
    // A focus click on a field that has the focus would drop its selection (Chromium's omnibox,
    // #4125).
    if focused(None).await {
        // The focus click below proves its own target.
        if let (Some(wid), None) = (background, target) {
            admit_background(pid, wid, None, BackgroundAction::WindowPointer).await?;
        }
        return Ok(false);
    }

    let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
    if let Some(element) = target {
        // A self-activation is undone, so that a later one still records the user's app.
        let prior_front = KEY_FOCUS.prior();
        let write_target = element.clone();
        let write = move || {
            let element = write_target.as_ptr() as AXUIElementRef;
            let err = unsafe { set_bool_attr_true(element, "AXFocused") };
            if err != kAXErrorSuccess {
                tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
            }
            Ok(err == kAXErrorSuccess)
        };
        let wait = arm();
        let ax_written = run_input(move || {
            hold_focus(
                Some(pid),
                prior_front,
                "focus_by_pixel.AXFocused",
                None,
                write,
            )
        })
        .await
        .unwrap_or(false);
        if (ax_written && focused(Some(wait)).await) || !foreground {
            return Ok(true);
        }
    } else if !foreground || !DesktopMode::foreground() {
        // A successful AX write alone cannot confirm renderer focus.
        let wait = arm();
        match click.send(os, FocusClickMode::BackgroundFocus).await {
            Ok(()) if focused(Some(wait)).await || !foreground => return Ok(true),
            Err(refusal) if !foreground => return Err(refusal),
            _ => {}
        }
    }
    let wait = arm();
    click.send(os, FocusClickMode::ForegroundPress).await?;
    focused(Some(wait)).await;
    Ok(true)
}

/// Longest a pixel focus-click waits for the focused element to cover its
/// point before the keystrokes go out.
const PX_FOCUS_SETTLE: Duration = Duration::from_millis(120);

/// Check once before acting, then immediately and on native focus changes
/// after a write or click. Only the preflight needs to prove the window
/// independently of the focus action's own target check.
async fn check_focus(
    pid: i32,
    window_id: Option<u32>,
    point: (f64, f64),
    target: Option<&RetainedElement>,
    foreground: bool,
    wait: Option<AxWait<'static>>,
) -> bool {
    let require_window = wait.is_none();
    let target = target.cloned();
    let read = move || match &target {
        Some(target) => unsafe {
            element_ptr_holds_keyboard_focus_sync(
                pid,
                window_id,
                target.as_ptr(),
                require_window,
                foreground,
            )
        },
        None => focused_element_holds_point(pid, window_id, point, require_window),
    };
    let Some(wait) = wait else {
        return spawn_blocking(read).await.unwrap_or(false);
    };
    let until = Dispatch::current().limit(Instant::now() + PX_FOCUS_SETTLE);
    await_focus(wait, until, read).await
}

async fn await_focus(
    wait: AxWait<'static>,
    until: Instant,
    mut read: impl FnMut() -> bool + Send + 'static,
) -> bool {
    if Instant::now() >= until {
        return false;
    }
    // A stuck AX reply cannot hold up the caller. The worker only reads
    // and cannot start another probe once the deadline passes.
    let task = spawn_blocking(move || {
        wait.until(until.saturating_duration_since(Instant::now()), |_| {
            (Instant::now() < until && read() && Instant::now() < until).then_some(())
        })
        .is_some()
    });
    matches!(
        tokio::time::timeout_at(until.into(), task).await,
        Ok(Ok(true))
    )
}

/// Whether `target_ptr` or a descendant holds `pid`'s keyboard focus. `require_window` rejects
/// focus in another window. In front (`require_app_focus`) only the app's `AXFocusedUIElement`
/// counts; behind, the element's own `AXFocused` does too, since WebKit leaves an inactive DOM
/// control out.
pub(crate) unsafe fn element_ptr_holds_keyboard_focus_sync(
    pid: i32,
    window_id: Option<u32>,
    target_ptr: usize,
    require_window: bool,
    require_app_focus: bool,
) -> bool {
    let target = target_ptr as crate::ax::bindings::AXUIElementRef;
    let in_window = |element| match window_id {
        Some(wid) if require_window => {
            crate::ax::exact_target::element_window_id(element).is_some_and(|window| window.is(wid))
        }
        _ => true,
    };
    let focused = crate::ax::bindings::focused_element_of_pid(pid);
    if let Some(focused) = &focused {
        if !in_window(**focused) {
            return false;
        }
        if crate::ax::bindings::is_self_or_ancestor(**focused, target) {
            return true;
        }
    }
    !require_app_focus
        && in_window(target)
        && crate::ax::bindings::copy_bool_attr(target, "AXFocused") == Some(true)
}

/// Whether the focused element holds the focus at a window-local pixel (see [`focus_holds_pixel`]),
/// with `require_window` in that exact window. What can't be proven is `false`.
fn focused_element_holds_point(
    pid: i32,
    window_id: Option<u32>,
    (x, y): (f64, f64),
    require_window: bool,
) -> bool {
    use crate::ax::bindings::{
        copy_bool_attr, copy_string_attr, element_at_screen_position, element_screen_rect,
        focused_element_of_pid, Ax,
    };
    use crate::ax::tree::is_web_content_role;
    let Some(wid) = window_id else {
        return false;
    };
    let Ok(frame) = px_frame::resolve_window_px_frame(wid) else {
        return false;
    };
    let ((screen_x, screen_y), _) = frame.to_screen(x, y);
    unsafe {
        let in_window = |element: &Ax| {
            !require_window
                || crate::ax::exact_target::element_window_id(**element)
                    .is_some_and(|window| window.is(wid))
        };
        let Some(focused) = focused_element_of_pid(pid).filter(in_window) else {
            return false;
        };
        let focused_role = copy_string_attr(*focused, "AXRole");
        let hit = element_at_screen_position(pid, screen_x, screen_y).filter(in_window);
        let hit = hit.as_ref();
        let focused_within_hit =
            hit.is_some_and(|hit| crate::ax::bindings::is_self_or_ancestor(*focused, **hit));
        let hit_reports_focus =
            hit.is_some_and(|hit| copy_bool_attr(**hit, "AXFocused") == Some(true));
        let hit_role = hit.and_then(|hit| copy_string_attr(**hit, "AXRole"));
        let hit_is_web_document = (focused_within_hit || hit_reports_focus)
            && hit_role.as_deref().is_some_and(is_web_content_role);
        let evidence = PixelFocusEvidence {
            focused_covers_point: element_screen_rect(*focused)
                .is_some_and(|rect| holds(rect, (screen_x, screen_y))),
            focused_within_hit,
            focused_is_text_input: focused_role
                .as_deref()
                .is_some_and(text::is_text_input_role),
            focused_is_web_document: focused_role.as_deref().is_some_and(is_web_content_role),
            focused_is_window: focused_role.as_deref().is_some_and(is_window_role),
            hit_reports_focus,
            hit_is_web_document,
            hit_is_window: hit_role.as_deref().is_some_and(is_window_role),
        };
        focus_holds_pixel(evidence)
    }
}

/// Whether `role` is a container the whole window sits in: a window or the
/// application itself. Such an element can report `AXFocused` while no
/// particular control holds the caret (Zed and other GPUI apps, #11569).
fn is_window_role(role: &str) -> bool {
    matches!(role, "AXWindow" | "AXApplication")
}

/// What the accessibility tree says about keyboard focus at a pixel.
#[derive(Clone, Copy, Debug)]
struct PixelFocusEvidence {
    /// The application's focused element's rect contains the point.
    focused_covers_point: bool,
    /// The focused element is the element hit-tested at the point, or inside
    /// it (Chromium's omnibox hit-tests to an enclosing `AXGroup`).
    focused_within_hit: bool,
    /// The focused element has a text input role.
    focused_is_text_input: bool,
    /// The focused element is a page, which Chromium reports when its `body` has the focus.
    focused_is_web_document: bool,
    /// The focused element is a window or the application itself, which covers
    /// every point in it without saying which control has the caret (#11569).
    focused_is_window: bool,
    /// The element hit-tested at the point reports `AXFocused` itself.
    hit_reports_focus: bool,
    /// The element at the point is a page: Chromium's cached hit-test can return it for any point
    /// (#9747).
    hit_is_web_document: bool,
    /// The element at the point is a window or the application itself (#11569).
    hit_is_window: bool,
}

/// A pixel holds the focus when its field does. A focused element around the point is not enough:
/// Firefox reports the page while the input in it has no focus (#5384). It must also be the hit
/// element or inside it, or a text input. A page (#9747) or a window (#11569) as the hit or the
/// focus proves nothing.
fn focus_holds_pixel(evidence: PixelFocusEvidence) -> bool {
    (evidence.hit_reports_focus && !evidence.hit_is_web_document && !evidence.hit_is_window)
        || (evidence.focused_covers_point
            && !evidence.focused_is_web_document
            && !evidence.focused_is_window
            && ((evidence.focused_within_hit
                && !evidence.hit_is_web_document
                && !evidence.hit_is_window)
                || evidence.focused_is_text_input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ax::snapshot::AxSnapshot,
        os::{testing::published, State},
    };
    use cua_driver_core::{
        command::{Call, Pixels},
        protocol::ToolResult,
        wire::Operation,
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn a_web_element_point_is_not_rescaled_by_the_screenshot_ratio() {
        // #9155: the point is in window pixels, so the last screenshot's ratio must not apply.
        let store = cua_driver_core::observations::Observations::new();
        let scale = |native| {
            let click = FocusClick {
                pid: 1,
                window_id: Some(2),
                point: (280.0, 510.0),
                parent: &Default::default(),
                native,
            };
            store.screenshot_scale(1, Some(2), &click.call(false))
        };
        assert_eq!(scale(true).unwrap(), 1.0);
        let refusal = published(scale(false).unwrap_err().into());
        assert_eq!(refusal["code"], "screenshot_context_missing");
        store.publish_for_session(1, 2, AxSnapshot::from_nodes(&[]), None, Some(2.5));
        assert_eq!(scale(true).unwrap(), 1.0);
        assert_eq!(scale(false).unwrap(), 2.5);
    }

    #[tokio::test]
    async fn focus_is_checked_even_without_a_notice_but_never_after_expiry() {
        let arm = || AxWait::arm(0, &[AxSignal::FocusedElement]);
        let mut answers = [true].into_iter();
        assert!(
            await_focus(arm(), Instant::now() + Duration::from_secs(1), move || {
                answers.next().unwrap()
            })
            .await
        );
        assert!(!await_focus(arm(), Instant::now(), || panic!("late focus read")).await);
    }

    #[test]
    fn only_the_field_at_the_point_holds_it() {
        let elsewhere = PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: false,
            focused_is_web_document: false,
            focused_is_window: false,
            hit_reports_focus: false,
            hit_is_web_document: false,
            hit_is_window: false,
        };
        let around = PixelFocusEvidence {
            focused_covers_point: true,
            ..elsewhere
        };
        let inside = PixelFocusEvidence {
            focused_within_hit: true,
            ..around
        };
        let field = PixelFocusEvidence {
            focused_is_text_input: true,
            ..inside
        };
        for held in [
            field,
            // Chromium's omnibox: the hit-test returns an enclosing group.
            inside,
            // A text field whose hit-test returns one of its own text runs.
            PixelFocusEvidence {
                focused_within_hit: false,
                ..field
            },
            // Chromium's cached hit-test returns the page for a focused field.
            PixelFocusEvidence {
                hit_is_web_document: true,
                ..field
            },
            // Tauri in the background: only the control reports its focus.
            PixelFocusEvidence {
                focused_is_web_document: true,
                hit_reports_focus: true,
                ..elsewhere
            },
        ] {
            assert!(focus_holds_pixel(held), "{held:?}");
        }
        for missed in [
            // Firefox (#5384): the page around the input has the focus.
            PixelFocusEvidence {
                focused_is_web_document: true,
                ..around
            },
            // Chromium (#9747): the page has it, and the cached hit-test
            // returns the same page for any point.
            PixelFocusEvidence {
                focused_is_web_document: true,
                hit_reports_focus: true,
                hit_is_web_document: true,
                ..inside
            },
            // The same with an ancestor of the page as the hit.
            PixelFocusEvidence {
                focused_is_web_document: true,
                ..inside
            },
            PixelFocusEvidence {
                hit_is_web_document: true,
                ..inside
            },
            // WhatsApp: focus stayed on the transcript above the composer.
            PixelFocusEvidence {
                focused_is_text_input: true,
                ..elsewhere
            },
            // Zed (#11569): the whole window reports the focus, and the hit-test
            // returns the same window for every point in it.
            PixelFocusEvidence {
                focused_is_window: true,
                hit_reports_focus: true,
                hit_is_window: true,
                ..inside
            },
            // The same window as the focus, with an ordinary hit inside it.
            PixelFocusEvidence {
                focused_is_window: true,
                ..inside
            },
        ] {
            assert!(!focus_holds_pixel(missed), "{missed:?}");
        }
    }

    /// No such window or read exists, so every rung refuses before any input,
    /// and the client gets the click's own refusal.
    #[tokio::test]
    async fn a_focus_click_keeps_the_refusal_of_a_click() {
        let state = Arc::new(State::new(false, true, None));
        let (pid, window) = (i32::MAX, u32::MAX);
        for (native, foreground, code) in [
            (false, false, "screenshot_context_missing"),
            (false, true, "screenshot_context_missing"),
            (true, false, "window_not_found"),
            (true, true, "window_not_found"),
        ] {
            let click = json!({
                "pid": pid, "window_id": window, "x": 12, "y": 34, "session": "focus-refusal",
                "delivery_mode": if foreground { "foreground" } else { "background" },
                "action": if foreground { "press" } else { "focus" },
            });
            let pixels = if native {
                Pixels::Native
            } else {
                Pixels::Screenshot
            };
            let expected = state
                .tool(Operation::Click)
                .invoke_typed(click, Default::default(), pixels)
                .await;
            assert_eq!(expected.structured_content.as_ref().unwrap()["code"], code);
            let os = Native {
                state: state.clone(),
            };
            let focus = FocusClick {
                pid: pid as u32,
                window_id: Some(window.into()),
                point: (12.0, 34.0),
                parent: &Call::parse(&json!({"session": "focus-refusal"})),
                native,
            };
            let refused = focus_by_pixel(&os, focus, foreground, None).await;
            assert_eq!(
                json!(ToolResult::from(refused.unwrap_err())),
                json!(expected),
                "native={native} foreground={foreground}"
            );
        }
    }
}
