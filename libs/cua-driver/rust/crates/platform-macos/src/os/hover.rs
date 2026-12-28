// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press.

use super::{
    cover,
    cursor::resolve_cursor_key,
    foreground::{Front, Guard},
    native::Native,
    px_frame,
    refuse::bad_argument,
    screen::desktop_screenshot_point,
    text::{is_chromium_identity, BROWSER_PAGE},
    window_target::native_window_id,
};
use crate::{apps, input, windows};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    desktop_state::{spawn_blocking, Window},
    os::{notes, Aimed, DeliveryOutcome, Hover, Input, PixelPoint, Refusal, RefusalCode},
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

type Act = Aimed<Native, Hover, HoverAim>;

impl Native {
    pub(super) async fn send_hover(&self, input: Input<Self, Hover>) -> Sent {
        if input.desktop {
            return self.hover_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::hover_aim, Self::hover_show).await?;
        act.deliver(self, Self::hover_front, Self::bg_hover, Self::fg_hover)
            .await
    }

    async fn hover_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (x, y) = input.point.ok_or_else(no_point)?;
        let (x, y) = desktop_screenshot_point(&input.call, x, y);
        cover::check("hover", &input.call, vec![(x, y)]).await?;
        let moved = spawn_blocking(move || {
            input::mouse::move_cursor_desktop(x, y).map_err(failed)?;
            Ok::<_, Refusal>(no_tooltip(x, y))
        });
        let sent = DeliveryOutcome::untargeted(ActionTransport::MacosCgEventHid);
        Ok(sent.at(x, y).noted(moved.await.map_err(Refusal::task)??))
    }

    async fn hover_aim(&self, input: &Input<Self, Hover>) -> Result<HoverAim, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (x, y) = input.point.ok_or_else(no_point)?;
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

    async fn hover_show(&self, Aimed { input, aim }: &Act) {
        let key = resolve_cursor_key(&input.call);
        match aim {
            HoverAim::Drawn { to } => self.draw_cursor(&key, None, *to),
            // The drawn cursor follows the real one once that has moved.
            HoverAim::Window { .. } if input.call.delivery.is_foreground() => {}
            HoverAim::Window { id, screen, .. } => self.draw_cursor(&key, Some(*id), *screen),
        }
    }

    /// The window is not brought forward for the pointer, which lands on
    /// whatever is there.
    fn hover_front(&self, act: &Act) -> Option<Front> {
        matches!(act.aim, HoverAim::Window { .. }).then_some(Front::Pointer)
    }
}

impl Native {
    /// It sends no pointer input: AppKit derives hover from the real pointer, and moves posted to a
    /// background app do not reach its tracking areas. An AX action and an Electron page's own
    /// input do work.
    async fn bg_hover(&self, Aimed { input, aim }: Act) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let HoverAim::Window {
            id, screen, local, ..
        } = aim
        else {
            return Ok(drawn());
        };
        let pid = input.pid as i32;
        if apps::frontmost_pid() == Some(pid) {
            return Ok(drawn().note(notes::CURSOR_ONLY));
        }
        let (x, y) = screen;
        let app = spawn_blocking(move || {
            let chromium = is_chromium_identity(&apps::bundle_id_for_pid(pid).unwrap_or_default());
            (chromium, crate::browser::is_electron(pid))
        });
        let revealed = spawn_blocking(move || input::hover::reveal_alternate_ui(pid, id, x, y));
        let (chromium, electron) = app.await.unwrap_or_default();
        // The browser tools hover without the user's pointer. Bench v2 PR-03
        // agents read the general note as the way forward and moved it.
        let nothing_seen = |sent: DeliveryOutcome| {
            if chromium {
                sent.note(BROWSER_PAGE)
            } else {
                sent.note(notes::CURSOR_ONLY)
            }
        };
        if let Some(reveal) = revealed.await.ok().flatten() {
            let shown = reveal.elements_after.saturating_sub(reveal.elements_before);
            let sent = drawn().by("AXShowAlternateUI");
            if reveal.revealed_new_controls() {
                return Ok(sent.note(format!(
                    "This appeared: {shown} hover-only element(s) of {} \"{}\"; hovering \
                     elsewhere hides them.",
                    reveal.role, reveal.label
                )));
            }
            if !chromium {
                return Ok(sent.note(notes::NOTHING_CHANGED));
            }
            return Ok(nothing_seen(drawn()));
        }
        if electron {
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
    fn fg_hover(
        &self,
        _front: &Guard,
        Aimed { input, aim }: &Act,
    ) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let HoverAim::Window {
            id,
            screen,
            local,
            bounds,
        } = aim
        else {
            return Ok(drawn());
        };
        let (pid, (x, y)) = (input.pid as i32, *screen);
        let cover = windows::window_covering(*id, x, y);
        uncovered((pid, *id, bounds), *screen, *local, cover, app_of)?;
        input::mouse::move_cursor_desktop(x, y).map_err(failed)?;
        self.draw_cursor(&resolve_cursor_key(&input.call), Some(*id), *screen);
        let mode = input.call.delivery;
        let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventHid, mode).at(x, y);
        let active = apps::frontmost_pid() == Some(pid);
        Ok(sent.noted(if active { None } else { no_tooltip(x, y) }))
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

fn no_point() -> Refusal {
    bad_argument("a hover needs x and y")
}

fn failed(error: anyhow::Error) -> Refusal {
    Refusal::failed(format!("the pointer did not move: {error}"))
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
    let refusal = match cover {
        windows::Cover::Uncovered => return Ok(()),
        // Closed, minimized, hidden or on another Space.
        windows::Cover::TargetMissing => windows::gone(id),
        windows::Cover::PointOutsideTarget => px_frame::outside(id, local, bounds),
        windows::Cover::Covered(by) => {
            let whole = |(x, y): (f64, f64)| (x.round() as i32, y.round() as i32);
            let app = app_of(by).filter(|name| !name.is_empty() && by.pid != pid as u32);
            let owner = app.unwrap_or_else(|| "the same app".into());
            let detail = format!("window {} of {owner} lies over the point", by.id);
            Refusal::new(RefusalCode::TargetOccluded, detail).at(PixelPoint {
                window: whole(local),
                screen: Some(whole(screen)),
            })
        }
    };
    Err(refusal.target(pid as u32, u64::from(id)))
}

/// Hover tracking reaches an inactive app, but AppKit shows native tooltips
/// only in the active one (VM check: 3/3 with the app active, 0/3 without).
fn no_tooltip(x: f64, y: f64) -> Option<String> {
    let windows = windows::on_screen_descriptions();
    let under = cover::find_window_under_point(&windows, std::process::id() as i32, x, y)?;
    (apps::frontmost_pid() != Some(under.pid)).then(|| {
        format!(
            "{} is not the active app, so it shows hover effects but no native tooltip.",
            under.app_name
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{os::native::State, windows::Cover};
    use cua_driver_core::desktop_state::DesktopMode;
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
            (Cover::TargetMissing, None, "window_not_found", "closed"),
            (
                Cover::PointOutsideTarget,
                None,
                "invalid_arguments",
                "outside window 7",
            ),
            (over(99, 55), Some("Finder"), "target_occluded", "Finder"),
            (over(99, 55), Some("Finder"), "target_occluded", "window 55"),
            (over(42, 9), Some(""), "target_occluded", "the same app"),
        ] {
            let refusal = check(cover, app).expect_err("the point does not show the window");
            assert_eq!(refusal.code(), code, "{cover:?}");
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
                let key = resolve_cursor_key(&cua_driver_core::command::Call::default());
                assert!(key.is_empty());
                assert!(!drawn(true, &key));
            })
            .await;
    }
}
