// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The agent cursor overlay, in four layers:
//!
//! 1. [`state`]: every session's cursor and how it moves.
//! 2. [`raster`]: one cursor drawn into one small tile, from the pictures in
//!    `art`.
//! 3. [`host`]: the process-wide [`OVERLAY`], its thread and its clock.
//! 4. An [`OverlaySurface`] per OS, in the platform crates, that puts tiles
//!    on screen in click-through windows.

mod art;
pub mod capture_exclusion;
pub mod host;
pub mod raster;
pub mod settings;
pub mod state;
pub mod tools;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

pub use art::is_body_color;
pub use host::{
    draws_cursor, Blank, Concealed, Display, Opened, OverlayHost, OverlaySurface, SurfaceLost,
    OVERLAY, RESTACK_EVERY,
};
pub use raster::{
    sanitize_session_label, session_fill, Pose, Tile, BADGE_CENTER_X, BADGE_HEIGHT,
    BADGE_MAX_WIDTH, BADGE_TOP,
};
pub use state::{ease_out, AgentCursorState, GLIDE_SECS};

/// The session that owns a cursor. `"default"` is the anonymous cursor, which
/// no session end removes.
pub type SessionKey = String;

pub const DEFAULT_CURSOR_KEY: &str = "default";

/// A change to one session's cursor. Points are pointer hotspots.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayCommand {
    /// Glide to a point.
    MoveTo {
        x: f64,
        y: f64,
    },
    /// Follow the pointer to a point without a glide.
    SnapTo {
        x: f64,
        y: f64,
    },
    /// Click at a point.
    ClickPulse {
        x: f64,
        y: f64,
    },
    /// Hold or release the button.
    SetPressed(bool),
    /// The session acted without pointing: show its cursor and restart the
    /// idle clock.
    Touch,
    /// An action began: show what the session does until some time after
    /// `EndWork`.
    BeginWork(AgentCursorState),
    EndWork,
    /// Show this state whatever the session does, such as while its host waits
    /// for an approval. `None` follows the session's actions again.
    SetState(Option<AgentCursorState>),
    SetEnabled(bool),
    /// Stack the cursor directly above a window.
    PinAbove(u64),
    /// Back to the top of the normal windows.
    Unpin,
    SetSessionLabel(String),
    SetSessionLabelVisible(bool),
}

/// `--cursor-reduced-motion`: whether the cursor snaps instead of gliding and
/// shows a click as a still rim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReducedMotion {
    /// Follow the system, where the overlay can read its setting.
    #[default]
    Auto,
    On,
    Off,
}

impl ReducedMotion {
    pub fn applies(self, system: bool) -> bool {
        match self {
            Self::Auto => system,
            Self::On => true,
            Self::Off => false,
        }
    }
}

/// Overlay settings from the command line.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorConfig {
    /// `--no-overlay` turns it off for the whole process.
    pub enabled: bool,
    pub reduced_motion: ReducedMotion,
    /// `--idle-hide-ms`: rest this long before fading out; 0 never fades.
    pub idle_hide_ms: f64,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reduced_motion: ReducedMotion::Auto,
            idle_hide_ms: cua_driver_core::agent_cursor::default_idle_hide_ms(),
        }
    }
}

/// What the tools know about one session's cursor without asking the overlay,
/// which may be off.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorRecord {
    pub enabled: bool,
    pub position: Option<(f64, f64)>,
}

/// Every session's [`CursorRecord`].
#[derive(Default)]
pub struct CursorRegistry {
    records: Mutex<HashMap<SessionKey, CursorRecord>>,
}

impl CursorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    // Check the tombstone under the lock. Input still in flight when a session
    // ends cannot bring its cursor back after cleanup removed it.
    fn update(&self, id: &str, change: impl FnOnce(&mut CursorRecord)) {
        if id.is_empty() || !cua_driver_core::desktop_state::Dispatch::draw_cursor() {
            return;
        }
        let mut records = self.records.lock().unwrap();
        if !cua_driver_core::session::is_session_ended(id) {
            change(records.entry(id.to_owned()).or_insert(CursorRecord {
                enabled: true,
                position: None,
            }));
        }
    }

    pub fn get(&self, id: &str) -> Option<CursorRecord> {
        self.records.lock().unwrap().get(id).cloned()
    }

    pub fn position(&self, id: &str) -> Option<(f64, f64)> {
        self.get(id)?.position
    }

    pub fn sessions(&self) -> Vec<SessionKey> {
        self.records.lock().unwrap().keys().cloned().collect()
    }

    /// Record a move and tell an embedding host about it.
    pub fn update_position(&self, id: &str, x: f64, y: f64) {
        self.update(id, |record| record.position = Some((x, y)));
        Self::emit_cursor_event(id, x, y, false);
    }

    /// Tell an embedding host about a press.
    fn note_press(&self, id: &str, x: f64, y: f64) {
        Self::emit_cursor_event(id, x, y, true);
    }

    /// Tell an embedding host about a cursor that shows nowhere here.
    pub fn emit_cursor_event(id: &str, x: f64, y: f64, pressed: bool) {
        use cua_driver_core::cursor_hook::{
            cursor_hook_enabled, push_cursor_event, CursorHookEvent,
        };
        if cursor_hook_enabled()
            && !id.is_empty()
            && !cua_driver_core::session::is_session_ended(id)
        {
            push_cursor_event(CursorHookEvent {
                cursor_id: id.to_owned(),
                x,
                y,
                pressed,
            });
        }
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) {
        self.update(id, |record| record.enabled = enabled);
    }

    /// Turn `id`'s cursor on, in case it was turned off.
    pub fn show(&self, id: &str) {
        self.set_enabled(id, true);
        OVERLAY.send(id, OverlayCommand::SetEnabled(true));
    }

    /// Glide `id`'s cursor to the point an action is aimed at. The action never
    /// waits for it, and a cursor that is off stays off.
    pub fn aim(&self, id: &str, x: f64, y: f64) {
        if id.is_empty() || !x.is_finite() || !y.is_finite() {
            return;
        }
        self.update_position(id, x, y);
        OVERLAY.send(id, OverlayCommand::MoveTo { x, y });
    }

    /// Keep `id`'s cursor under a pointer that is already there, as in a drag.
    pub fn follow(&self, id: &str, x: f64, y: f64) {
        self.update_position(id, x, y);
        OVERLAY.send(id, OverlayCommand::SnapTo { x, y });
    }

    /// Follow a drag that takes `duration_ms` in `steps`, with the button held
    /// until it ends or its action is dropped.
    pub async fn drag(
        &self,
        id: &str,
        from: (f64, f64),
        to: (f64, f64),
        duration_ms: u64,
        steps: usize,
    ) {
        let path = cua_driver_core::drag_path::DragPath::new(from, to, steps);
        self.drag_path(id, &path, duration_ms).await;
    }

    /// Follow a straight or multi-point drag path over `duration_ms`, with the
    /// button held until it ends or its action is dropped.
    pub async fn drag_path(
        &self,
        id: &str,
        path: &cua_driver_core::drag_path::DragPath,
        duration_ms: u64,
    ) {
        if id.is_empty() {
            return;
        }
        let _held = PressedVisualGuard::new(|command| {
            OVERLAY.send(id, command);
        });
        let pause = path.pause(Duration::from_millis(duration_ms));
        let start = path.start();
        self.follow(id, start.0, start.1);
        let points: Vec<_> = path.points().collect();
        let last = points.len().saturating_sub(1);
        for (idx, (x, y)) in points.into_iter().enumerate() {
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
            self.follow(id, x, y);
            if idx == last {
                break;
            }
        }
    }

    /// Show a click of `id`'s cursor.
    pub fn click(&self, id: &str, x: f64, y: f64) {
        self.note_press(id, x, y);
        OVERLAY.send(id, OverlayCommand::ClickPulse { x, y });
    }

    /// Forget an ended session. The anonymous cursor stays.
    pub fn remove(&self, id: &str) {
        if id != DEFAULT_CURSOR_KEY {
            self.records.lock().unwrap().remove(id);
        }
    }
}

/// Where a keyboard or text action places its session cursor: the explicit
/// element or pixel target, else the cursor's remembered position, else the
/// target window's centre, else the current pointer. A bad geometry read is
/// skipped.
pub fn keyboard_cursor_target(
    explicit: Option<(f64, f64)>,
    remembered: Option<(f64, f64)>,
    window_center: Option<(f64, f64)>,
    current_pointer: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    [explicit, remembered, window_center, current_pointer]
        .into_iter()
        .flatten()
        .find(|(x, y)| x.is_finite() && y.is_finite())
}

/// Show one cursor's button as held, and release it even if the action's
/// future is dropped. This changes artwork only, never native input.
struct PressedVisualGuard<F: Fn(OverlayCommand)> {
    send: F,
}

impl<F: Fn(OverlayCommand)> PressedVisualGuard<F> {
    fn new(send: F) -> Self {
        send(OverlayCommand::SetPressed(true));
        Self { send }
    }
}

impl<F: Fn(OverlayCommand)> Drop for PressedVisualGuard<F> {
    fn drop(&mut self) {
        (self.send)(OverlayCommand::SetPressed(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visual_press_releases_only_its_own_cursor() {
        let commands = std::cell::RefCell::new(Vec::new());
        let send = |key, command| commands.borrow_mut().push((key, command));
        let first = PressedVisualGuard::new(|command| send("a", command));
        let second = PressedVisualGuard::new(|command| send("b", command));
        drop(first);
        assert_eq!(commands.borrow().len(), 3);
        assert_eq!(
            commands.borrow()[2],
            ("a", OverlayCommand::SetPressed(false))
        );
        drop(second);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drag_records_its_path_and_stops_where_it_is_dropped() {
        let registry = CursorRegistry::new();
        let drag = registry.drag("drag", (0.0, 0.0), (100.0, 40.0), 1000, 10);
        let limit = Duration::from_millis(550);
        assert!(tokio::time::timeout(limit, drag).await.is_err());
        assert_eq!(registry.position("drag"), Some((50.0, 20.0)));
        registry.drag("drag", (0.0, 0.0), (100.0, 40.0), 0, 0).await;
        assert_eq!(registry.position("drag"), Some((100.0, 40.0)));
        let corner = cua_driver_core::drag_path::DragPath::through(
            vec![(0.0, 0.0), (100.0, 0.0), (100.0, 100.0)],
            4,
        );
        let multi = registry.drag_path("multi", &corner, 400);
        assert!(tokio::time::timeout(Duration::from_millis(250), multi)
            .await
            .is_err());
        assert_eq!(registry.position("multi"), Some((100.0, 0.0)));
    }

    #[test]
    fn a_keyboard_cursor_uses_the_first_usable_point() {
        let points = [1.0, 2.0, 3.0, 4.0].map(|at| Some((at, at)));
        for skipped in 0..=points.len() {
            let mut left = points;
            left[..skipped].fill(Some((f64::NAN, 1.0)));
            let [explicit, remembered, window, pointer] = left;
            assert_eq!(
                keyboard_cursor_target(explicit, remembered, window, pointer),
                points.get(skipped).copied().flatten()
            );
        }
    }

    #[test]
    fn ending_a_session_forgets_its_record_and_late_input_cannot_restore_it() {
        let registry = CursorRegistry::new();
        let id = "registry-ended";
        registry.update_position(id, 12.0, 34.0);
        registry.update_position(DEFAULT_CURSOR_KEY, 56.0, 78.0);
        registry.set_enabled(DEFAULT_CURSOR_KEY, false);
        assert_eq!(registry.position(id), Some((12.0, 34.0)));
        cua_driver_core::session::fire_session_end(id);
        registry.remove(id);
        registry.remove(DEFAULT_CURSOR_KEY);
        registry.update_position(id, 1.0, 2.0);
        registry.set_enabled(id, true);
        assert_eq!(registry.get(id), None);
        assert_eq!(registry.sessions(), [DEFAULT_CURSOR_KEY]);
        let anonymous = registry.get(DEFAULT_CURSOR_KEY).unwrap();
        assert_eq!(anonymous.position, Some((56.0, 78.0)));
        assert!(!anonymous.enabled);
    }
}
