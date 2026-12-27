// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press.

use super::{
    cover, cursor::resolve_cursor_key, native::Native, px_frame, screen::desktop_screenshot_point,
    text::is_chromium_identity, window_target::native_window_id,
};
use crate::{apps, input, windows};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::ActionTransport,
    desktop_state::{spawn_blocking, Window},
    os_backend::{
        BadArgument, Cover, DeliveryOutcome, Event, Hover, Input, InputFault, Note, Perform,
        Refusal,
    },
};
use cursor_overlay::{OverlayCommand, OVERLAY};

pub(crate) enum HoverAim {
    /// No window: only the drawn cursor moves.
    Drawn { to: (f64, f64) },
    Window {
        id: u32,
        screen: (f64, f64),
        local: (f64, f64),
        bounds: windows::WindowBounds,
    },
}

fn drawn() -> DeliveryOutcome {
    DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay)
}

#[async_trait]
impl Perform<Hover> for Native {
    type Aim = HoverAim;

    async fn on_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input
            .point
            .ok_or(BadArgument::ElementOrPointRequired { tool: "hover" })?;
        let (x, y) = desktop_screenshot_point(x, y);
        cover::check("hover", &input.call, vec![(x, y)]).await?;
        let moved = spawn_blocking(move || input::mouse::move_cursor_desktop(x, y)).await;
        moved.map_err(Refusal::task)?.map_err(failed)?;
        let sent = DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid);
        Ok(sent.at(x, y).noted(no_tooltip(x, y).await))
    }

    async fn aim(&self, input: &Input<Self, Hover>) -> Result<HoverAim, Refusal> {
        let (x, y) = input
            .point
            .ok_or(BadArgument::ElementOrPointRequired { tool: "hover" })?;
        let Some(id) = native_window_id(input.window_id)? else {
            if !self.state.cursor_overlay_available {
                return Err(self.state.cursor_overlay_unavailable());
            }
            return Ok(HoverAim::Drawn { to: (x, y) });
        };
        let pid = input.pid as i32;
        let ratio = self.screenshot_scale(&input.call, pid, Some(id))?;
        let (frame, _) = px_frame::resolve_or_refuse(pid, id).await?;
        let (screen, local) = frame.to_screen(x * ratio, y * ratio);
        px_frame::refuse_outside(id, local, &frame.bounds)?;
        Ok(HoverAim::Window {
            id,
            screen,
            local,
            bounds: frame.bounds,
        })
    }

    async fn show(&self, input: &Input<Self, Hover>, aim: &HoverAim) {
        let key = resolve_cursor_key(&input.call);
        match aim {
            HoverAim::Drawn { to } => self.draw_cursor(&key, None, *to),
            // The drawn cursor follows the real one once that has moved.
            HoverAim::Window { .. } if input.call.delivery.is_foreground() => {}
            HoverAim::Window { id, screen, .. } => self.draw_cursor(&key, Some(*id), *screen),
        }
    }

    /// It sends no pointer input: AppKit derives hover (tracking areas,
    /// tooltips) from the real pointer, and pointer-move events posted to a
    /// background app do not reach its tracking areas (VM check, 11 Oct 2026:
    /// BenchLab saw no hover through the SkyLight, public or both routes).
    /// What does work there is an AX action, and an Electron page's own input.
    async fn behind(
        &self,
        input: Input<Self, Hover>,
        aim: HoverAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let HoverAim::Window {
            id, screen, local, ..
        } = aim
        else {
            return Ok(drawn());
        };
        let pid = input.pid as i32;
        if apps::frontmost_pid() == Some(pid) {
            return Ok(drawn().note(Note::CursorOnly));
        }
        let (x, y) = screen;
        let chromium = spawn_blocking(move || {
            is_chromium_identity(&apps::bundle_id_for_pid(pid).unwrap_or_default())
        });
        let revealed = spawn_blocking(move || input::hover::reveal_alternate_ui(pid, id, x, y));
        let chromium = chromium.await.unwrap_or(false);
        // The browser tools hover without the user's pointer. Bench v2 PR-03
        // agents read the general note as the way forward and moved it.
        let nothing_seen = |sent: DeliveryOutcome| {
            sent.note(if chromium {
                Note::UseBrowserTools {
                    pid: input.pid,
                    window: Some(id.into()),
                }
            } else {
                Note::CursorOnly
            })
        };
        if let Some(reveal) = revealed.await.ok().flatten() {
            let shown = reveal.elements_after.saturating_sub(reveal.elements_before);
            let sent = drawn().by("AXShowAlternateUI");
            if reveal.revealed_new_controls() {
                let what = format!(
                    "{shown} hover-only element(s) of {} \"{}\"; hovering elsewhere hides them",
                    reveal.role, reveal.label
                );
                return Ok(sent.note(Note::Appeared(what)));
            }
            if !chromium {
                return Ok(sent.note(Note::NothingChanged));
            }
            return Ok(nothing_seen(drawn()));
        }
        let electron = spawn_blocking(move || crate::browser::is_electron(pid)).await;
        if electron.unwrap_or(false) {
            let js = input::hover::electron_hover_js(id, local.0, local.1);
            let reply = crate::browser::execute_main(&js, pid).await;
            if reply.is_ok_and(|reply| input::hover::electron_hover_delivered(&reply)) {
                return Ok(drawn().by("webContents.sendInputEvent"));
            }
        }
        Ok(nothing_seen(drawn()))
    }

    /// The real pointer: the only way to a hover-only control or a tooltip of
    /// a window the user is not about to use.
    async fn in_front(
        &self,
        input: Input<Self, Hover>,
        aim: HoverAim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let HoverAim::Window {
            id,
            screen,
            local,
            bounds,
        } = aim
        else {
            return Ok(drawn());
        };
        let (pid, (x, y)) = (input.pid as i32, screen);
        // The window is not brought forward for the pointer, which lands on
        // whatever is there.
        let moved = spawn_blocking(move || {
            let cover = windows::window_covering(id, x, y);
            let target = (pid, id, &bounds);
            match uncovered(target, screen, local, cover, app_of) {
                Ok(()) => input::mouse::move_cursor_desktop(x, y).map_err(failed),
                Err(refusal) => Err(refusal),
            }
        });
        moved.await.map_err(Refusal::task)??;
        self.draw_cursor(&resolve_cursor_key(&input.call), Some(id), screen);
        let mode = input.call.delivery;
        let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventHid, mode).at(x, y);
        if apps::frontmost_pid() == Some(pid) {
            return Ok(sent);
        }
        Ok(sent.noted(no_tooltip(x, y).await))
    }
}

impl Native {
    /// Move the drawn cursor, over `window` if there is one. The agent's own
    /// desktop has none to draw: its cursor key is empty.
    fn draw_cursor(&self, key: &str, window: Option<u32>, (x, y): (f64, f64)) {
        if !self.state.cursor_overlay_available || key.is_empty() {
            return;
        }
        let pin = window.map_or(OverlayCommand::Unpin, |id| {
            OverlayCommand::PinAbove(id.into())
        });
        OVERLAY.send(key, pin);
        self.state.cursor_registry.aim(key, x, y);
    }
}

fn failed(error: anyhow::Error) -> Refusal {
    Refusal::failed(format!("The pointer did not move: {error}"))
}

fn app_of(window: Window) -> Option<String> {
    let id = u32::try_from(window.id).ok()?;
    windows::describe_window(id).map(|window| window.app_name)
}

/// Whether the real pointer reaches window `id` at `screen`. The `cover` was
/// read just now; `app_of` names the app of the window on top.
fn uncovered(
    (pid, id, bounds): (i32, u32, &windows::WindowBounds),
    screen: (f64, f64),
    local: (f64, f64),
    cover: windows::Cover,
    app_of: impl FnOnce(Window) -> Option<String>,
) -> Result<(), Refusal> {
    let pid = pid as u32;
    let whole = |(x, y): (f64, f64)| (x.round() as i32, y.round() as i32);
    let fault = match cover {
        windows::Cover::Uncovered => return Ok(()),
        // Closed, minimized, hidden or on another Space.
        windows::Cover::TargetMissing => InputFault::WindowOwner {
            pid,
            window: id.into(),
            owner: None,
        },
        windows::Cover::PointOutsideTarget => InputFault::PointOutside {
            window: id.into(),
            screen: whole(screen),
            at: whole(local),
            bounds: [bounds.x, bounds.y, bounds.width, bounds.height]
                .map(|edge| edge.round() as i32),
        },
        windows::Cover::Covered(by) => InputFault::Occluded {
            event: Event::Move,
            window: id.into(),
            pid: Some(pid),
            screen,
            same_app: by.pid == pid,
            by: Cover {
                window: by.id,
                pid: Some(by.pid),
                app: app_of(by).filter(|name| !name.is_empty()),
                title: None,
                layer: None,
                bounds: None,
                host: None,
            },
        },
    };
    Err(fault.into())
}

/// The app that owns the frontmost ordinary window under a desktop point,
/// when that app is not the active one. The driver's own windows (cursor
/// overlay) are skipped.
fn inactive_app_under_point(x: f64, y: f64) -> Option<String> {
    let own = std::process::id() as i32;
    let under = crate::windows::on_screen_descriptions()
        .into_iter()
        .find(|w| {
            w.layer == 0
                && w.is_on_screen
                && w.pid != own
                && x >= w.bounds.x
                && x < w.bounds.x + w.bounds.width
                && y >= w.bounds.y
                && y < w.bounds.y + w.bounds.height
        })?;
    (crate::apps::frontmost_pid() != Some(under.pid)).then_some(under.app_name)
}

/// Hover tracking reaches an inactive app, but AppKit shows native tooltips
/// only in the active one (VM check: 3/3 with the app active, 0/3 without).
async fn no_tooltip(x: f64, y: f64) -> Option<Note> {
    let under = spawn_blocking(move || inactive_app_under_point(x, y));
    let app = under.await.ok().flatten()?;
    Some(Note::NoTooltip { app })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{os::native::State, windows::Cover};
    use cua_driver_core::{desktop_state::DesktopMode, os_backend::Operation};
    use std::sync::Arc;

    #[test]
    fn the_real_pointer_moves_only_to_a_point_the_window_shows() {
        let bounds = windows::WindowBounds {
            x: 100.0,
            y: 200.0,
            width: 300.0,
            height: 200.0,
        };
        let check = |cover, app: Option<&str>| {
            let target = (42, 7, &bounds);
            uncovered(target, (120.0, 240.0), (20.0, 40.0), cover, |_| {
                app.map(str::to_owned)
            })
        };
        assert!(check(Cover::Uncovered, None).is_ok());
        let over = |pid, id| Cover::Covered(Window { pid, id });
        for (cover, app, code, said) in [
            (
                Cover::TargetMissing,
                None,
                "window_not_found",
                "list_windows",
            ),
            (
                Cover::PointOutsideTarget,
                None,
                "point_outside_window",
                "outside window 7",
            ),
            (over(99, 55), Some("Finder"), "target_occluded", "Finder"),
            (
                over(99, 55),
                Some("Finder"),
                "target_occluded",
                "another app's",
            ),
            (over(42, 9), Some(""), "target_occluded", "of this app"),
        ] {
            let refusal = check(cover, app).expect_err("the point does not show the window");
            assert_eq!(refusal.code().as_deref(), Some(code), "{cover:?}");
            assert!(refusal.to_string().contains(said), "{refusal}");
        }
    }

    #[tokio::test]
    async fn the_cursor_is_drawn_only_with_an_overlay_and_a_key() {
        let drawn = |overlay: bool, key: &str| {
            let os = Native {
                state: Arc::new(State::new(overlay, true, None)),
            };
            os.draw_cursor(key, Some(7), (10.0, 20.0));
            os.state.cursor_registry.get(key).is_some()
        };
        assert!(!drawn(false, "session-a"));
        DesktopMode::Foreground
            .scope(async {
                let key = resolve_cursor_key(&cua_driver_core::call::Call::default());
                assert!(key.is_empty());
                assert!(!drawn(true, &key));
            })
            .await;
    }

    #[tokio::test]
    async fn window_hover_does_not_refuse_when_overlay_is_unavailable() {
        use cua_driver_core::tool::Tool;
        let state = Arc::new(State::new(false, true, None));
        for delivery_mode in [None, Some("foreground")] {
            let mut args = serde_json::json!({
                "pid": 1,
                "window_id": 2,
                "x": 10,
                "y": 20,
                "session": "test",
            });
            if let Some(mode) = delivery_mode {
                args["delivery_mode"] = serde_json::json!(mode);
            }
            let result = state.tool(Operation::Hover).invoke(args).await;
            let code = result
                .structured_content
                .as_ref()
                .and_then(|v| v["code"].as_str());
            assert_eq!(
                code,
                Some("screenshot_context_missing"),
                "delivery_mode={delivery_mode:?}: {result:?}"
            );
        }
    }
}
