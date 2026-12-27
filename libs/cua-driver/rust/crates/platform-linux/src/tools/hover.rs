// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. An overlay move never presses a button.

use super::backend::Native;
use cua_driver_core::{
    action_record::ActionTransport,
    os_backend::{DeliveryOutcome, Refusal},
};
use serde_json::json;

use super::impl_::{
    desktop_refusal, foreground_budget, input_refusal, linux_input_refusal, resolve_cursor_key,
    reveal_pointer_action_for, screenshot_scale, spawn_blocking_bounded,
};
use super::seat_input;
use crate::wayland::agent_seat::{self, Action, DeliveryRoute::Background};
use cursor_overlay::{OverlayCommand, OVERLAY};

impl Native {
    pub(super) async fn move_pointer(
        &self,
        hover: cua_driver_core::os_backend::Hover,
    ) -> Result<DeliveryOutcome, Refusal> {
        let cua_driver_core::os_backend::Hover {
            call,
            point: (x, y),
            desktop,
            dwell_ms,
            window,
        } = hover;
        if desktop {
            let xi = x.round() as i32;
            let yi = y.round() as i32;
            let wayland = crate::wayland::is_wayland();
            // X11 with dwell_ms: move the user's real pointer, wait, and return
            // what the hover caused (the only way to see a GTK3 tooltip).
            if !wayland {
                if let Some(dwell) = dwell_ms {
                    return desktop_hover_x11((xi, yi), dwell).await;
                }
            }
            let transport = spawn_blocking_bounded("hover", foreground_budget(0), move |req| {
                // Only the Wayland routes read the input space.
                let space = if wayland {
                    crate::wayland::DesktopInputSpace::current()?
                } else {
                    crate::wayland::DesktopInputSpace::default()
                };
                crate::desktop::desktop().move_cursor_desktop(req, &space, (xi, yi))
            })
            .await
            .map_err(Refusal::task)?
            .map_err(desktop_refusal)?;
            return Ok(DeliveryOutcome::untargeted(
                transport,
                format!("Moved the real desktop pointer to ({xi}, {yi})."),
            ));
        }
        if let Some(window) = window {
            return self
                .move_over_window(&call, window.pid, window.id, (x, y), dwell_ms)
                .await;
        }
        let cursor_id = resolve_cursor_key(&call);
        OVERLAY.send(&cursor_id, OverlayCommand::Unpin);
        // End pointing upper-left (45°) — matches Swift's
        // `AgentCursor.animateAndWait(endAngleDegrees: 45)` convention so the
        // overlay arrow settles to the natural macOS-style pose.
        // Use the acknowledged animation path so a first-ever move seeds and
        // displays the session cursor just as reliably as a coordinate click.
        reveal_pointer_action_for(&self.state, &cursor_id, x, y, false);
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::AgentCursorOverlay,
            format!(
                "Agent cursor '{cursor_id}' moved to ({x:.1}, {y:.1}); the user pointer was unchanged."
            ),
        ))
    }

    /// `target: {kind: "window", pid, window_id}`: x/y are window screenshot
    /// pixels, as for `click`. Moves the agent cursor over that point and, on
    /// Hyprland, hovers the app there through the lane's agent seat (`HOVER`),
    /// which never touches the user's pointer, focus or stacking.
    async fn move_over_window(
        &self,
        call: &cua_driver_core::call::Call,
        pid: u32,
        xid: u64,
        (mut x, mut y): (f64, f64),
        dwell_ms: Option<u64>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (shot_x, shot_y) = (x, y);
        let scale = screenshot_scale(&self.state, call, pid, Some(xid))?;
        x *= scale;
        y *= scale;
        let screen = if crate::wayland::is_wayland() {
            let (lx, ly) = (x.round() as i32, y.round() as i32);
            let aimed = tokio::task::spawn_blocking(move || {
                crate::wayland::window_local_to_output(xid, lx, ly)
            })
            .await
            .map_err(Refusal::task)?
            .map_err(input_refusal)?;
            Some((aimed.point.0 as f64, aimed.point.1 as f64))
        } else {
            tokio::task::spawn_blocking(move || super::impl_::window_local_to_screen(xid, x, y))
                .await
                .ok()
                .and_then(Result::ok)
        };
        let cursor_id = resolve_cursor_key(call);
        OVERLAY.send(&cursor_id, OverlayCommand::PinAbove(xid));
        if let Some((sx, sy)) = screen {
            reveal_pointer_action_for(&self.state, &cursor_id, sx, sy, false);
        }
        let over = format!(
            "Agent cursor '{cursor_id}' moved over window {xid} at ({shot_x:.0}, {shot_y:.0})"
        );
        if !crate::wayland::is_wayland() {
            if let Some(screen) = screen {
                return hover_x11(cursor_id, pid, xid, screen, dwell_ms, &over).await;
            }
        }
        if seat_input::route(call.delivery) != Some(Background) {
            return Ok(window_hover(&over, HoverOutcome::Unavailable));
        }
        let owner = call.named_cursor().map(str::to_owned);
        let hover = Action::Hover { x, y };
        let Ok((_cancellation, dispatch)) = seat_input::spawn(call, Background, move |cancel| {
            agent_seat::execute(owner, (pid, xid), hover.into(), Background, None, cancel)
        }) else {
            return Ok(window_hover(&over, HoverOutcome::Unavailable));
        };
        let outcome = match dispatch.await {
            Ok(Ok(reply)) if reply["ok"] == true => HoverOutcome::Delivered,
            Ok(Ok(_)) => HoverOutcome::Unavailable,
            Ok(Err(error)) => HoverOutcome::Unknown(error.to_string()),
            Err(error) => HoverOutcome::Unknown(error.to_string()),
        };
        Ok(window_hover(&over, outcome))
    }
}

/// `scope: "desktop"` with `dwell_ms` on X11: a real-pointer hover with the
/// same atomic observation as the background hover.
async fn desktop_hover_x11(at: (i32, i32), dwell_ms: u64) -> Result<DeliveryOutcome, Refusal> {
    let hover = crate::input::VirtualPointerHover {
        target_window: 0,
        x: at.0,
        y: at.1,
        dwell_ms: crate::input::clamp_hover_dwell(Some(dwell_ms)),
    };
    let budget = foreground_budget(0) + std::time::Duration::from_millis(hover.dwell_ms);
    let observed = spawn_blocking_bounded("hover", budget, move |req| {
        crate::input::send_real_pointer_hover(req, &hover)
    })
    .await
    .map_err(Refusal::task)?
    .map_err(|error| hover_refusal(error, "desktop hover"))?;
    let over = format!("Moved the real desktop pointer to ({}, {})", at.0, at.1);
    Ok(x11_hover(&over, &observed, &[]))
}

/// X11: hover through a second XInput2 master pointer (background) or the
/// user's real pointer (foreground), dwell, and return what it caused.
async fn hover_x11(
    cursor_id: String,
    pid: u32,
    xid: u64,
    screen: (f64, f64),
    dwell_ms: Option<u64>,
    over: &str,
) -> Result<DeliveryOutcome, Refusal> {
    let hover = crate::input::VirtualPointerHover {
        target_window: xid,
        x: screen.0.round() as i32,
        y: screen.1.round() as i32,
        dwell_ms: crate::input::clamp_hover_dwell(dwell_ms),
    };
    let budget = foreground_budget(0) + std::time::Duration::from_millis(hover.dwell_ms);
    let observed = spawn_blocking_bounded("hover", budget, move |req| {
        crate::input::focus_guard::guarded(req, Some(pid), || {
            crate::input::send_virtual_pointer_hover(req, &cursor_id, &hover)
        })
        .map(|(observation, _)| observation)
    })
    .await
    .map_err(Refusal::task)?
    .map_err(|error| hover_refusal(error, over))?;
    // Tooltip text from the accessibility tree, when a popup appeared.
    let texts = if observed.popups.is_empty() {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(move || crate::atspi::tooltip_texts(pid))
            .await
            .unwrap_or_default()
    };
    Ok(x11_hover(over, &observed, &texts))
}

#[derive(Debug, PartialEq)]
enum HoverOutcome {
    /// The app received pointer enter and motion on Cua's agent seat.
    Delivered,
    /// No background hover route on this desktop (not Hyprland with the
    /// Cua plugin, or a foreground request), or the route refused before
    /// sending anything.
    Unavailable,
    /// The route failed after it may have sent input.
    Unknown(String),
}

/// What to tell the agent after a window-target move. An app that saw no
/// hover must be named as such: the 6 Nov Omarchy run showed agents trusting
/// an overlay-only move and clicking without the hover the task needed.
fn window_hover(over: &str, outcome: HoverOutcome) -> DeliveryOutcome {
    match outcome {
        HoverOutcome::Delivered => DeliveryOutcome::untargeted(
            ActionTransport::LinuxHyprlandIsolatedInput,
            format!(
                "{over}, and hovered the app there through Cua's own input seat; the user's \
                 pointer, focus and windows did not change. Hover styles, hover-only controls \
                 and tooltips react to it. Call get_window_state to see them."
            ),
        ),
        HoverOutcome::Unknown(error) => DeliveryOutcome::untargeted(
            ActionTransport::LinuxHyprlandIsolatedInput,
            format!(
                "{over}. The background hover may or may not have reached the app ({error}); \
                 read the window again before relying on it."
            ),
        ),
        HoverOutcome::Unavailable => DeliveryOutcome::untargeted(
            ActionTransport::AgentCursorOverlay,
            format!("{over}; the user's pointer did not move.{NO_HOVER_NOTE}"),
        ),
    }
}

/// Refusals of the X11 hover keep the click route's codes: an occluded or
/// out-of-window point is refused before any input is sent.
fn hover_refusal(error: anyhow::Error, over: &str) -> Refusal {
    match linux_input_refusal(error) {
        Refusal::Failed(error) => Refusal::other(
            "hover_failed",
            error.to_string(),
            json!({ "hover_delivered": false }),
        ),
        refusal => refusal
            .with("hover_delivered", false)
            .with("moved_overlay", over),
    }
}

/// What the agent reads after an X11 hover: one atomic observation, so no
/// later call has to assume where a pointer was left.
fn x11_hover(
    over: &str,
    obs: &crate::input::HoverObservation,
    tooltip_text: &[String],
) -> DeliveryOutcome {
    let foreground = obs.hover_device_id.is_none();
    let mut text = if foreground {
        format!(
            "{over}; moved the user's REAL pointer there (scope desktop) and waited {} ms.",
            obs.dwelled_ms
        )
    } else {
        format!(
            "{over}, and hovered the app there through Cua's own second pointer, then waited {} ms; \
             the user's pointer, focus and windows did not change.",
            obs.dwelled_ms
        )
    };
    if tooltip_text.is_empty() && obs.popups.is_empty() {
        text.push_str(" No tooltip or popup appeared.");
        if !foreground {
            text.push_str(
                " [code hover_tooltip_not_shown] Enter, leave and motion reached the app (hover \
                 styles and hover-only controls react), but GTK3 shows a tooltip only for the \
                 user's own pointer, so a hover tooltip cannot appear for this background \
                 pointer. To read a tooltip, repeat as hover {scope:\"desktop\", x, y, dwell_ms} \
                 (desktop screenshot pixels): it moves the user's real pointer for dwell_ms \
                 and returns the tooltip's pixels.",
            );
        }
    } else if !tooltip_text.is_empty() {
        text.push_str(&format!(
            " Tooltip text: {}.",
            tooltip_text
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else {
        text.push_str(&format!(
            " {} appeared (its pixels are attached).",
            obs.popups
                .iter()
                .map(|p| p.popup.describe())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(pct) = obs.effect.region_diff_pct {
        text.push_str(&format!(
            " {pct:.1}% of the pixels around the point changed."
        ));
        if obs.popups.is_empty() && tooltip_text.is_empty() && pct < 0.5 {
            text.push_str(" Nothing visible reacted; hover-only controls may need get_window_state to confirm.");
        }
    }
    text.push_str(
        " This pointer is not held for you: a later click or type call must carry its own target \
         (element_token or x/y); read hover-revealed controls with get_window_state now.",
    );
    let transport = if foreground {
        ActionTransport::LinuxXTest
    } else {
        ActionTransport::LinuxX11MpxUinput
    };
    let shown = obs.popups.iter().filter_map(|popup| popup.png.as_deref());
    shown.fold(
        DeliveryOutcome::untargeted(transport, text),
        DeliveryOutcome::image,
    )
}

/// What a window-target move that delivered no hover means for the agent.
const NO_HOVER_NOTE: &str = " The app saw no hover: only the drawn agent cursor moved. To \
     reveal hover-only controls, read them with get_window_state and act on their element \
     tokens; for a web page use the browser tools. A desktop-scope hover moves the user's \
     real pointer, so use it only when nobody is using this screen.";

#[cfg(test)]
mod hover_outcome_tests {
    use super::*;
    use crate::input::hover::HoverPopup;
    use crate::input::{HoverObservation, PopupWindow};

    fn observation(foreground: bool) -> HoverObservation {
        HoverObservation {
            popups: vec![HoverPopup {
                popup: PopupWindow {
                    window: 7,
                    x: 1,
                    y: 2,
                    width: 30,
                    height: 10,
                    title: String::new(),
                    pid: Some(5),
                },
                png: Some(vec![1, 2, 3]),
            }],
            dwelled_ms: 620,
            hover_device_id: (!foreground).then_some(14),
            ..Default::default()
        }
    }

    #[test]
    fn background_hover_reports_tooltip_text_and_never_the_users_pointer() {
        let outcome = x11_hover("moved", &observation(false), &["AB-1234".to_owned()]);
        let text = &outcome.summary;
        assert!(text.contains("Tooltip text: \"AB-1234"), "{text}");
        assert!(text.contains("did not change"), "{text}");
        assert!(text.contains("must carry its own target"), "{text}");
        assert!(!text.contains("REAL pointer"), "{text}");
        // The popup's pixels ride along as an image.
        let shown = serde_json::to_string(&outcome.more).unwrap();
        assert!(shown.contains("\"image\""), "{shown}");
        assert_eq!(outcome.record.transport, ActionTransport::LinuxX11MpxUinput);
    }

    #[test]
    fn foreground_hover_says_it_moved_the_real_pointer() {
        let outcome = x11_hover("moved", &observation(true), &[]);
        assert!(outcome.summary.contains("REAL pointer"));
        assert_eq!(outcome.record.transport, ActionTransport::LinuxXTest);
    }

    #[test]
    fn a_window_hover_says_whether_the_app_saw_it() {
        use ActionTransport::{AgentCursorOverlay, LinuxHyprlandIsolatedInput};
        for (outcome, transport, said) in [
            (
                HoverOutcome::Delivered,
                LinuxHyprlandIsolatedInput,
                "through Cua's own input seat",
            ),
            (
                HoverOutcome::Unavailable,
                AgentCursorOverlay,
                "saw no hover",
            ),
            (
                HoverOutcome::Unknown("timeout".into()),
                LinuxHyprlandIsolatedInput,
                "may or may not have reached",
            ),
        ] {
            let unavailable = outcome == HoverOutcome::Unavailable;
            let hover = window_hover("moved", outcome);
            assert_eq!(hover.record.transport, transport);
            assert_eq!(
                hover.record.actual_delivery,
                Some(cua_driver_core::action_record::ActualDelivery::NotApplicable)
            );
            let text = &hover.summary;
            assert!(text.contains(said), "{text}");
            assert_eq!(text.contains("saw no hover"), unavailable, "{text}");
        }
    }
}

#[cfg(test)]
mod session_cursor_target_tests {
    use super::super::impl_::ToolState;
    use super::reveal_pointer_action_for;
    #[test]
    fn pointer_position_survives_an_unavailable_overlay() {
        let state = ToolState::new();
        reveal_pointer_action_for(&state, "no-renderer", 123.0, 456.0, true);

        let cursor = state
            .cursor_registry
            .get("no-renderer")
            .expect("pointer action records its position independently of rendering");
        assert!(cursor.enabled, "input must revive its agent cursor");
        assert_eq!(cursor.position, Some((123.0, 456.0)));
    }
}
