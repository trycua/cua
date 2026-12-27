// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Put the keyboard focus on the widget at a pixel.

use super::{gate::admit_background, native::Native, px_frame, text};
use crate::{
    ax::{
        bindings::{kAXErrorSuccess, set_bool_attr_true, AXUIElementRef},
        snapshot::RetainedElement,
    },
    key_focus_guard::KEY_FOCUS,
};
use cua_driver_core::{
    background_input::BackgroundAction,
    desktop_state::{spawn_blocking, DesktopMode},
    os_backend::{FocusClick, Refusal},
};
use std::time::Duration;

/// Outcome of focusing a target before dispatching a keyboard tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelFocusOutcome {
    /// The target already held keyboard focus, so no focus action or click ran.
    AlreadyFocused,
    /// Focus was requested through accessibility without posting a real click.
    FocusedAx,
    /// The explicit foreground real-click fallback ran.
    Clicked,
}

impl PixelFocusOutcome {
    /// Whether any focus action ran (`false` when the target already held focus).
    pub(crate) fn acted(self) -> bool {
        !matches!(self, Self::AlreadyFocused)
    }
}

/// Next step after issuing a direct `AXFocused = true` write on a resolved
/// target element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxFocusFollowup {
    /// Poll the target element for focus confirmation; if confirmation times
    /// out in foreground mode, escalate to the real pixel-click fallback.
    AwaitConfirmation { escalate_on_timeout: bool },
    /// The AX write was rejected in foreground mode; escalate immediately to
    /// the real pixel-click fallback without waiting out the settle window.
    ClickNow,
    /// Background mode cannot escalate to a real foreground click; finish now.
    DoneBackground,
}

fn decide_ax_focus_followup(ax_written: bool, foreground: bool) -> AxFocusFollowup {
    if ax_written {
        AxFocusFollowup::AwaitConfirmation {
            escalate_on_timeout: foreground,
        }
    } else if foreground {
        AxFocusFollowup::ClickNow
    } else {
        AxFocusFollowup::DoneBackground
    }
}

/// Keep an existing selection when the exact target already has focus.
/// A retained web element avoids Chromium's cached hit-test of an enclosing
/// web area. Only foreground delivery may fall back to a real click.
pub(crate) async fn focus_by_pixel(
    os: &Native,
    click: FocusClick<'_>,
    foreground: bool,
    target: Option<&RetainedElement>,
) -> Result<PixelFocusOutcome, Refusal> {
    let pid = click.pid as i32;
    let window_id = click.window_id.map(|id| id as u32);
    let (x, y) = click.point;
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
    // The requested field may already hold keyboard focus, for example after
    // a pixel hotkey Cmd+A. Any focus action is then redundant, and the real
    // click fallback would be destructive: Chromium's omnibox hit-tests to an
    // enclosing AXGroup that rejects AXFocused, so the fallback click moved
    // the caret and dropped the selection (#4125).
    let already_focused = match target {
        Some(element) => {
            element_holds_keyboard_focus(pid, window_id, element, true, foreground).await
        }
        None => focused_element_holds_point(pid, window_id, x, y, true).await,
    };
    if already_focused {
        // The focus click below proves its own target.
        if let (Some(wid), None) = (background, target) {
            admit_background(pid, wid, None, BackgroundAction::WindowPointer).await?;
        }
        return Ok(PixelFocusOutcome::AlreadyFocused);
    }

    if let Some(element) = target {
        // Suppress any reflexive self-activation during the background AX focus
        // write so a subsequent foreground activation still records the true
        // prior frontmost app and restores it afterward (matching
        // the click handler's background hit-test focus rung).
        let prior_front = KEY_FOCUS.prior();
        let write_target = element.clone();
        let guard = KEY_FOCUS
            .hold(Some(pid), prior_front, "focus_by_pixel.AXFocused", None)
            .await;
        let ax_written = spawn_blocking(move || {
            let element = write_target.as_ptr() as AXUIElementRef;
            let err = unsafe { set_bool_attr_true(element, "AXFocused") };
            if err != kAXErrorSuccess {
                tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
            }
            err == kAXErrorSuccess
        })
        .await
        .unwrap_or(false);
        guard.finish_async().await;
        match decide_ax_focus_followup(ax_written, foreground) {
            AxFocusFollowup::AwaitConfirmation {
                escalate_on_timeout,
            } => {
                if await_element_focus(pid, window_id, element, foreground).await
                    || !escalate_on_timeout
                {
                    return Ok(PixelFocusOutcome::FocusedAx);
                }
            }
            AxFocusFollowup::DoneBackground => return Ok(PixelFocusOutcome::FocusedAx),
            AxFocusFollowup::ClickNow => {}
        }
    } else if !foreground || !DesktopMode::foreground() {
        // A successful AX write alone cannot confirm renderer focus.
        match click.send(os, false).await {
            Ok(()) if await_pixel_focus(pid, window_id, x, y).await || !foreground => {
                return Ok(PixelFocusOutcome::FocusedAx)
            }
            Err(refusal) if !foreground => return Err(refusal),
            _ => {}
        }
    }
    click.send(os, true).await?;
    match target {
        Some(element) => {
            await_element_focus(pid, window_id, element, foreground).await;
        }
        None => {
            await_pixel_focus(pid, window_id, x, y).await;
        }
    }
    Ok(PixelFocusOutcome::Clicked)
}

/// Longest a pixel focus-click waits for the focused element to cover its
/// point before the keystrokes go out.
const PX_FOCUS_SETTLE: Duration = Duration::from_millis(120);
const PX_FOCUS_POLL: Duration = Duration::from_millis(10);

/// Wait up to [`PX_FOCUS_SETTLE`] for `target` (or a descendant of it) to
/// acquire keyboard focus without issuing a coordinate hit-test; whether it did.
async fn await_element_focus(
    pid: i32,
    window_id: Option<u32>,
    target: &RetainedElement,
    foreground: bool,
) -> bool {
    cua_driver_core::pacing::poll_after(PX_FOCUS_SETTLE, PX_FOCUS_POLL, || {
        element_holds_keyboard_focus(pid, window_id, target, false, foreground)
    })
    .await
}

/// Async wrapper around [`element_ptr_holds_keyboard_focus_sync`].
async fn element_holds_keyboard_focus(
    pid: i32,
    window_id: Option<u32>,
    target: &RetainedElement,
    require_window: bool,
    foreground: bool,
) -> bool {
    let target = target.clone();
    spawn_blocking(move || unsafe {
        element_ptr_holds_keyboard_focus_sync(
            pid,
            window_id,
            target.as_ptr(),
            require_window,
            foreground,
        )
    })
    .await
    .unwrap_or(false)
}

/// Whether `target_ptr` (or a descendant of it) currently holds keyboard focus
/// for `pid`, without issuing a coordinate hit-test.
///
/// With `require_window`, a focused element belonging to another window is
/// rejected and `target_ptr` itself must belong to `window_id` when its own
/// `AXFocused` attribute is accepted. In foreground mode (`require_app_focus`),
/// only the app's `AXFocusedUIElement` counts so a stale or background-only
/// `AXFocused` attribute on a web node cannot suppress the foreground click
/// fallback or post-activation re-focus. In background mode, `target_ptr`'s own
/// `AXFocused == true` is also accepted for WebKit/Tauri views whose
/// `AXFocusedUIElement` omits the DOM control while inactive.
///
/// # Safety
///
/// `target_ptr` must be a valid, live `AXUIElementRef` for the duration of the call.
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
    let focused_in_other_window = focused
        .as_ref()
        .is_some_and(|focused| !in_window(**focused));
    let focused_is_target_or_descendant = !focused_in_other_window
        && focused
            .is_some_and(|focused| crate::ax::bindings::is_self_or_ancestor(*focused, target));
    let target_reports_focus = !focused_in_other_window
        && !focused_is_target_or_descendant
        && !require_app_focus
        && in_window(target)
        && crate::ax::bindings::copy_bool_attr(target, "AXFocused") == Some(true);
    element_focus_matches(ElementFocusEvidence {
        focused_in_other_window,
        focused_is_target_or_descendant,
        target_reports_focus,
        require_app_focus,
    })
}

/// What the accessibility tree says about keyboard focus on a resolved target element.
#[derive(Clone, Copy, Debug)]
struct ElementFocusEvidence {
    /// The app's `AXFocusedUIElement` belongs to a different window than requested.
    focused_in_other_window: bool,
    /// The app's `AXFocusedUIElement` is the target element or a descendant of it.
    focused_is_target_or_descendant: bool,
    /// The target element itself belongs to the requested window (when required)
    /// and reports `AXFocused == true`.
    target_reports_focus: bool,
    /// Require the app's `AXFocusedUIElement` rather than `target.AXFocused` alone.
    require_app_focus: bool,
}

fn element_focus_matches(evidence: ElementFocusEvidence) -> bool {
    !evidence.focused_in_other_window
        && (evidence.focused_is_target_or_descendant
            || (!evidence.require_app_focus && evidence.target_reports_focus))
}

/// Wait up to [`PX_FOCUS_SETTLE`] for the focus-click to land on the point;
/// whether it did.
async fn await_pixel_focus(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    cua_driver_core::pacing::poll_after(PX_FOCUS_SETTLE, PX_FOCUS_POLL, || {
        pixel_focus_landed(pid, window_id, x, y)
    })
    .await
}

/// Confirm that a focus pixel-click actually moved the application's focused
/// element onto the clicked point.
///
/// The background focus-click reports `effect:"unverifiable"`, so this is the
/// read-back that lets [`focus_by_pixel`] decide whether the cheap rung worked
/// or the real-click fallback is still required. It reuses the same
/// window-local-pixels → screen translation the click itself used, so the
/// comparison is in one coordinate space.
///
/// Returns `false` whenever the answer cannot be established (no window id,
/// untranslatable frame, unreadable focused element or rect). That is the
/// conservative direction: an unprovable focus escalates to the stronger rung
/// rather than being reported as success.
async fn pixel_focus_landed(pid: i32, window_id: Option<u32>, x: f64, y: f64) -> bool {
    focused_element_holds_point(pid, window_id, x, y, false).await
}

/// Whether the application's focused element holds keyboard focus at the
/// window-local pixel `(x, y)` of `window_id` (see [`focus_holds_pixel`]).
/// With `require_window`, the focused and hit-tested elements must also belong
/// to that exact window, so focus held by a same-process sibling window that
/// overlaps the point never counts as the requested target. Unprovable answers
/// are `false`.
async fn focused_element_holds_point(
    pid: i32,
    window_id: Option<u32>,
    x: f64,
    y: f64,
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
    tokio::task::spawn_blocking(move || {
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
            let hit_is_web_document = (focused_within_hit || hit_reports_focus)
                && hit
                    .and_then(|hit| copy_string_attr(**hit, "AXRole"))
                    .as_deref()
                    .is_some_and(is_web_content_role);
            let evidence = PixelFocusEvidence {
                focused_covers_point: element_screen_rect(*focused)
                    .is_some_and(|rect| point_within_rect(rect, screen_x, screen_y)),
                focused_within_hit,
                focused_is_text_input: focused_role
                    .as_deref()
                    .is_some_and(text::is_text_input_role),
                focused_is_web_document: focused_role.as_deref().is_some_and(is_web_content_role),
                hit_reports_focus,
                hit_is_web_document,
            };
            focus_holds_pixel(evidence)
        }
    })
    .await
    .unwrap_or(false)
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
    /// The focused element is a web document root (`AXWebArea` /
    /// `AXDocumentWeb`), which Chromium reports when `document.activeElement`
    /// is `body`.
    focused_is_web_document: bool,
    /// The element hit-tested at the point reports `AXFocused` itself.
    hit_reports_focus: bool,
    /// The element hit-tested at the point is a web document root
    /// (`AXWebArea` / `AXDocumentWeb`), e.g. Chromium's `CachingAsyncHitTest`
    /// returning a cached `AXWebArea` whose bounds cover the viewport after
    /// `flush_pending_web_updates` hit-tests empty space (#9747).
    hit_is_web_document: bool,
}

/// Keyboard focus holds a pixel when the field there has it. A focused element
/// whose rect merely encloses the point is not enough: Firefox reports its page
/// document as focused while an input inside it is not, and keys sent then
/// reach the document instead of the input (#5384). So the focused element must
/// also be the hit-tested element (or inside it), or itself be a text input
/// (whose hit-test can return one of its own text runs). The hit-tested
/// element reporting `AXFocused` is enough on its own.
///
/// A web document root (`AXWebArea` / `AXDocumentWeb`) never satisfies either
/// side on its own: when `document.activeElement` is `body`, Chromium reports
/// `AXWebArea` as both `AXFocusedUIElement` and `AXFocused=true`, and its
/// `CachingAsyncHitTest` returns that same `AXWebArea` for any point inside the
/// viewport while `last_hover_bounds_` holds a prior midpoint hit-test (#9747).
fn focus_holds_pixel(evidence: PixelFocusEvidence) -> bool {
    (evidence.hit_reports_focus && !evidence.hit_is_web_document)
        || (evidence.focused_covers_point
            && !evidence.focused_is_web_document
            && ((evidence.focused_within_hit && !evidence.hit_is_web_document)
                || evidence.focused_is_text_input))
}

/// Whether `[x, y, width, height]` (screen coordinates, top-left origin)
/// contains the point. A degenerate rect never contains anything, so an app
/// reporting a zero-sized focused element escalates rather than false-confirms.
fn point_within_rect([rx, ry, rw, rh]: [f64; 4], x: f64, y: f64) -> bool {
    rw > 0.0 && rh > 0.0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

#[cfg(test)]
mod focus_click_tests {
    use crate::{ax::snapshot::AxSnapshot, os::testing::published};
    use cua_driver_core::{observations::Observations, os_backend::FocusClick};

    #[test]
    fn a_web_element_point_is_not_rescaled_by_the_screenshot_ratio() {
        // #9155: web_ax_focus_point returns native window pixels. Without the
        // marker, the driver multiplied them by the last screenshot's downscale
        // ratio (a miss), or refused when the latest read had no screenshot.
        let store = Observations::new();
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
}

#[cfg(test)]
mod pixel_focus_readback_tests {
    use super::{
        decide_ax_focus_followup, element_focus_matches, focus_holds_pixel, point_within_rect,
        AxFocusFollowup, ElementFocusEvidence, PixelFocusEvidence, PixelFocusOutcome,
    };

    #[test]
    fn a_focused_container_around_the_point_does_not_hold_it() {
        // Firefox (#5384): the page document has focus and its rect encloses
        // the input at the point, but the input itself is not focused. Typing
        // there would reach the document, not the field.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: false,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: false,
            hit_is_web_document: false,
        }));
    }

    #[test]
    fn a_focused_web_document_and_cached_web_area_hit_do_not_hold_the_point() {
        // Chromium (#9747): after blur(), AXFocusedUIElement is AXWebArea with
        // AXFocused=true, and CachingAsyncHitTest returns that same AXWebArea
        // for any point inside the viewport after flush_pending_web_updates
        // hit-tests empty page space. That must not short-circuit focusing.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: true,
            hit_is_web_document: true,
        }));
        // Same if the hit-test stops at an ancestor of AXWebArea (e.g. AXScrollArea).
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: false,
            hit_is_web_document: false,
        }));
        // A coarse AXWebArea hit must not vouch for an enclosing non-text AXGroup either.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: false,
            focused_is_web_document: false,
            hit_reports_focus: false,
            hit_is_web_document: true,
        }));
    }

    #[test]
    fn the_field_at_the_point_holds_it() {
        let field = PixelFocusEvidence {
            focused_covers_point: true,
            focused_within_hit: true,
            focused_is_text_input: true,
            focused_is_web_document: false,
            hit_reports_focus: false,
            hit_is_web_document: false,
        };
        assert!(focus_holds_pixel(field));
        // Chromium's omnibox: the hit-test returns an enclosing group.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_is_text_input: false,
            ..field
        }));
        // A text field whose hit-test returns one of its own text runs.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_within_hit: false,
            ..field
        }));
        // An already-focused web text input (e.g. right after Cmd+A) still
        // preserves its selection even if Chromium's cached hit-test returns AXWebArea.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            hit_is_web_document: true,
            ..field
        }));
        // Background web content (Tauri): AXFocusedUIElement does not name
        // the DOM control, but the control reports AXFocused.
        assert!(focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: false,
            focused_is_web_document: true,
            hit_reports_focus: true,
            hit_is_web_document: false,
        }));
    }

    #[test]
    fn focus_elsewhere_does_not_hold_the_point() {
        // WhatsApp: focus stayed on the transcript above the clicked composer.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_is_text_input: true,
            focused_is_web_document: false,
            hit_reports_focus: false,
            hit_is_web_document: false,
        }));
    }

    #[test]
    fn element_focus_matches_requires_exact_target_and_window() {
        // Matching AXFocusedUIElement in the same window counts in both modes.
        for require_app_focus in [false, true] {
            assert!(element_focus_matches(ElementFocusEvidence {
                focused_in_other_window: false,
                focused_is_target_or_descendant: true,
                target_reports_focus: false,
                require_app_focus,
            }));
            // Focus on an enclosing AXWebArea or sibling never matches.
            assert!(!element_focus_matches(ElementFocusEvidence {
                focused_in_other_window: false,
                focused_is_target_or_descendant: false,
                target_reports_focus: false,
                require_app_focus,
            }));
            // Focus in a sibling window is rejected even if target reports AXFocused.
            assert!(!element_focus_matches(ElementFocusEvidence {
                focused_in_other_window: true,
                focused_is_target_or_descendant: false,
                target_reports_focus: true,
                require_app_focus,
            }));
        }
        // Background mode accepts target.AXFocused when AXFocusedUIElement omits
        // the DOM control (WebKit/Tauri); foreground mode requires AXFocusedUIElement.
        assert!(element_focus_matches(ElementFocusEvidence {
            focused_in_other_window: false,
            focused_is_target_or_descendant: false,
            target_reports_focus: true,
            require_app_focus: false,
        }));
        assert!(!element_focus_matches(ElementFocusEvidence {
            focused_in_other_window: false,
            focused_is_target_or_descendant: false,
            target_reports_focus: true,
            require_app_focus: true,
        }));
    }

    #[test]
    fn ax_focus_followup_escalates_in_foreground_and_stops_in_background() {
        assert_eq!(
            decide_ax_focus_followup(true, true),
            AxFocusFollowup::AwaitConfirmation {
                escalate_on_timeout: true,
            }
        );
        assert_eq!(
            decide_ax_focus_followup(true, false),
            AxFocusFollowup::AwaitConfirmation {
                escalate_on_timeout: false,
            }
        );
        assert_eq!(
            decide_ax_focus_followup(false, true),
            AxFocusFollowup::ClickNow
        );
        assert_eq!(
            decide_ax_focus_followup(false, false),
            AxFocusFollowup::DoneBackground
        );
        assert!(!PixelFocusOutcome::AlreadyFocused.acted());
        assert!(PixelFocusOutcome::FocusedAx.acted());
        assert!(PixelFocusOutcome::Clicked.acted());
    }

    #[test]
    fn confirms_a_point_inside_the_focused_element() {
        let composer = [100.0, 800.0, 250.0, 24.0];
        assert!(point_within_rect(composer, 220.0, 812.0));
        assert!(
            point_within_rect(composer, 100.0, 800.0),
            "top-left is inside"
        );
    }

    #[test]
    fn rejects_a_point_outside_the_focused_element() {
        // The WhatsApp case: the click targeted the composer but focus stayed on
        // the transcript above it, so the clicked point is not inside the
        // focused element's rect and the caller must escalate.
        let transcript = [100.0, 100.0, 640.0, 690.0];
        assert!(!point_within_rect(transcript, 220.0, 812.0));
    }

    #[test]
    fn excludes_the_far_edges() {
        let rect = [0.0, 0.0, 10.0, 10.0];
        assert!(!point_within_rect(rect, 10.0, 5.0));
        assert!(!point_within_rect(rect, 5.0, 10.0));
    }

    #[test]
    fn a_degenerate_rect_never_confirms() {
        assert!(!point_within_rect([5.0, 5.0, 0.0, 0.0], 5.0, 5.0));
        assert!(!point_within_rect([5.0, 5.0, -3.0, 10.0], 5.0, 6.0));
    }
}

#[cfg(test)]
mod pixel_focus_refusal_tests {
    use super::*;
    use crate::{ax::snapshot::AxSnapshot, os::native::State};
    use cua_driver_core::authorization::PermissionMode;
    use cua_driver_core::observations::NATIVE_WINDOW_PIXELS_ARG;
    use cua_driver_core::protocol::{Content, ToolResult};
    use cua_driver_core::session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use cua_driver_core::tool::{Tool, ToolDef, ToolRegistry};
    use std::sync::Arc;

    fn unrestricted_context() -> Arc<EffectiveAuthorizationContext> {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap()
    }

    fn first_text(result: &ToolResult) -> &str {
        result
            .content
            .iter()
            .find_map(|content| match content {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("error text")
    }

    struct SeedSnapshotTool {
        def: ToolDef,
        state: Arc<State>,
    }

    #[async_trait::async_trait]
    impl Tool for SeedSnapshotTool {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, args: serde_json::Value) -> ToolResult {
            let pid = args["pid"].as_i64().expect("pid") as i32;
            let wid = args["window_id"].as_u64().expect("window_id");
            let session_id = args.get("_session_id").and_then(serde_json::Value::as_str);
            self.state
                .snapshots
                .publish_for_session(pid, wid, AxSnapshot::from_nodes(&[]), session_id, Some(1.0))
                .expect("snapshot published");
            ToolResult::text("seeded")
        }
    }

    fn test_registry(state: Arc<State>) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry.register_session_tools();
        registry.register(Box::new(SeedSnapshotTool {
            def: ToolDef {
                name: "get_window_state".to_owned(),
                description: "seed a test screenshot snapshot for the dispatched session"
                    .to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "session": {"type": "string"},
                    },
                    "required": ["pid", "window_id"],
                }),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            state: state.clone(),
        }));
        registry.register(Box::new(
            state.tool(cua_driver_core::os_backend::Operation::Click),
        ));
        registry.register(Box::new(
            state.tool(cua_driver_core::os_backend::Operation::TypeText),
        ));
        registry
    }

    #[tokio::test]
    async fn keyboard_pixel_focus_preserves_the_click_refusal_in_both_delivery_modes() {
        // No real window, snapshot, or input: both click rungs must refuse
        // screenshot coordinates before attempting any native delivery.
        let state = Arc::new(State::new(false, true, None));
        let pid = i32::MAX;
        let wid = u32::MAX;
        for foreground in [false, true] {
            let expected = state
                .tool(cua_driver_core::os_backend::Operation::Click)
                .invoke(serde_json::json!({
                    "pid": pid, "window_id": wid, "x": 12, "y": 34,
                    "delivery_mode": if foreground { "foreground" } else { "background" },
                    "action": if foreground { "press" } else { "focus" },
                    "session": "pixel-focus-refusal",
                }))
                .await;
            let structured = expected.structured_content.as_ref().unwrap();
            assert_eq!(structured["code"], "screenshot_context_missing");
            assert_eq!(structured["reason"], "window_never_read");
            let actual = focus_by_pixel(
                &Native {
                    state: state.clone(),
                },
                cua_driver_core::os_backend::FocusClick {
                    pid: pid as u32,
                    window_id: Some(wid.into()),
                    point: (12.0, 34.0),
                    parent: &cua_driver_core::call::Call::parse(
                        &serde_json::json!({"session":"pixel-focus-refusal"}),
                    ),
                    native: false,
                },
                foreground,
                None,
            )
            .await
            .expect_err("unread screenshot coordinates must not reach keyboard delivery");
            assert_eq!(
                serde_json::to_value(ToolResult::from(actual)).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "foreground={foreground}: preserve the entire refusal, including recovery guidance",
            );
        }
    }

    #[tokio::test]
    async fn native_pixel_focus_preserves_the_click_refusal_in_both_delivery_modes() {
        // Native window pixels skip the screenshot-context gate and hit the
        // live-frame refusal instead; both rungs must return it intact.
        let state = Arc::new(State::new(false, true, None));
        let pid = i32::MAX;
        let wid = u32::MAX;
        for foreground in [false, true] {
            let mut click_args = serde_json::json!({
                "pid": pid, "window_id": wid, "x": 12, "y": 34,
                "delivery_mode": if foreground { "foreground" } else { "background" },
                "action": if foreground { "press" } else { "focus" },
                "session": "pixel-focus-refusal-native",
            });
            click_args[NATIVE_WINDOW_PIXELS_ARG] = serde_json::json!(true);
            let expected = state
                .tool(cua_driver_core::os_backend::Operation::Click)
                .invoke(click_args)
                .await;
            let structured = expected.structured_content.as_ref().unwrap();
            assert_eq!(structured["code"], "px_window_not_found");
            let actual = focus_by_pixel(
                &Native {
                    state: state.clone(),
                },
                cua_driver_core::os_backend::FocusClick {
                    pid: pid as u32,
                    window_id: Some(wid.into()),
                    point: (12.0, 34.0),
                    parent: &cua_driver_core::call::Call::parse(
                        &serde_json::json!({"session":"pixel-focus-refusal-native"}),
                    ),
                    native: true,
                },
                foreground,
                None,
            )
            .await
            .expect_err("native pixels for a missing window must not reach keyboard delivery");
            assert_eq!(
                serde_json::to_value(ToolResult::from(actual)).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "foreground={foreground}: preserve the native-pixel refusal verbatim",
            );
        }
    }

    #[tokio::test]
    async fn type_text_dispatch_preserves_pixel_focus_refusal_and_recovery_guidance() {
        let state = Arc::new(State::new(false, true, None));
        let registry = test_registry(state);
        let ctx = unrestricted_context();
        let pid = i32::MAX;
        let wid = u32::MAX;

        // Background without window_id reaches the background focus rung;
        // foreground with window_id bypasses the background gate and reaches
        // the foreground fallback rung.
        for (foreground, window_id) in [(false, None), (true, Some(wid))] {
            let delivery_mode = if foreground {
                "foreground"
            } else {
                "background"
            };
            let action = if foreground { "press" } else { "focus" };
            let mut click_args = serde_json::json!({
                "pid": pid,
                "x": 12,
                "y": 34,
                "delivery_mode": delivery_mode,
                "action": action,
                "session": format!("pixel-focus-click-{delivery_mode}"),
            });
            let mut type_args = serde_json::json!({
                "pid": pid,
                "x": 12,
                "y": 34,
                "text": "hello",
                "delivery_mode": delivery_mode,
                "session": format!("pixel-focus-type-{delivery_mode}"),
            });
            if let Some(id) = window_id {
                click_args["window_id"] = serde_json::json!(id);
                type_args["window_id"] = serde_json::json!(id);
            }

            let expected = registry
                .invoke_with_context("click", click_args, ctx.clone())
                .await;
            let actual = registry
                .invoke_with_context("type_text", type_args, ctx.clone())
                .await;

            assert_eq!(actual.is_error, Some(true), "delivery_mode={delivery_mode}");
            assert!(
                !first_text(&actual).contains("focus pixel-click"),
                "delivery_mode={delivery_mode}: refusal text must not be masked: {}",
                first_text(&actual),
            );
            let structured = actual.structured_content.as_ref().unwrap();
            assert_eq!(structured["code"], "screenshot_context_missing");
            assert_eq!(structured["reason"], "window_never_read");
            assert!(
                structured["hint"]
                    .as_str()
                    .is_some_and(|hint| !hint.is_empty()),
                "delivery_mode={delivery_mode}: preserve producer hint",
            );
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "delivery_mode={delivery_mode}: preserve the full dispatched refusal",
            );
        }

        // Once a screenshot frame exists for the session, a click refuses
        // with px_window_not_found, whose own text names the recovery.
        let session = "pixel-focus-type-missing-window";
        let seed = registry
            .invoke_with_context(
                "get_window_state",
                serde_json::json!({ "pid": pid, "window_id": wid, "session": session }),
                ctx.clone(),
            )
            .await;
        assert_ne!(seed.is_error, Some(true));

        let actual = registry
            .invoke_with_context(
                "type_text",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "x": 12,
                    "y": 34,
                    "text": "hello",
                    "delivery_mode": "foreground",
                    "session": session,
                }),
                ctx,
            )
            .await;
        assert_eq!(actual.is_error, Some(true));
        assert!(
            !first_text(&actual).contains("focus pixel-click"),
            "refusal text must not be masked: {}",
            first_text(&actual),
        );
        let structured = actual.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "px_window_not_found");
        assert!(
            first_text(&actual).contains("list_windows"),
            "the refusal must name the recovery: {}",
            first_text(&actual),
        );
    }
}
