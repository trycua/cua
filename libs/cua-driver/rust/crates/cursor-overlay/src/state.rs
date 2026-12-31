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
/// How long the cursor lights up for a click.
pub const CLICK_SECS: f64 = 0.26;
/// How long a cursor keeps its working look after an action, so that it does
/// not flicker between the steps of one task.
pub const SETTLE_SECS: f64 = 0.6;
/// Clicks whose light can overlap.
const MAX_BREATHS: usize = 3;
/// How far a press shrinks the cursor.
const PRESS: f64 = 0.09;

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

/// What the agent behind a cursor is doing, shown by the cursor's rim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum AgentCursorState {
    /// At rest. Ice white.
    #[default]
    Idle,
    /// At work. Cyan.
    Active,
    /// Entering text or keys. White at the tip, cyan at the tail.
    Typing,
    /// Waiting for a person to allow something. Amber.
    Approval,
    /// Cannot go on. Slate and see-through.
    Blocked,
}

impl AgentCursorState {
    pub const ALL: [Self; 5] = [
        Self::Idle,
        Self::Active,
        Self::Typing,
        Self::Approval,
        Self::Blocked,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Active => "active",
            Self::Typing => "typing",
            Self::Approval => "approval",
            Self::Blocked => "blocked",
        }
    }
}

/// How bright each light of the cursor is, and how far it is pressed.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Light {
    /// How much smaller the cursor is, as a part of its size.
    pub press: f32,
    /// The wide cyan glow.
    pub bloom: f32,
    /// The rim of [`AgentCursorState::Active`].
    pub lit: f32,
    /// The ice-white rim.
    pub flash: f32,
    /// The rim that lights up in place when motion is reduced.
    pub still: f32,
}

impl Light {
    /// Two presses add up. Of two lights the brighter one shows.
    fn with(self, other: Self) -> Self {
        Self {
            press: self.press + other.press,
            bloom: self.bloom.max(other.bloom),
            lit: self.lit.max(other.lit),
            flash: self.flash.max(other.flash),
            still: self.still.max(other.still),
        }
    }
}

/// Ease out to 1 at `peak`, then smoothly back to 0 at `end`.
fn bump(ms: f64, peak: f64, end: f64) -> f64 {
    if ms < peak {
        ease_out(ms / peak)
    } else {
        1.0 - smooth((ms - peak) / (end - peak))
    }
}

fn smooth(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The cursor `ms` after a click: a flash that is white-hot by the first frame
/// and until 55 ms, then cools through cyan.
pub(crate) fn breath(ms: f64) -> Light {
    const END: f64 = CLICK_SECS * 1000.0;
    if !(0.0..END).contains(&ms) {
        return Light::default();
    }
    let flare = if ms < 20.0 {
        ease_out(ms / 20.0)
    } else {
        (1.0 - (ms - 20.0) / (END - 20.0)).powf(1.7)
    };
    let flash = if ms < 16.0 {
        ease_out(ms / 16.0)
    } else {
        1.0 - smooth((ms - 55.0) / 75.0)
    };
    Light {
        press: (PRESS * bump(ms, 45.0, 240.0)) as f32,
        bloom: flare as f32,
        lit: flare as f32,
        flash: flash as f32,
        still: 0.0,
    }
}

/// The same click with reduced motion: the rim fades in and out in place.
pub(crate) fn still_breath(ms: f64) -> Light {
    Light {
        still: bump(ms.max(0.0), 40.0, 240.0) as f32,
        ..Light::default()
    }
}

/// The cursor while its button is held, as in a drag.
fn held(reduced_motion: bool) -> Light {
    if reduced_motion {
        Light {
            still: 1.0,
            ..Light::default()
        }
    } else {
        Light {
            press: PRESS as f32,
            bloom: 0.5,
            lit: 1.0,
            ..Light::default()
        }
    }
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
    /// A click that lights up once the cursor has arrived.
    arriving_click: bool,
    /// Ages of the clicks that are lit now, oldest first.
    breaths: Vec<f64>,
    pub(crate) clicks: u64,
    pub pressed: bool,
    pub enabled: bool,
    /// The state its host set, which wins over `work`.
    set_state: Option<AgentCursorState>,
    /// What its actions show, and how long ago the last one ended.
    work: Option<(AgentCursorState, Option<f64>)>,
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
            arriving_click: false,
            breaths: Vec::new(),
            clicks: 0,
            pressed: false,
            enabled: true,
            set_state: None,
            work: None,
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

    pub fn state(&self) -> AgentCursorState {
        let work = self.work.map(|(state, _)| state);
        self.set_state.or(work).unwrap_or_default()
    }

    /// The light of its clicks and of a held button.
    pub fn light(&self, reduced_motion: bool) -> Light {
        let breath = if reduced_motion { still_breath } else { breath };
        let clicks = self
            .breaths
            .iter()
            .map(|age| breath(age * 1000.0))
            .fold(Light::default(), Light::with);
        if self.pressed {
            let held = held(reduced_motion);
            Light {
                press: clicks.press.max(held.press),
                ..clicks.with(held)
            }
        } else {
            clicks
        }
    }

    fn breathe(&mut self, age: f64) {
        if age < CLICK_SECS {
            if self.breaths.len() == MAX_BREATHS {
                self.breaths.remove(0);
            }
            self.breaths.push(age);
        }
    }

    /// Seconds until its working look ends.
    fn settles_in(&self) -> Option<f64> {
        let (_, ended) = self.work.filter(|_| self.set_state.is_none())?;
        Some((SETTLE_SECS - ended?).max(0.0))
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
        for age in &mut self.breaths {
            *age += dt;
        }
        self.breaths.retain(|age| *age < CLICK_SECS);
        if let Some((_, Some(ended))) = &mut self.work {
            *ended += dt;
            if *ended >= SETTLE_SECS {
                self.work = None;
            }
        }
        let mut left = dt;
        if let Some(glide) = &mut self.glide {
            glide.age += left;
            left = (glide.age - GLIDE_SECS).max(0.0);
            if glide.age >= GLIDE_SECS {
                self.glide = None;
            }
        }
        if self.glide.is_none() && std::mem::take(&mut self.arriving_click) {
            self.breathe(left);
        }
        self.idle.tick(dt, self.moving() || self.pressed);
    }

    fn moving(&self) -> bool {
        self.glide.is_some() || self.arriving_click || !self.breaths.is_empty()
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
    /// Snap instead of gliding, and show a click as a still rim.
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
                if cursor.glide.is_some() {
                    cursor.arriving_click = true;
                } else {
                    cursor.breathe(0.0);
                }
                cursor.clicks += 1;
                true
            }
            OverlayCommand::SetPressed(pressed) => {
                cursor.pressed = pressed;
                true
            }
            OverlayCommand::Touch => true,
            OverlayCommand::BeginWork(state) => {
                cursor.work = Some((state, None));
                true
            }
            OverlayCommand::EndWork => {
                if let Some((_, ended)) = &mut cursor.work {
                    *ended = Some(0.0);
                }
                true
            }
            OverlayCommand::SetState(state) => {
                cursor.set_state = state;
                state.is_some()
            }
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

    /// Seconds until the first resting cursor starts to fade or loses its
    /// working look. `None` when no cursor will change by itself, so the host
    /// needs no timer at all.
    pub fn next_change(&self) -> Option<f64> {
        let fades = self.idle_hide_ms > 0.0;
        self.map
            .values()
            .filter(|cursor| cursor.alpha(self.idle_hide_ms) > 0.0)
            .flat_map(|cursor| {
                let left = (self.idle_hide_ms / 1000.0 - cursor.idle.idle_secs()).max(0.0);
                let fade = (fades && !cursor.pressed).then_some(left);
                [fade, cursor.settles_in()]
            })
            .flatten()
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

    fn light(cursors: &Cursors, key: &str) -> Light {
        cursors.get(key).unwrap().light(cursors.reduced_motion)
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
    fn a_click_lights_up_after_its_glide_and_then_rests() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 0.0, y: 0.0 });
        cursors.apply("a", MoveTo { x: 100.0, y: 0.0 });
        cursors.apply("a", ClickPulse { x: 100.0, y: 0.0 });
        assert_eq!(cursors.step(GLIDE_SECS / 2.0), Activity::Animating);
        assert_eq!(light(&cursors, "a"), Light::default());
        assert_eq!(cursors.step(GLIDE_SECS / 2.0), Activity::Animating);
        assert_eq!(cursors.step(0.035), Activity::Animating);
        assert_eq!(light(&cursors, "a"), breath(35.0));
        // The light belongs to the cursor, so it goes along with the next move.
        cursors.apply("a", MoveTo { x: 0.0, y: 0.0 });
        cursors.step(0.035);
        assert!(light(&cursors, "a").lit > 0.0);
        assert_eq!(cursors.step(CLICK_SECS), Activity::Idle);
        assert_eq!(light(&cursors, "a"), Light::default());
    }

    #[test]
    fn a_click_flashes_white_by_35_ms_and_is_over_at_260_ms() {
        assert_eq!(breath(0.0), Light::default());
        let first_frame = breath(1000.0 / 60.0);
        assert_eq!(first_frame.flash, 1.0);

        let peak = breath(35.0);
        assert_eq!(peak.flash, 1.0);
        assert!((peak.bloom - 0.895).abs() < 0.002, "{peak:?}");
        assert_eq!(peak.lit, peak.bloom);
        assert!((peak.press - 0.089).abs() < 0.001, "{peak:?}");

        // Half way it has cooled to cyan and grows back.
        let cooling = breath(130.0);
        assert_eq!(cooling.flash, 0.0);
        assert!((cooling.bloom - 0.352).abs() < 0.002, "{cooling:?}");
        assert!(cooling.press > 0.04 && cooling.press < peak.press);

        for (from, to) in (55..260).map(|ms| (breath(ms.into()), breath((ms + 1).into()))) {
            assert!(to.flash <= from.flash && to.bloom <= from.bloom && to.press <= from.press);
        }
        assert!(breath(259.0).bloom < 0.001);
        for after in [260.0, 1000.0, -1.0, f64::NAN] {
            assert_eq!(breath(after), Light::default());
        }
    }

    #[test]
    fn reduced_motion_fades_the_rim_in_place() {
        for ms in 0..=260 {
            let light = still_breath(ms.into());
            let only_rim = Light {
                still: light.still,
                ..Light::default()
            };
            assert_eq!(light, only_rim, "no press, glow or flash at {ms} ms");
        }
        assert_eq!(still_breath(0.0).still, 0.0);
        assert_eq!(still_breath(40.0).still, 1.0);
        assert!(still_breath(140.0).still > 0.4 && still_breath(140.0).still < 0.6);
        assert_eq!(still_breath(240.0).still, 0.0);

        let mut cursors = Cursors::new(true, HIDE_MS);
        cursors.apply("a", ClickPulse { x: 1.0, y: 1.0 });
        assert_eq!(cursors.step(0.04), Activity::Animating);
        assert_eq!(light(&cursors, "a"), still_breath(40.0));
        cursors.apply("a", SetPressed(true));
        assert_eq!(light(&cursors, "a").press, 0.0);
    }

    #[test]
    fn a_double_click_never_dims_and_many_clicks_stay_bounded() {
        let mut cursors = cursors();
        cursors.apply("a", ClickPulse { x: 1.0, y: 1.0 });
        cursors.step(0.14);
        let before = light(&cursors, "a");
        cursors.apply("a", ClickPulse { x: 1.0, y: 1.0 });
        assert_eq!(light(&cursors, "a"), before, "the first one goes on");
        cursors.step(0.035);
        assert_eq!(light(&cursors, "a").flash, 1.0);
        for _ in 0..100 {
            cursors.apply("a", ClickPulse { x: 1.0, y: 1.0 });
        }
        cursors.step(0.045);
        assert!(f64::from(light(&cursors, "a").press) <= PRESS * MAX_BREATHS as f64 + 1e-6);
        assert_eq!(cursors.step(CLICK_SECS), Activity::Idle);
    }

    #[test]
    fn a_cursor_is_idle_until_something_says_otherwise() {
        let mut cursors = cursors();
        let state = |cursors: &Cursors| cursors.get("a").unwrap().state();
        for command in [
            SnapTo { x: 1.0, y: 1.0 },
            MoveTo { x: 9.0, y: 1.0 },
            ClickPulse { x: 9.0, y: 1.0 },
            SetPressed(true),
            SetPressed(false),
            Touch,
            EndWork,
        ] {
            cursors.apply("a", command);
            assert_eq!(state(&cursors), AgentCursorState::Idle);
        }
        for wanted in AgentCursorState::ALL {
            cursors.apply("a", SetState(Some(wanted)));
            assert_eq!(state(&cursors), wanted);
        }
        // A state that was set stays through the session's own actions.
        cursors.apply("a", BeginWork(AgentCursorState::Typing));
        assert_eq!(state(&cursors), AgentCursorState::Blocked);
        cursors.apply("a", SetState(None));
        assert_eq!(state(&cursors), AgentCursorState::Typing);
        let names = AgentCursorState::ALL.map(AgentCursorState::as_str);
        assert_eq!(names, ["idle", "active", "typing", "approval", "blocked"]);
    }

    #[test]
    fn a_working_look_outlasts_its_action_for_a_moment() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        cursors.apply("a", BeginWork(AgentCursorState::Active));
        cursors.step(5.0);
        assert_eq!(cursors.next_change(), Some(10.0), "still at work");
        cursors.apply("a", EndWork);
        assert_eq!(cursors.next_change(), Some(SETTLE_SECS));
        cursors.step(SETTLE_SECS / 2.0);
        assert_eq!(cursors.get("a").unwrap().state(), AgentCursorState::Active);
        // The next step of the task starts before the look ends.
        cursors.apply("a", BeginWork(AgentCursorState::Typing));
        cursors.step(1.0);
        assert_eq!(cursors.get("a").unwrap().state(), AgentCursorState::Typing);
        cursors.apply("a", EndWork);
        assert_eq!(cursors.step(SETTLE_SECS), Activity::Idle);
        assert_eq!(cursors.get("a").unwrap().state(), AgentCursorState::Idle);
        assert!(
            cursors.next_change().unwrap() > SETTLE_SECS,
            "only the fade"
        );
    }

    #[test]
    fn a_touch_during_settle_does_not_restart_it() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        cursors.apply("a", PinAbove(42));
        cursors.apply("a", BeginWork(AgentCursorState::Active));
        cursors.apply("a", EndWork);
        cursors.step(SETTLE_SECS / 2.0);
        assert_eq!(cursors.get("a").unwrap().state(), AgentCursorState::Active);
        assert_eq!(cursors.get("a").unwrap().pin, Some(42));
        cursors.apply("a", Touch);
        assert_eq!(
            cursors.get("a").unwrap().state(),
            AgentCursorState::Active,
            "Touch must not reset the settle timer"
        );
        assert_eq!(cursors.get("a").unwrap().pin, Some(42));
        cursors.step(SETTLE_SECS / 2.0);
        assert_eq!(
            cursors.get("a").unwrap().state(),
            AgentCursorState::Idle,
            "settle should finish on schedule despite the Touch"
        );
        assert_eq!(cursors.get("a").unwrap().pin, Some(42));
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
        assert_eq!(cursors.next_change(), Some(10.0));
        cursors.step(10.0);
        assert_eq!(cursors.step(0.09), Activity::Animating);
        let alpha = cursors.visible()[0].2;
        assert!(alpha > 0.4 && alpha < 0.6, "{alpha}");
        assert_eq!(cursors.step(0.2), Activity::Idle);
        assert!(cursors.visible().is_empty());
        assert_eq!(
            cursors.next_change(),
            None,
            "a hidden cursor needs no timer"
        );
        cursors.apply("a", Touch);
        assert_eq!(cursors.visible()[0].2, 1.0);
    }

    #[test]
    fn a_held_button_and_a_zero_timeout_never_fade() {
        let mut cursors = cursors();
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        cursors.apply("a", SetPressed(true));
        assert_eq!(cursors.step(60.0), Activity::Idle);
        assert_eq!(cursors.next_change(), None);
        assert_eq!(cursors.visible().len(), 1);

        let mut cursors = Cursors::new(false, 0.0);
        cursors.apply("a", SnapTo { x: 1.0, y: 1.0 });
        assert_eq!(cursors.step(3600.0), Activity::Idle);
        assert_eq!((cursors.next_change(), cursors.visible().len()), (None, 1));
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
        assert!(b.label.is_none() && b.show_label);
        assert_eq!(b.light(false), Light::default());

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
}
