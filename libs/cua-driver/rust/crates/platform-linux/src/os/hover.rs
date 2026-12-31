// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A pointer move without a button press.

use super::{
    budget::foreground_budget,
    cursor,
    element::{checked_x11_screen_point, desktop_input_space, rounded, screenshot_scale},
    refuse::worked,
    Native,
};
use crate::{
    input::{
        action::spawn_blocking_bounded, clamp_hover_dwell, focus_guard::guarded,
        focus_report::with_focus_guard, send_real_pointer_hover, send_virtual_pointer_hover,
        HoverObservation, VirtualPointerHover,
    },
    wayland::{
        agent_seat::{self, Action, DeliveryRoute::Background},
        is_inject_mode, is_wayland, seat_input, window_local_to_output,
    },
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, EvidenceKind},
    desktop_state::spawn_blocking,
    os::{notes, Aimed, DeliveryOutcome, Hover, Input, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::{borrow::Cow, time::Duration};

pub(crate) enum Aim {
    /// Only the drawn cursor moves, to this place on the screen.
    Cursor((f64, f64)),
    Window {
        xid: u64,
        local: (f64, f64),
        screen: Option<(f64, f64)>,
    },
}

type Act = Aimed<Native, Hover, Aim>;

impl Native {
    pub(super) async fn send_hover(&self, input: Input<Self, Hover>) -> Sent {
        if input.desktop {
            return self.hover_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::hover_aim, Self::hover_show).await?;
        self.bg_hover(act).await
    }

    async fn hover_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let at = input
            .call
            .desktop_pixel(input.point.unwrap_or_default(), f64::round);
        let wayland = is_wayland();
        // X11 with dwell_ms: move the user's real pointer, wait, and return
        // what the hover caused (the only way to see a GTK3 tooltip).
        if let Some(dwell_ms) = input.action.dwell_ms.filter(|_| !wayland) {
            let hover = dwell(0, at, Some(dwell_ms));
            let sent = spawn_blocking_bounded("hover", budget(&hover), move |req| {
                send_real_pointer_hover(req, &hover)
            });
            return Ok(observed(worked(sent.await)?, &[]));
        }
        let space = desktop_input_space(&input.call).await?;
        let sent = spawn_blocking_bounded("hover", foreground_budget(0), move |req| {
            crate::desktop::desktop().move_cursor_desktop(req, &space, at)
        });
        worked(sent.await).map(DeliveryOutcome::untargeted)
    }

    async fn hover_aim(&self, input: &Input<Self, Hover>) -> Result<Aim, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        let Some(xid) = input.window_id else {
            return Ok(Aim::Cursor((x, y)));
        };
        let scale = screenshot_scale(&self.state, &input.call, input.pid, Some(xid))?;
        let local = (x * scale, y * scale);
        let screen = if is_wayland() {
            if is_inject_mode() {
                None
            } else {
                let (x, y) = rounded(local);
                let aimed = spawn_blocking(move || window_local_to_output(xid, x, y)).await;
                let (x, y) = worked(aimed)?.point;
                Some((f64::from(x), f64::from(y)))
            }
        } else {
            Some(checked_x11_screen_point(xid, local).await?)
        };
        Ok(Aim::Window { xid, local, screen })
    }

    async fn hover_show(&self, act: &Act) {
        let id = cursor::key(&act.input.call);
        let screen = match &act.aim {
            Aim::Cursor(screen) => {
                OVERLAY.send(&id, OverlayCommand::Unpin);
                Some(*screen)
            }
            Aim::Window { xid, screen, .. } => {
                OVERLAY.send(&id, OverlayCommand::PinAbove(*xid));
                *screen
            }
        };
        if let Some((x, y)) = screen {
            cursor::reveal(&self.state, &id, x, y, false);
        }
    }
}

impl Native {
    /// X11 hovers through a second pointer of the agent's own, and Hyprland
    /// through the lane's agent seat. Neither touches the user's pointer,
    /// focus or stacking. Other desktops have no hover route.
    async fn bg_hover(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        let Aim::Window { xid, local, screen } = aim else {
            return Ok(DeliveryOutcome::untargeted(
                ActionTransport::AgentCursorOverlay,
            ));
        };
        if let Some(screen) = screen.filter(|_| !is_wayland()) {
            let id = cursor::key(&input.call);
            return hover_x11(id, input.pid, xid, rounded(screen), input.action.dwell_ms).await;
        }
        if seat_input::route(input.call.delivery) != Some(Background) {
            return Ok(unseen());
        }
        let owner = input.call.named_cursor().map(str::to_owned);
        let (target, (x, y)) = ((input.pid, xid), local);
        let Ok((_cancellation, dispatch)) =
            seat_input::spawn(&input.call, Background, move |cancel| {
                let hover = Action::Hover { x, y };
                agent_seat::execute(owner, target, hover.into(), Background, None, cancel)
            })
        else {
            return Ok(unseen());
        };
        let transport = ActionTransport::LinuxHyprlandIsolatedInput;
        match dispatch.await.map_err(anyhow::Error::from).flatten() {
            Ok(reply) if reply["ok"] == true => Ok(DeliveryOutcome::untargeted(transport)),
            Ok(_) => Ok(unseen()),
            Err(error) => Err(DeliveryOutcome::untargeted(transport)
                .detail(error.to_string())
                .lost(error.to_string())),
        }
    }
}

/// Only the drawn cursor moved. An app that saw no hover must be named as
/// such: agents trusted an overlay-only move and clicked without the hover
/// the task needed.
fn unseen() -> DeliveryOutcome {
    DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay).note(notes::CURSOR_ONLY)
}

fn dwell(target_window: u64, (x, y): (i32, i32), dwell_ms: Option<u64>) -> VirtualPointerHover {
    VirtualPointerHover {
        target_window,
        x,
        y,
        dwell_ms: clamp_hover_dwell(dwell_ms),
    }
}

fn budget(hover: &VirtualPointerHover) -> Duration {
    foreground_budget(0) + Duration::from_millis(hover.dwell_ms)
}

/// Hover through a second XInput2 master pointer, dwell, and return what it
/// caused.
async fn hover_x11(
    cursor_id: String,
    pid: u32,
    xid: u64,
    at: (i32, i32),
    dwell_ms: Option<u64>,
) -> Result<DeliveryOutcome, Refusal> {
    let hover = dwell(xid, at, dwell_ms);
    let sent = spawn_blocking_bounded("hover", budget(&hover), move |req| {
        guarded(req, Some(pid), || {
            send_virtual_pointer_hover(req, &cursor_id, &hover)
        })
    });
    let (seen, guard) = worked(sent.await)?;
    // Tooltip text from the accessibility tree, when a popup appeared.
    let texts = if seen.popups.is_empty() {
        Vec::new()
    } else {
        spawn_blocking(move || crate::atspi::tooltip_texts(pid))
            .await
            .unwrap_or_default()
    };
    Ok(with_focus_guard(observed(seen, &texts), guard.as_ref()))
}

/// GTK 3 shows a tooltip only to the core pointer.
const TOOLTIP_NEEDS_DESKTOP: &str =
    "Nothing visible changed. A tooltip may need the real pointer: \
     hover with scope:\"desktop\" and dwell_ms if the user agrees.";

/// What an X11 hover showed: one atomic observation, so no later call has to
/// assume where a pointer was left.
fn observed(seen: HoverObservation, tooltips: &[String]) -> DeliveryOutcome {
    let own_pointer = seen.hover_device_id.is_some();
    let appeared = if tooltips.is_empty() {
        let popups = seen.popups.iter().map(|shown| shown.popup.describe());
        popups.collect::<Vec<_>>()
    } else {
        let quoted = tooltips.iter().map(|text| format!("tooltip \"{text}\""));
        quoted.collect()
    };
    let note: Cow<str> = if !appeared.is_empty() {
        format!("This appeared: {}.", appeared.join(", ")).into()
    } else if own_pointer {
        TOOLTIP_NEEDS_DESKTOP.into()
    } else {
        notes::NOTHING_CHANGED.into()
    };
    let transport = if own_pointer {
        ActionTransport::LinuxX11MpxUinput
    } else {
        ActionTransport::LinuxXTest
    };
    let mut sent = DeliveryOutcome::untargeted(transport).note(note);
    if let Some(pct) = seen.effect.region_diff_pct {
        let changed = format!("{pct:.1}% of the pixels around the point changed");
        sent = sent.evidence(EvidenceKind::ScreenshotComparison, changed);
    }
    match seen.popups.into_iter().find_map(|shown| shown.image) {
        Some(frame) => sent.image(frame),
        None => sent,
    }
}

#[cfg(test)]
#[test]
fn a_hover_reports_what_it_showed_and_which_pointer_moved() {
    use crate::input::{HoverPopup, PopupWindow};
    let seen = |own: bool, popup: bool| HoverObservation {
        popups: Vec::from_iter(popup.then(|| {
            HoverPopup {
                popup: PopupWindow {
                    window: 7,
                    x: 1,
                    y: 2,
                    width: 30,
                    height: 10,
                    title: String::new(),
                    pid: Some(5),
                },
                image: Some(
                    cua_driver_core::image_utils::RgbaFrame::from_bgra(vec![1, 2, 3, 255], 1, 1)
                        .unwrap(),
                ),
            }
        })),
        hover_device_id: own.then_some(14),
        ..Default::default()
    };
    let shown = observed(seen(true, true), &["AB-1234".to_owned()]);
    assert_eq!(shown.record.transport, ActionTransport::LinuxX11MpxUinput);
    assert_eq!(shown.notes, ["This appeared: tooltip \"AB-1234\"."]);
    assert_eq!(shown.image.unwrap().pixels, [1, 2, 3, 255]);

    let none = observed(seen(true, false), &[]);
    assert_eq!(none.notes, [TOOLTIP_NEEDS_DESKTOP]);
    let real = observed(seen(false, false), &[]);
    assert_eq!(real.record.transport, ActionTransport::LinuxXTest);
    assert_eq!(real.notes, [notes::NOTHING_CHANGED]);
}
