// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{Os, Refusal};
use crate::{
    command::{Call, DeliveryMode, Pixels},
    element_token::ResolvedElement,
    observations::SnapshotPayload,
    security_prompt::PromptInput,
};
use cua_driver_contract::{ScrollBy, ScrollDirection};
use std::sync::Arc;

pub struct Key {
    pub key: String,
    pub modifiers: Vec<String>,
    /// Hold the background lock across the check, the keys and the readback.
    pub locked: bool,
}

pub struct Text {
    pub text: String,
    /// The pause between characters, if the caller asked for one.
    pub delay_ms: Option<u64>,
    pub locked: bool,
}

/// One action on one resolved target. A token's window takes precedence over
/// an inferred one.
pub struct Input<B: Os, T> {
    pub call: Call,
    pub action: T,
    pub desktop: bool,
    pub pid: u32,
    pub window_id: Option<u64>,
    pub element: ResolvedElement<<B::Snapshot as SnapshotPayload>::Element>,
    pub point: Option<(f64, f64)>,
}
impl<B: Os, T> Input<B, T> {
    /// The focus point is already in native pixels after capture admission
    /// or an implicit region transform. A second scale would miss the control.
    pub fn focus_click(&self, window_id: Option<u64>) -> Option<FocusClick<'_>> {
        Some(FocusClick {
            pid: self.pid,
            window_id,
            point: self.point?,
            native: self.call.pixels == Pixels::Native,
            parent: &self.call,
        })
    }

    pub fn index(&self) -> Option<usize> {
        match &self.element {
            ResolvedElement::None => None,
            ResolvedElement::Element { element_index, .. } => Some(*element_index),
        }
    }
}
/// Maximum number of waypoints accepted by `drag.path`.
pub const MAX_DRAG_WAYPOINTS: usize = 400;

/// A press at the first waypoint, held continuously through every waypoint to
/// the last. `path` always holds at least two finite points.
#[derive(Clone)]
pub struct Drag {
    pub path: crate::drag_path::DragPath,
    pub button: String,
    pub modifiers: Vec<String>,
    pub duration_ms: u64,
}

impl<B: Os> Input<B, Drag> {
    /// Both ends, scaled from the caller's pixels.
    pub fn ends(&self, ratio: f64) -> [(f64, f64); 2] {
        scale_points([self.action.path.start(), self.action.path.end()], ratio)
    }

    /// All ordered waypoints, scaled from the caller's pixels.
    pub fn waypoints(&self, ratio: f64) -> Vec<(f64, f64)> {
        self.action
            .path
            .waypoints()
            .iter()
            .map(|&(x, y)| (x * ratio, y * ratio))
            .collect()
    }
}
pub fn scale_points<const N: usize>(points: [(f64, f64); N], ratio: f64) -> [(f64, f64); N] {
    points.map(|(x, y)| (x * ratio, y * ratio))
}
pub struct Scroll {
    pub direction: ScrollDirection,
    pub by: ScrollBy,
    pub amount: usize,
}

impl Scroll {
    /// Content coordinates in screen order. Right and down are positive.
    pub fn delta(&self, step: i32) -> (i32, i32) {
        match self.direction {
            ScrollDirection::Up => (0, -step),
            ScrollDirection::Down => (0, step),
            ScrollDirection::Right => (step, 0),
            ScrollDirection::Left => (-step, 0),
        }
    }
}

/// The longest wait for a focus click to take effect before keys follow it.
pub const FOCUS_CLICK_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

/// A keyboard tool's preliminary click uses the same snapshot, session,
/// coordinate transform and structured refusals as a standalone click.
pub struct FocusClick<'a> {
    pub pid: u32,
    pub window_id: Option<u64>,
    pub point: (f64, f64),
    /// `point` is in native window pixels, not screenshot pixels.
    pub native: bool,
    pub parent: &'a Call,
}

impl FocusClick<'_> {
    pub fn call(&self, foreground: bool) -> Call {
        let mut call = self.parent.clone();
        call.delivery = if foreground {
            DeliveryMode::Foreground
        } else {
            DeliveryMode::BackgroundStrict
        };
        call.pixels = if self.native {
            Pixels::Native
        } else {
            Pixels::Screenshot
        };
        // Placing the focus never answers a security prompt.
        call.prompt = PromptInput::Refuse;
        call.capture_id = None;
        call.desktop_read = None;
        call
    }

    pub async fn send<B: Os>(&self, os: &B, foreground: bool) -> Result<(), Refusal> {
        let call = self.call(foreground);
        let desktop = call.desktop_scope && self.pid == 0;
        if !desktop {
            os.admit_pid(self.pid, call.prompt)?;
        }
        let focus_only = os.capabilities().focus_without_press && !foreground;
        let click = Input {
            call,
            action: Click {
                button: "left".into(),
                count: 1,
                modifiers: Vec::new(),
                action: if focus_only { "focus" } else { "press" }.into(),
                debug_image_out: None,
                recorded: None,
                hold: None,
            },
            desktop,
            pid: self.pid,
            window_id: self.window_id,
            element: ResolvedElement::None,
            point: Some(self.point),
        };
        os.click(click).await?;
        if !crate::desktop_state::DesktopMode::foreground() {
            os.settle_focus_click(self.window_id, foreground).await;
        }
        Ok(())
    }
}

/// A pointer move without a button press. Without a window it moves only the
/// drawn cursor.
pub struct Hover {
    pub dwell_ms: Option<u64>,
}

/// The native receiver is pinned at press time. Cleanup never re-resolves a
/// token, reads a screenshot or needs to acquire foreground authority.
pub struct Button {
    pub gesture: i64,
    pub target: super::WindowTarget,
    pub receiver: u64,
    pub name: String,
    pub screen: (f64, f64),
    pub local: (f64, f64),
}

impl Button {
    pub fn sent(&self, route: crate::action_record::ActionTransport) -> super::DeliveryOutcome {
        super::DeliveryOutcome::sent(route, crate::action_record::ActualDelivery::Background)
            .at(self.screen.0, self.screen.1)
    }
    pub fn new(
        target: super::WindowTarget,
        receiver: u64,
        name: String,
        screen: (f64, f64),
        local: (f64, f64),
    ) -> Self {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT: AtomicI64 = AtomicI64::new(1);
        Self {
            target,
            receiver,
            name,
            screen,
            local,
            gesture: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    Down,
    Up,
}

pub struct Click {
    pub hold: Option<Hold>,
    pub button: String,
    pub count: usize,
    pub modifiers: Vec<String>,
    pub action: String,
    /// Where to write an image of the clicked point, for diagnostics.
    pub debug_image_out: Option<String>,
    /// Set when the call's turn is being recorded. A backend that moves the
    /// aim while it prepares the target captures the final one here.
    pub recorded: Option<Arc<crate::recording::DispatchClick>>,
}

impl<B: Os> Input<B, Click> {
    /// Recording precedes admission. Use the named image's own transform even
    /// if a newer screenshot has since replaced the window's default scale.
    pub(crate) fn recording_point(&self, os: &B) -> Option<(f64, f64)> {
        use crate::capture_runtime::CaptureTarget;
        let (x, y) = self.point?;
        if let Some(id) = &self.call.capture_id {
            let captures = os.captures()?;
            let binding = captures.session_binding(self.call.session()).ok()?;
            let capture = captures
                .read_for_perception(id.parse().ok()?, &binding)
                .ok()?;
            let target = if self.desktop {
                CaptureTarget::PrimaryDesktop
            } else {
                CaptureTarget::Window {
                    pid: self.pid,
                    window_id: self.window_id?,
                }
            };
            return (capture.target() == &target)
                .then(|| capture.screenshot_to_action().apply(x, y));
        }
        if self.desktop || self.call.desktop_frame {
            return Some((x, y));
        }
        let scale = os
            .snapshots()
            .screenshot_scale(self.pid as i32, self.window_id, &self.call)
            .ok()?;
        Some((x * scale, y * scale))
    }
}

impl<B: Os, T> Input<B, T> {
    /// A named capture is independent of the latest frame in this session.
    /// A click can instead supply its already-verified size at its native
    /// hit-test and defer spending the id for an accessibility-only attempt.
    pub async fn admit_pixels(
        &self,
        os: &B,
        preview: bool,
        path: &[(f64, f64)],
    ) -> Result<crate::capture_runtime::CaptureActionAdmission, Refusal> {
        let invalid = || {
            Refusal::new(
                super::RefusalCode::InvalidArguments,
                "capture_id requires pixel coordinates and an exact window or desktop target.",
            )
        };
        let point = self.point.ok_or_else(invalid)?;
        if self.index().is_some() || !self.desktop && self.call.desktop_frame {
            return Err(invalid());
        }
        let window = if self.desktop {
            None
        } else {
            Some(super::WindowTarget::new(
                self.pid,
                self.window_id.ok_or_else(invalid)?,
            ))
        };
        let service = os.captures().ok_or_else(invalid)?;
        let native = os.clone();
        let live = crate::desktop_state::spawn_blocking(move || native.action_size(window))
            .await
            .map_err(Refusal::task)??;
        service.admit_pixels(&self.call, window, live, point, path, preview)
    }
}
