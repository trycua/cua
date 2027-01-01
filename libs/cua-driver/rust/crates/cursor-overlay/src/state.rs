// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Layer 1: where every session's cursor is and what it looks like.
//!
//! Positions are pointer hotspots in the platform's screen units. Nothing here
//! reads a clock: [`Cursors::step`] advances by the time the host measured, so
//! a sequence of commands and steps always gives the same frames.

use std::collections::HashMap;

use cua_driver_core::agent_cursor::{AgentCursorVisibility, AGENT_CURSOR_HIDDEN_ALPHA};

use crate::{OverlayCommand, SessionKey, DEFAULT_CURSOR_KEY};

pub const GLIDE_SECS: f64 = 0.14;
pub const RIPPLE_SECS: f64 = 0.25;

type Point = (f64, f64);

/// Whether the next frame differs from this one by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Animating,
    Idle,
}

/// Cubic ease-out over `0..=1`.
pub fn ease_out(t: f64) -> f64 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Glide {
    from: Point,
    age: f64,
}

/// One session's cursor.
#[derive(Debug, Clone)]
pub struct CursorState {
    /// Creation order, which is also the stacking order.
    pub(crate) order: u64,
    /// When this cursor last acted, against the other cursors.
    pub(crate) acted: u64,
    /// `None` until the session first points somewhere.
    target: Option<Point>,
    glide: Option<Glide>,
    /// Age of the click ripple. It starts once the cursor has arrived.
    ripple: Option<f64>,
    pub(crate) clicks: u64,
    pub pressed: bool,
    pub enabled: bool,
    pub label: Option<String>,
    pub show_label: bool,
    /// The window the cursor acts on, to be stacked directly above.
    pub pin: Option<u64>,
    idle: AgentCursorVisibility,
}

impl CursorState {
    fn new(order: u64) -> Self {
        Self {
            order,
            acted: 0,
            target: None,
            glide: None,
            ripple: None,
            clicks: 0,
            pressed: false,
            enabled: true,
            label: None,
            show_label: true,
            pin: None,
            idle: AgentCursorVisibility::new(),
        }
    }

    /// Where the cursor is now, or `None` before its first move.
    pub fn position(&self) -> Option<Point> {
        let to = self.target?;
        let Some(glide) = self.glide else {
            return Some(to);
        };
        let t = ease_out(glide.age / GLIDE_SECS);
        Some((
            glide.from.0 + (to.0 - glide.from.0) * t,
            glide.from.1 + (to.1 - glide.from.1) * t,
        ))
    }

    /// Where the cursor comes to rest.
    pub fn target(&self) -> Option<Point> {
        self.target
    }

    /// Ripple progress, `0..1`.
    pub fn ripple(&self) -> Option<f64> {
        self.ripple
            .filter(|_| self.glide.is_none())
            .map(|age| age / RIPPLE_SECS)
    }

    fn move_to(&mut self, to: Point, glide: bool) {
        if !to.0.is_finite() || !to.1.is_finite() {
            return;
        }
        self.glide = match self.position() {
            Some(from) if glide && from != to => Some(Glide { from, age: 0.0 }),
            _ => None,
        };
        self.target = Some(to);
    }

    fn step(&mut self, dt: f64) {
        let mut left = dt;
        if let Some(glide) = &mut self.glide {
            glide.age += left;
            left = (glide.age - GLIDE_SECS).max(0.0);
            if glide.age >= GLIDE_SECS {
                self.glide = None;
            }
        }
        if self.glide.is_none() {
            self.ripple = self
                .ripple
                .map(|age| age + left)
                .filter(|age| *age < RIPPLE_SECS);
        }
        self.idle.tick(dt, self.moving() || self.pressed);
    }

    fn moving(&self) -> bool {
        self.glide.is_some() || self.ripple.is_some()
    }

    fn alpha(&self, idle_hide_ms: f64) -> f64 {
        let alpha = self.idle.alpha(idle_hide_ms);
        if self.enabled && self.target.is_some() && alpha > AGENT_CURSOR_HIDDEN_ALPHA {
            alpha
        } else {
            0.0
        }
    }
}

/// Every session's cursor, each moved, pulsed, labelled, hidden and dropped on
/// its own.
#[derive(Debug, Default)]
pub struct Cursors {
    map: HashMap<SessionKey, CursorState>,
    created: u64,
    acted: u64,
    /// Snap instead of gliding.
    pub reduced_motion: bool,
    /// Rest this long before fading out; 0 never fades.
    pub idle_hide_ms: f64,
}

impl Cursors {
    pub fn new(reduced_motion: bool, idle_hide_ms: f64) -> Self {
        Self {
            reduced_motion,
            idle_hide_ms,
            ..Self::default()
        }
    }

    pub fn get(&self, key: &str) -> Option<&CursorState> {
        self.map.get(key)
    }

    pub fn apply(&mut self, key: &str, command: OverlayCommand) {
        let created = &mut self.created;
        let cursor = self.map.entry(key.to_owned()).or_insert_with(|| {
            *created += 1;
            CursorState::new(*created)
        });
        let glide = !self.reduced_motion;
        let acts = match command {
            OverlayCommand::MoveTo { x, y } => {
                cursor.move_to((x, y), glide);
                true
            }
            OverlayCommand::SnapTo { x, y } => {
                cursor.move_to((x, y), false);
                true
            }
            OverlayCommand::ClickPulse { x, y } => {
                // A click at the end of its own move keeps that glide.
                if cursor.target != Some((x, y)) {
                    cursor.move_to((x, y), false);
                }
                cursor.ripple = Some(0.0);
                cursor.clicks += 1;
                true
            }
            OverlayCommand::SetPressed(pressed) => {
                cursor.pressed = pressed;
                true
            }
            OverlayCommand::Touch => true,
            OverlayCommand::SetEnabled(enabled) => {
                cursor.enabled = enabled;
                enabled
            }
            OverlayCommand::PinAbove(window) => {
                cursor.pin = Some(window);
                false
            }
            OverlayCommand::Unpin => {
                cursor.pin = None;
                false
            }
            OverlayCommand::SetSessionLabel(label) => {
                cursor.label = Some(label).filter(|label| !label.trim().is_empty());
                false
            }
            OverlayCommand::SetSessionLabelVisible(visible) => {
                cursor.show_label = visible;
                false
            }
        };
        if acts {
            self.acted += 1;
            cursor.acted = self.acted;
            cursor.idle.activity();
        }
    }

    /// Drop one session's cursor. The anonymous cursor has no session to end.
    pub fn remove(&mut self, key: &str) -> bool {
        key != DEFAULT_CURSOR_KEY && self.map.remove(key).is_some()
    }

    /// Advance every cursor by `dt` seconds.
    pub fn step(&mut self, dt: f64) -> Activity {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        for cursor in self.map.values_mut() {
            cursor.step(dt);
        }
        let hide = self.idle_hide_ms;
        let animating = self.map.values().any(|cursor| {
            let alpha = cursor.alpha(hide);
            alpha > 0.0 && (cursor.moving() || alpha < 1.0)
        });
        if animating {
            Activity::Animating
        } else {
            Activity::Idle
        }
    }

    /// Seconds until the first resting cursor starts to fade. `None` when no
    /// cursor will change by itself, so the host needs no timer at all.
    pub fn next_fade(&self) -> Option<f64> {
        if !self.idle_hide_ms.is_finite() || self.idle_hide_ms <= 0.0 {
            return None;
        }
        self.map
            .values()
            .filter(|cursor| cursor.alpha(self.idle_hide_ms) > 0.0 && !cursor.pressed)
            .map(|cursor| (self.idle_hide_ms / 1000.0 - cursor.idle.idle_secs()).max(0.0))
            .min_by(f64::total_cmp)
    }

    /// The cursors on screen with their opacity, bottom first.
    pub fn visible(&self) -> Vec<(&SessionKey, &CursorState, f64)> {
        let mut visible: Vec<_> = self
            .map
            .iter()
            .map(|(key, cursor)| (key, cursor, cursor.alpha(self.idle_hide_ms)))
            .filter(|(_, _, alpha)| *alpha > 0.0)
            .collect();
        visible.sort_by_key(|(_, cursor, _)| cursor.order);
        visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OverlayCommand::*;

    const HIDE_MS: f64 = 15_000.0;

    fn cursors() -> Cursors {
        Cursors::new(false, HIDE_MS)
    }

    fn at(cursors: &Cursors, key: &str) -> Point {
        cursors.get(key).unwrap().position().unwrap()
    }

    #[test]
    fn a_move_glides_monotonically_and_lands_exactly_on_the_hotspot() {
        let mut cursors = cursors();
        cursors.apply("a", MoveTo { x: 10.0, y: 10.0 });
        assert_eq!(at(&cursors, "a"), (10.0, 10.0), "the first move places it");
        assert_eq!(cursors.step(0.016), Activity::Idle);

        cursors.apply("a", MoveTo { x: 110.0, y: 60.0 });
        let mut last = 10.0;
        let mut frames = 0;
        while cursors.step(1.0 / 60.0) == Activity::Animating {
            let (x, y) = at(&cursors, "a");
            assert!(x > last && x < 110.0 && y < 60.0, "({x}, {y})");
            last = x;
            frames += 1;
        }
        assert_eq!(at(&cursors, "a"), (110.0, 60.0));
        assert!((6..=9).contains(&frames), "{frames} frames for 140 ms");
    }

    #[test]
    fn a_new_target_mid_glide_continues_from_where_the_cursor_is() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 0.0, y: 0.0 });
        cursors.apply("a", MoveTo { x: 100.0, y: 0.0 });
        cursors.step(GLIDE_SECS / 2.0);
        let mid = at(&cursors, "a");
        cursors.apply("a", MoveTo { x: 0.0, y: 100.0 });
        assert_eq!(at(&cursors, "a"), mid);
        cursors.step(GLIDE_SECS);
        assert_eq!(at(&cursors, "a"), (0.0, 100.0));
    }

    #[test]
    fn a_click_ripples_after_its_glide_and_then_rests() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 0.0, y: 0.0 });
        cursors.apply("a", MoveTo { x: 100.0, y: 0.0 });
        cursors.apply("a", ClickPulse { x: 100.0, y: 0.0 });
        assert_eq!(cursors.step(GLIDE_SECS / 2.0), Activity::Animating);
        assert!(cursors.get("a").unwrap().ripple().is_none());
        assert_eq!(cursors.step(GLIDE_SECS / 2.0), Activity::Animating);
        assert_eq!(cursors.get("a").unwrap().ripple(), Some(0.0));
        assert_eq!(cursors.step(RIPPLE_SECS), Activity::Idle);
        assert!(cursors.get("a").unwrap().ripple().is_none());
    }

    #[test]
    fn a_click_elsewhere_lands_there_at_once() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 0.0, y: 0.0 });
        cursors.apply("a", MoveTo { x: 100.0, y: 0.0 });
        cursors.apply("a", ClickPulse { x: 7.0, y: 9.0 });
        assert_eq!(at(&cursors, "a"), (7.0, 9.0));
    }

    #[test]
    fn reduced_motion_snaps() {
        let mut cursors = Cursors::new(true, HIDE_MS);
        cursors.apply("a", MoveTo { x: 1.0, y: 1.0 });
        cursors.apply("a", MoveTo { x: 500.0, y: 1.0 });
        assert_eq!(at(&cursors, "a"), (500.0, 1.0));
        assert_eq!(cursors.step(0.001), Activity::Idle);
    }

    #[test]
    fn a_resting_cursor_fades_once_and_the_next_action_shows_it() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        cursors.step(5.0);
        assert_eq!(cursors.next_fade(), Some(10.0));
        cursors.step(10.0);
        assert_eq!(cursors.step(0.09), Activity::Animating);
        let alpha = cursors.visible()[0].2;
        assert!(alpha > 0.4 && alpha < 0.6, "{alpha}");
        assert_eq!(cursors.step(0.2), Activity::Idle);
        assert!(cursors.visible().is_empty());
        assert_eq!(cursors.next_fade(), None, "a hidden cursor needs no timer");
        cursors.apply("a", Touch);
        assert_eq!(cursors.visible()[0].2, 1.0);
    }

    #[test]
    fn a_held_button_and_a_zero_timeout_never_fade() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        cursors.apply("a", SetPressed(true));
        assert_eq!(cursors.step(60.0), Activity::Idle);
        assert_eq!(cursors.next_fade(), None);
        assert_eq!(cursors.visible().len(), 1);

        let mut cursors = Cursors::new(false, 0.0);
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        assert_eq!(cursors.step(3600.0), Activity::Idle);
        assert_eq!((cursors.next_fade(), cursors.visible().len()), (None, 1));
    }

    #[test]
    fn sessions_move_pulse_label_hide_and_drop_independently() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        cursors.apply("b", SnapTo { x: 2.0, y: 2.0 });
        cursors.apply("a", SetSessionLabel("Run A".into()));
        cursors.apply("a", SetSessionLabelVisible(false));
        cursors.apply("a", ClickPulse { x: 5.0, y: 5.0 });
        cursors.apply("a", PinAbove(9));
        let b = cursors.get("b").unwrap();
        assert_eq!((b.position(), b.pin), (Some((2.0, 2.0)), None));
        assert!(b.label.is_none() && b.show_label && b.ripple().is_none());

        cursors.apply("a", SetEnabled(false));
        assert_eq!(cursors.visible().len(), 1);
        assert_eq!(at(&cursors, "a"), (5.0, 5.0), "hiding keeps the position");
        cursors.apply("a", SetEnabled(true));
        assert_eq!(cursors.visible().len(), 2);
        assert!(cursors.remove("a"));
        assert_eq!(cursors.visible()[0].0, "b");
        assert!(!cursors.remove("a"));
    }

    #[test]
    fn the_anonymous_cursor_is_never_dropped() {
        let mut cursors = cursors();
        cursors.apply(DEFAULT_CURSOR_KEY, SnapTo { x: 1.0, y: 1.0 });
        assert!(!cursors.remove(DEFAULT_CURSOR_KEY));
        assert_eq!(cursors.visible().len(), 1);
    }

    #[test]
    fn an_unusable_point_leaves_the_cursor_where_it_was() {
        let mut cursors = cursors();
        cursors.apply(
            "a",
            MoveTo {
                x: f64::NAN,
                y: 1.0,
            },
        );
        assert!(cursors.visible().is_empty(), "never placed, never shown");
        cursors.apply("a", SnapTo { x: 3.0, y: 4.0 });
        cursors.apply(
            "a",
            MoveTo {
                x: f64::INFINITY,
                y: 1.0,
            },
        );
        cursors.step(f64::NAN);
        assert_eq!(at(&cursors, "a"), (3.0, 4.0));
    }

    #[test]
    fn an_endless_idle_time_never_schedules_a_fade() {
        for hide in [0.0, f64::INFINITY] {
            let mut cursors = Cursors::new(false, hide);
            cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
            cursors.step(1e9);
            assert_eq!(cursors.visible().len(), 1, "{hide}");
            assert_eq!(cursors.next_fade(), None, "{hide}");
        }
    }
}
