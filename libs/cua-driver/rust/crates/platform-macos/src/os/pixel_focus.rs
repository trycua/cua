// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Put the keyboard focus on the widget at a pixel.

use super::{
    click::{link::holds, POINT_NOT_FOCUSED},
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

#[derive(Clone, Copy, Debug)]
pub(super) enum FocusOutcome {
    AlreadyFocused,
    FocusedAx,
    Pressed(FocusClickMode),
}

impl FocusOutcome {
    pub(super) fn acted(self) -> bool {
        !matches!(self, Self::AlreadyFocused)
    }

    /// Restoring the user's focus after a routed press can deactivate the target window.
    pub(super) fn used_background_pointer(self) -> bool {
        matches!(self, Self::Pressed(FocusClickMode::BackgroundPress))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FocusNext {
    Settle,
    Press(FocusClickMode),
    Refuse,
}

fn background_focus_next(foreground: bool, result: Result<(), &Refusal>) -> FocusNext {
    match result {
        Ok(()) => FocusNext::Settle,
        Err(_) if foreground => FocusNext::Press(FocusClickMode::ForegroundPress),
        Err(refusal)
            if refusal
                .fault()
                .is_some_and(|fault| fault.reason == Some(POINT_NOT_FOCUSED)) =>
        {
            FocusNext::Press(FocusClickMode::BackgroundPress)
        }
        Err(_) => FocusNext::Refuse,
    }
}

/// Match the window pixels used by the click. Without a screenshot, let the
/// click report its own refusal instead of checking focus at an unscaled point.
fn native_focus_point(os: &Native, click: &FocusClick<'_>) -> Option<(f64, f64)> {
    if click.native {
        return Some(click.point);
    }
    let window_id = click.window_id?;
    let pid = click.pid as i32;
    let scale = os
        .state
        .snapshots
        .screenshot_context(pid, Some(window_id), click.parent.session())
        .ok()?
        .scale;
    Some((click.point.0 * scale, click.point.1 * scale))
}

/// Focus the widget at a point, preserving the selection of an already focused field.
pub(super) async fn focus_by_pixel(
    os: &Native,
    click: FocusClick<'_>,
    foreground: bool,
    target: Option<&RetainedElement>,
) -> Result<FocusOutcome, Refusal> {
    let pid = click.pid as i32;
    let window_id = click.window_id.map(|id| id as u32);
    let point = if target.is_none() {
        native_focus_point(os, &click)
    } else {
        None
    };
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
        return Ok(FocusOutcome::AlreadyFocused);
    }

    let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
    let mut press = FocusClickMode::ForegroundPress;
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
            return Ok(FocusOutcome::FocusedAx);
        }
    } else if !foreground || !DesktopMode::foreground() {
        // A successful AX write alone cannot confirm renderer focus.
        let wait = arm();
        let result = click.send(os, FocusClickMode::BackgroundFocus).await;
        match background_focus_next(foreground, result.as_ref().copied()) {
            FocusNext::Settle => {
                if focused(Some(wait)).await || !foreground {
                    return Ok(FocusOutcome::FocusedAx);
                }
            }
            FocusNext::Press(mode) => press = mode,
            FocusNext::Refuse => result?,
        }
    }
    let wait = arm();
    click.send(os, press).await?;
    focused(Some(wait)).await;
    Ok(FocusOutcome::Pressed(press))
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
    point: Option<(f64, f64)>,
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
        None => point.is_some_and(|point| {
            focused_element_holds_point(pid, window_id, point, require_window)
        }),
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
        let hit_role = hit_role_for_focus(focused_within_hit, hit_reports_focus, || {
            hit.and_then(|hit| copy_string_attr(**hit, "AXRole"))
        });
        let evidence = PixelFocusEvidence {
            focused_covers_point: element_screen_rect(*focused)
                .is_some_and(|rect| holds(rect, (screen_x, screen_y))),
            focused_within_hit,
            focused_role: focused_role.as_deref(),
            hit_reports_focus,
            hit_role: hit_role.as_deref(),
        };
        focus_holds_pixel(evidence)
    }
}

/// An unrelated hit cannot prove focus, so spare the AXRole round trip.
fn hit_role_for_focus(
    focused_within_hit: bool,
    hit_reports_focus: bool,
    read_role: impl FnOnce() -> Option<String>,
) -> Option<String> {
    (focused_within_hit || hit_reports_focus)
        .then(read_role)
        .flatten()
}

/// These containers can report `AXFocused` without identifying the control
/// that holds the caret (Zed and other GPUI apps, #11569).
pub(super) fn is_window_role(role: &str) -> bool {
    matches!(role, "AXWindow" | "AXSheet" | "AXApplication")
}

/// What the accessibility tree says about keyboard focus at a pixel.
#[derive(Clone, Copy, Debug)]
struct PixelFocusEvidence<'a> {
    /// The application's focused element's rect contains the point.
    focused_covers_point: bool,
    /// The focused element is the element hit-tested at the point, or inside
    /// it (Chromium's omnibox hit-tests to an enclosing `AXGroup`).
    focused_within_hit: bool,
    focused_role: Option<&'a str>,
    /// The element hit-tested at the point reports `AXFocused` itself.
    hit_reports_focus: bool,
    hit_role: Option<&'a str>,
}

/// A pixel holds the focus when its field does. A focused element around the point is not enough:
/// Firefox reports the page while the input in it has no focus (#5384). It must also be the hit
/// element or inside it, or a text input. A page (#9747) or a window (#11569) as the hit or the
/// focus proves nothing.
fn focus_holds_pixel(evidence: PixelFocusEvidence<'_>) -> bool {
    let container = |role: &str| is_window_role(role) || crate::ax::tree::is_web_content_role(role);
    if evidence.hit_reports_focus && !evidence.hit_role.is_some_and(container) {
        return true;
    }
    if !evidence.focused_covers_point {
        return false;
    }
    if evidence.focused_role.is_some_and(text::is_text_input_role) {
        return true;
    }
    evidence.focused_within_hit
        && !evidence.focused_role.is_some_and(container)
        && !evidence.hit_role.is_some_and(container)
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
    fn focus_preflight_checks_the_same_native_window_point_as_the_click() {
        let os = Native {
            state: Arc::new(State::new(false, true, None)),
        };
        let parent = Call::parse(&json!({"session": "focus-scale"}));
        let check = |native, window_id| {
            let click = FocusClick {
                pid: 1,
                window_id,
                point: (200.0, 300.0),
                parent: &parent,
                native,
            };
            native_focus_point(&os, &click)
        };
        assert_eq!(check(false, Some(2)), None);
        assert_eq!(check(false, None), None);
        assert_eq!(check(true, Some(2)), Some((200.0, 300.0)));
        os.state.snapshots.publish_for_session(
            1,
            2,
            AxSnapshot::from_nodes(&[]),
            parent.session(),
            Some(2.0),
        );
        assert_eq!(check(false, Some(2)), Some((400.0, 600.0)));
        assert_eq!(check(false, None), None);
        assert_eq!(check(true, Some(2)), Some((200.0, 300.0)));
    }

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
    fn only_a_refused_point_focus_can_retry_with_a_background_press() {
        let missed = Refusal::background("nothing takes focus").reason(POINT_NOT_FOCUSED);
        assert_eq!(
            background_focus_next(false, Err(&missed)),
            FocusNext::Press(FocusClickMode::BackgroundPress)
        );
        assert_eq!(
            background_focus_next(true, Err(&missed)),
            FocusNext::Press(FocusClickMode::ForegroundPress)
        );
        for refusal in [
            Refusal::new(cua_driver_core::os::RefusalCode::WindowNotFound, "gone"),
            Refusal::background(POINT_NOT_FOCUSED).reason("pointer_reading_toolkit"),
            Refusal::background(POINT_NOT_FOCUSED),
        ] {
            assert_eq!(
                background_focus_next(false, Err(&refusal)),
                FocusNext::Refuse
            );
            assert_eq!(
                background_focus_next(true, Err(&refusal)),
                FocusNext::Press(FocusClickMode::ForegroundPress)
            );
        }
        for foreground in [false, true] {
            assert_eq!(background_focus_next(foreground, Ok(())), FocusNext::Settle);
        }
    }

    #[test]
    fn only_a_background_press_invalidates_a_held_key_scope() {
        use FocusOutcome::*;
        assert!(!AlreadyFocused.acted());
        assert!(!AlreadyFocused.used_background_pointer());
        for outcome in [FocusedAx, Pressed(FocusClickMode::ForegroundPress)] {
            assert!(outcome.acted());
            assert!(!outcome.used_background_pointer());
        }
        let pressed = Pressed(FocusClickMode::BackgroundPress);
        assert!(pressed.acted());
        assert!(pressed.used_background_pointer());
    }

    #[test]
    fn only_window_containers_are_window_roles() {
        for role in ["AXWindow", "AXSheet", "AXApplication"] {
            assert!(is_window_role(role), "{role}");
        }
        for role in [
            "AXTextField",
            "AXGroup",
            "AXButton",
            "AXWebArea",
            "AXDocumentWeb",
        ] {
            assert!(!is_window_role(role), "{role}");
        }
    }

    #[test]
    fn only_a_hit_that_can_prove_focus_reads_its_role() {
        assert_eq!(
            hit_role_for_focus(false, false, || panic!("unrelated hit")),
            None
        );
        for (inside, reports) in [(true, false), (false, true), (true, true)] {
            let role = hit_role_for_focus(inside, reports, || Some("AXSheet".into()));
            assert_eq!(role.as_deref(), Some("AXSheet"));
        }
    }

    #[test]
    fn only_the_field_at_the_point_holds_it() {
        let elsewhere = PixelFocusEvidence {
            focused_covers_point: false,
            focused_within_hit: false,
            focused_role: None,
            hit_reports_focus: false,
            hit_role: None,
        };
        let around = PixelFocusEvidence {
            focused_covers_point: true,
            ..elsewhere
        };
        let inside = PixelFocusEvidence {
            focused_within_hit: true,
            hit_role: Some("AXGroup"),
            ..around
        };
        let field = PixelFocusEvidence {
            focused_role: Some("AXTextField"),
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
            // Tauri in the background: only the control reports its focus.
            PixelFocusEvidence {
                focused_role: Some("AXWebArea"),
                hit_reports_focus: true,
                hit_role: Some("AXTextField"),
                ..elsewhere
            },
        ] {
            assert!(focus_holds_pixel(held), "{held:?}");
        }
        // WhatsApp: focus stayed on the transcript above the composer.
        assert!(!focus_holds_pixel(PixelFocusEvidence {
            focused_role: Some("AXTextField"),
            ..elsewhere
        }));
        for role in ["AXWebArea", "AXWindow", "AXSheet", "AXApplication"] {
            let container = Some(role);
            // A focused field still counts when the hit-test returns its page (#9747).
            assert!(focus_holds_pixel(PixelFocusEvidence {
                hit_role: container,
                ..field
            }));
            for missed in [
                // Firefox (#5384): the page around the input has the focus.
                PixelFocusEvidence {
                    focused_role: container,
                    ..around
                },
                PixelFocusEvidence {
                    focused_role: container,
                    ..inside
                },
                PixelFocusEvidence {
                    hit_role: container,
                    ..inside
                },
                PixelFocusEvidence {
                    hit_role: container,
                    hit_reports_focus: true,
                    ..elsewhere
                },
                // Zed (#11569): the same focused window is hit at every point.
                PixelFocusEvidence {
                    focused_role: container,
                    hit_role: container,
                    hit_reports_focus: true,
                    ..inside
                },
            ] {
                assert!(!focus_holds_pixel(missed), "{missed:?}");
            }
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
