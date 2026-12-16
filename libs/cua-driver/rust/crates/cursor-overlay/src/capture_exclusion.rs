// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep Driver-owned overlay pixels out of Driver-owned desktop captures.
//!
//! The agent cursor and its session pill are drawn in a Driver-owned overlay
//! window that sits above the desktop. A desktop capture taken for the agent
//! must not contain those pixels: after a click the cursor rests on the
//! target, so a capture would bake the arrow and the pill over the very label
//! the agent is trying to read.
//!
//! The exclusion is scoped to the Driver's own agent-facing capture. External
//! recorders and the Driver's recording feature keep seeing the cursor, so no
//! adapter may exclude the overlay from capture permanently.
//!
//! This module owns the cross-platform semantics:
//!
//! - one desktop capture excludes overlays at a time, so one capture can never
//!   restore the overlay while another is still reading the screen;
//! - the overlay is restored exactly once after every exclusion, even when the
//!   capture fails or panics;
//! - the result always says what happened ([`AgentOverlayCapture`]). A
//!   platform that cannot exclude still returns the capture, but reports
//!   `not_excluded` with a reason instead of pretending the pixels are clean.
//!
//! Adapters implement [`OverlayCaptureExcluder`] with the native mechanism
//! (window display affinity, an emptied X11 shape, a ScreenCaptureKit filter)
//! and nothing else.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub use cua_driver_contract::{AgentOverlayCapture, AgentOverlayCaptureStatus};

/// Outcome of asking a platform to keep its overlays out of the next capture.
#[derive(Debug)]
pub enum ExclusionStart<H> {
    /// No Driver overlay pixels are on screen; the capture runs as is.
    NotPresent,
    /// The overlay is out of the captures that follow until
    /// [`OverlayCaptureExcluder::restore`] runs. `hidden` carries whatever the
    /// adapter needs to verify the capture or to restore the overlay.
    Excluded { method: &'static str, hidden: H },
    /// The overlay may be on screen and could not be kept out.
    Unsupported { reason: String },
}

/// What an adapter found when it inspected the captured pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResidualCheck {
    /// Nothing of the overlay is left in the capture.
    Clean,
    /// Overlay pixels were still present and were replaced with the desktop
    /// the overlay last saw under them. `method` names that repair.
    Repaired { method: &'static str },
    /// Overlay pixels are still present in the capture.
    Residual { reason: String },
}

/// Native mechanism that hides or excludes a platform's overlay windows.
pub trait OverlayCaptureExcluder {
    /// Adapter state carried from [`Self::exclude`] to the capture and to
    /// [`Self::restore`].
    type Hidden;

    /// Keep every Driver overlay out of the captures that follow.
    fn exclude(&self) -> ExclusionStart<Self::Hidden>;

    /// Undo a successful [`Self::exclude`]. Called exactly once per
    /// `Excluded` start, after the capture, whether or not it succeeded.
    fn restore(&self, hidden: Self::Hidden);
}

/// Serializes overlay exclusion across concurrent desktop captures.
static EXCLUSION_GATE: Mutex<()> = Mutex::new(());

/// Run `capture` with every Driver overlay kept out of the screen pixels and
/// report what happened.
///
/// `capture` receives the adapter state when the overlay was excluded, and
/// returns the capture plus its own inspection of the pixels. That inspection
/// is honored for every start: a residual verdict from a capture that ran
/// without an exclusion means the adapter's `NotPresent` claim was wrong, and
/// the report must not call the image clean.
pub fn capture_excluding_overlays<X, T, E>(
    excluder: &X,
    capture: impl FnOnce(Option<&X::Hidden>) -> Result<(T, ResidualCheck), E>,
) -> Result<(T, AgentOverlayCapture), E>
where
    X: OverlayCaptureExcluder,
{
    // A poisoned gate only means another capture panicked while holding it;
    // its restore already ran from the guard below, so the gate is still sound.
    let _gate = EXCLUSION_GATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    match excluder.exclude() {
        ExclusionStart::NotPresent => {
            let (value, check) = capture(None)?;
            let report = match check {
                ResidualCheck::Residual { reason } => AgentOverlayCapture::not_excluded(reason),
                // No exclusion ran, so there is no mechanism to name for a
                // repair verdict; an absent overlay stays absent.
                ResidualCheck::Clean | ResidualCheck::Repaired { .. } => {
                    AgentOverlayCapture::not_present()
                }
            };
            Ok((value, report))
        }
        ExclusionStart::Unsupported { reason } => {
            let (value, _) = capture(None)?;
            Ok((value, AgentOverlayCapture::not_excluded(reason)))
        }
        ExclusionStart::Excluded { method, hidden } => {
            let restore = RestoreOnDrop {
                excluder,
                hidden: Some(hidden),
            };
            let result = capture(restore.hidden.as_ref());
            drop(restore);
            let (value, check) = result?;
            let report = match check {
                ResidualCheck::Clean => AgentOverlayCapture::excluded(method),
                ResidualCheck::Repaired { method: repair } => {
                    AgentOverlayCapture::excluded(format!("{method}+{repair}"))
                }
                ResidualCheck::Residual { reason } => AgentOverlayCapture::not_excluded(reason),
            };
            Ok((value, report))
        }
    }
}

/// Restores the overlay when the capture returns or unwinds.
struct RestoreOnDrop<'a, X: OverlayCaptureExcluder> {
    excluder: &'a X,
    hidden: Option<X::Hidden>,
}

impl<X: OverlayCaptureExcluder> Drop for RestoreOnDrop<'_, X> {
    fn drop(&mut self) {
        if let Some(hidden) = self.hidden.take() {
            self.excluder.restore(hidden);
        }
    }
}

/// Append the one-line caveat an agent reading only the text content needs:
/// nothing for a clean capture, the reason when overlay pixels may be present.
pub fn append_summary_note(summary: &mut String, report: &AgentOverlayCapture) {
    if report.is_clean() {
        return;
    }
    summary.push_str("; the Driver's agent cursor overlay may appear in this image");
    if let Some(reason) = &report.reason {
        summary.push_str(" (");
        summary.push_str(reason);
        summary.push(')');
    }
}

/// Excluder for builds and platforms with no overlay window at all.
pub struct NoOverlay;

impl OverlayCaptureExcluder for NoOverlay {
    type Hidden = ();

    fn exclude(&self) -> ExclusionStart<()> {
        ExclusionStart::NotPresent
    }

    fn restore(&self, _hidden: ()) {}
}

/// Tracks whether a Driver overlay may hold pixels at this instant.
///
/// Overlay frames are composed asynchronously: a tool command can re-reveal an
/// idle-faded cursor before the render loop submits the frame that shows it.
/// An adapter that only reads the last composed frame can then claim
/// `NotPresent` while the cursor is already back on screen. The pending-command
/// window and the clear grace live here so adapters stay thin and answer the
/// same way.
#[derive(Debug)]
pub struct OverlayPresence {
    clear_grace: Duration,
    state: Mutex<OverlayPresenceState>,
}

#[derive(Debug, Default, Clone, Copy)]
struct OverlayPresenceState {
    frame_paints: bool,
    last_paint: Option<Instant>,
    last_command: Option<Instant>,
    last_frame: Option<Instant>,
}

impl OverlayPresence {
    pub const fn new(clear_grace: Duration) -> Self {
        Self {
            clear_grace,
            state: Mutex::new(OverlayPresenceState {
                frame_paints: false,
                last_paint: None,
                last_command: None,
                last_frame: None,
            }),
        }
    }

    /// A command was queued for the render loop; the on-screen frame no longer
    /// describes what the overlay is about to paint.
    pub fn note_command(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.last_command = Some(Instant::now());
        }
    }

    /// The render loop composed a frame. `paints` says whether it may hold
    /// visible overlay pixels. `drained_at` is when the loop started draining
    /// the command queue for this frame: a command noted after it may have
    /// missed the drain, so it stays pending until a later frame.
    pub fn note_frame(&self, paints: bool, drained_at: Instant) {
        let now = Instant::now();
        if let Ok(mut state) = self.state.lock() {
            state.frame_paints = paints;
            state.last_frame = Some(drained_at);
            if paints {
                state.last_paint = Some(now);
            }
        }
    }

    pub fn may_show_pixels(&self) -> bool {
        let state = *self.state.lock().unwrap_or_else(|p| p.into_inner());
        may_show_pixels_at(state, self.clear_grace, Instant::now())
    }
}

fn may_show_pixels_at(state: OverlayPresenceState, clear_grace: Duration, now: Instant) -> bool {
    if state.frame_paints {
        return true;
    }
    // A command queued after the last composed frame may have re-revealed a
    // cursor; that frame has not reached the screen yet.
    match (state.last_command, state.last_frame) {
        (Some(command), Some(frame)) if command >= frame => return true,
        (Some(_), None) => return true,
        _ => {}
    }
    // WindowServer can still be drawing a frame that just cleared.
    state
        .last_paint
        .is_some_and(|last| now.duration_since(last) < clear_grace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct Counters {
        excluded: AtomicUsize,
        restored: AtomicUsize,
        hidden_now: AtomicUsize,
        max_hidden: AtomicUsize,
    }

    enum Mode {
        Present,
        Absent,
        Unsupported,
    }

    struct Fake {
        mode: Mode,
        counters: Arc<Counters>,
    }

    impl Fake {
        fn new(mode: Mode) -> Self {
            Self {
                mode,
                counters: Arc::default(),
            }
        }
    }

    impl OverlayCaptureExcluder for Fake {
        type Hidden = u32;

        fn exclude(&self) -> ExclusionStart<u32> {
            match self.mode {
                Mode::Present => {
                    self.counters.excluded.fetch_add(1, Ordering::SeqCst);
                    let now = self.counters.hidden_now.fetch_add(1, Ordering::SeqCst) + 1;
                    self.counters.max_hidden.fetch_max(now, Ordering::SeqCst);
                    ExclusionStart::Excluded {
                        method: "fake_hide",
                        hidden: 7,
                    }
                }
                Mode::Absent => ExclusionStart::NotPresent,
                Mode::Unsupported => ExclusionStart::Unsupported {
                    reason: "fake platform cannot hide".into(),
                },
            }
        }

        fn restore(&self, hidden: u32) {
            assert_eq!(hidden, 7, "restore receives the state exclude produced");
            self.counters.hidden_now.fetch_sub(1, Ordering::SeqCst);
            self.counters.restored.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn ok_clean(
        value: &'static str,
    ) -> impl FnOnce(Option<&u32>) -> Result<(&'static str, ResidualCheck), String> {
        move |_| Ok((value, ResidualCheck::Clean))
    }

    #[test]
    fn excluded_capture_restores_once_and_reports_the_method() {
        let fake = Fake::new(Mode::Present);
        let (value, report) = capture_excluding_overlays(&fake, |hidden| {
            assert_eq!(hidden, Some(&7));
            assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 0);
            Ok::<_, String>(("png", ResidualCheck::Clean))
        })
        .unwrap();
        assert_eq!(value, "png");
        assert_eq!(report, AgentOverlayCapture::excluded("fake_hide"));
        assert!(report.is_clean());
        assert_eq!(fake.counters.excluded.load(Ordering::SeqCst), 1);
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_capture_still_restores_the_overlay() {
        let fake = Fake::new(Mode::Present);
        let error = capture_excluding_overlays(&fake, |_| {
            Err::<(&str, ResidualCheck), _>("grab failed".to_string())
        })
        .unwrap_err();
        assert_eq!(error, "grab failed");
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn panicking_capture_still_restores_the_overlay() {
        let fake = Fake::new(Mode::Present);
        let counters = Arc::clone(&fake.counters);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = capture_excluding_overlays(&fake, |_| -> Result<((), ResidualCheck), ()> {
                panic!("capture backend panicked")
            });
        }));
        assert!(outcome.is_err());
        assert_eq!(counters.restored.load(Ordering::SeqCst), 1);
        // The gate is usable again after the panic.
        let (_, report) = capture_excluding_overlays(&fake, ok_clean("again")).unwrap();
        assert_eq!(report.status, AgentOverlayCaptureStatus::Excluded);
        assert_eq!(counters.restored.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn absent_overlay_reports_not_present_without_restoring() {
        let fake = Fake::new(Mode::Absent);
        let (_, report) = capture_excluding_overlays(&fake, |hidden| {
            assert!(hidden.is_none());
            // A repair verdict without an exclusion has no mechanism to name.
            Ok::<_, String>(((), ResidualCheck::Clean))
        })
        .unwrap();
        assert_eq!(report, AgentOverlayCapture::not_present());
        assert!(report.is_clean());
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn not_present_never_claims_a_clean_capture_when_pixels_are_residual() {
        // Guards the cross-platform `not_present ⟹ clean` contract at the
        // shared layer: a Residual verdict must override an adapter's
        // NotPresent claim. The verdict is fed directly here (no adapter on
        // Linux produces Residual on NotPresent), so this proves the shared
        // contract, not the macOS cue→compose race itself; that race is
        // covered by the pending-command wiring test below and macOS CI.
        let fake = Fake::new(Mode::Absent);
        let (_, report) = capture_excluding_overlays(&fake, |hidden| {
            assert!(hidden.is_none());
            Ok::<_, String>((
                (),
                ResidualCheck::Residual {
                    reason: "cursor reappeared before the overlay composed".into(),
                },
            ))
        })
        .unwrap();
        assert_eq!(report.status, AgentOverlayCaptureStatus::NotExcluded);
        assert!(!report.is_clean());
        assert_eq!(
            report.reason.as_deref(),
            Some("cursor reappeared before the overlay composed")
        );
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unsupported_platform_captures_and_publishes_the_limitation() {
        let fake = Fake::new(Mode::Unsupported);
        let (value, report) = capture_excluding_overlays(&fake, ok_clean("png")).unwrap();
        assert_eq!(value, "png");
        assert_eq!(
            report,
            AgentOverlayCapture::not_excluded("fake platform cannot hide")
        );
        assert!(!report.is_clean());
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn residual_pixels_downgrade_the_report() {
        let fake = Fake::new(Mode::Present);
        let (_, report) = capture_excluding_overlays(&fake, |_| {
            Ok::<_, String>((
                (),
                ResidualCheck::Residual {
                    reason: "window did not repaint".into(),
                },
            ))
        })
        .unwrap();
        assert_eq!(
            report,
            AgentOverlayCapture::not_excluded("window did not repaint")
        );
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn repaired_pixels_name_both_mechanisms() {
        let fake = Fake::new(Mode::Present);
        let (_, report) = capture_excluding_overlays(&fake, |_| {
            Ok::<_, String>((
                (),
                ResidualCheck::Repaired {
                    method: "save_under",
                },
            ))
        })
        .unwrap();
        assert_eq!(
            report,
            AgentOverlayCapture::excluded("fake_hide+save_under")
        );
    }

    #[test]
    fn concurrent_captures_never_overlap_their_exclusions() {
        let fake = Arc::new(Fake::new(Mode::Present));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let fake = Arc::clone(&fake);
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        capture_excluding_overlays(fake.as_ref(), |_| {
                            std::thread::yield_now();
                            Ok::<_, String>(((), ResidualCheck::Clean))
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(fake.counters.excluded.load(Ordering::SeqCst), 200);
        assert_eq!(fake.counters.restored.load(Ordering::SeqCst), 200);
        assert_eq!(fake.counters.max_hidden.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn summary_note_is_added_only_when_overlay_pixels_may_remain() {
        let mut clean = String::from("desktop screenshot");
        append_summary_note(&mut clean, &AgentOverlayCapture::excluded("m"));
        append_summary_note(&mut clean, &AgentOverlayCapture::not_present());
        assert_eq!(clean, "desktop screenshot");

        let mut caveat = String::from("desktop screenshot");
        append_summary_note(&mut caveat, &AgentOverlayCapture::not_excluded("no API"));
        assert_eq!(
            caveat,
            "desktop screenshot; the Driver's agent cursor overlay may appear in this image (no API)"
        );
    }

    #[test]
    fn no_overlay_excluder_reports_not_present() {
        let (_, report) =
            capture_excluding_overlays(&NoOverlay, |_| Ok::<_, String>(((), ResidualCheck::Clean)))
                .unwrap();
        assert_eq!(report.status, AgentOverlayCaptureStatus::NotPresent);
    }

    #[test]
    fn pending_command_is_present_until_a_frame_is_composed() {
        let t0 = Instant::now();
        let grace = Duration::from_millis(250);
        let state = OverlayPresenceState {
            last_command: Some(t0),
            ..Default::default()
        };
        assert!(may_show_pixels_at(state, grace, t0));

        let frame_at = t0 + Duration::from_millis(10);
        let state = OverlayPresenceState {
            last_command: Some(t0),
            last_frame: Some(frame_at),
            ..Default::default()
        };
        assert!(
            !may_show_pixels_at(state, grace, frame_at + grace),
            "a command already covered by a cleared frame is not pending"
        );

        let cue_at = frame_at + Duration::from_millis(10);
        let state = OverlayPresenceState {
            last_command: Some(cue_at),
            last_frame: Some(frame_at),
            ..Default::default()
        };
        assert!(may_show_pixels_at(state, grace, cue_at));

        let state = OverlayPresenceState {
            frame_paints: true,
            last_command: Some(cue_at),
            last_frame: Some(cue_at),
            ..Default::default()
        };
        assert!(may_show_pixels_at(state, grace, cue_at + grace));
    }

    #[test]
    fn pending_command_is_excluded_until_a_frame_is_composed() {
        // Mirrors the macOS OverlayExcluder at the shared boundary: its
        // `exclude()` consults the same OverlayPresence the render loop and
        // send_command update. No macOS host is needed for this decision chain.
        struct PresenceExcluder<'a>(&'a OverlayPresence);
        impl OverlayCaptureExcluder for PresenceExcluder<'_> {
            type Hidden = ();

            fn exclude(&self) -> ExclusionStart<()> {
                if self.0.may_show_pixels() {
                    ExclusionStart::Excluded {
                        method: "presence_hide",
                        hidden: (),
                    }
                } else {
                    ExclusionStart::NotPresent
                }
            }

            fn restore(&self, _hidden: ()) {}
        }

        let presence = OverlayPresence::new(Duration::ZERO);
        // A tool cue queues a command that re-reveals an idle-faded cursor, but
        // the render loop has not composed the frame that shows it yet.
        presence.note_command();
        let (_, report) = capture_excluding_overlays(&PresenceExcluder(&presence), |hidden| {
            assert!(hidden.is_some(), "a pending command must trigger exclusion");
            Ok::<_, String>(((), ResidualCheck::Clean))
        })
        .unwrap();
        assert_eq!(report.status, AgentOverlayCaptureStatus::Excluded);
        assert!(report.is_clean());

        // The render loop drains the queue and composes a cleared frame; a
        // command noted before that drain is no longer pending, so NotPresent
        // is now honest.
        presence.note_frame(false, Instant::now());
        let (_, report) = capture_excluding_overlays(&PresenceExcluder(&presence), |hidden| {
            assert!(hidden.is_none());
            Ok::<_, String>(((), ResidualCheck::Clean))
        })
        .unwrap();
        assert_eq!(report.status, AgentOverlayCaptureStatus::NotPresent);
    }

    #[test]
    fn clear_grace_bridges_the_compositor_but_then_expires() {
        let t0 = Instant::now();
        let grace = Duration::from_millis(250);
        let state = OverlayPresenceState {
            last_paint: Some(t0),
            ..Default::default()
        };
        assert!(may_show_pixels_at(state, grace, t0 + grace / 2));
        assert!(!may_show_pixels_at(state, grace, t0 + grace));
    }

    #[test]
    fn overlay_presence_records_commands_and_frames() {
        let presence = OverlayPresence::new(Duration::from_millis(250));
        assert!(!presence.may_show_pixels());
        presence.note_command();
        assert!(presence.may_show_pixels());
        presence.note_frame(false, Instant::now());
        assert!(!presence.may_show_pixels());
        presence.note_command();
        assert!(presence.may_show_pixels());
        presence.note_frame(true, Instant::now());
        assert!(presence.may_show_pixels());
    }

    #[test]
    fn command_queued_after_the_drain_stays_pending_past_that_frame() {
        let presence = OverlayPresence::new(Duration::ZERO);
        // The render loop starts draining, a tool queues a command it misses,
        // and only then does the loop compose the frame it drained for.
        let drained_at = Instant::now();
        presence.note_command();
        presence.note_frame(false, drained_at);
        assert!(
            presence.may_show_pixels(),
            "a command the drain missed is not shown by that frame"
        );
        presence.note_frame(false, Instant::now());
        assert!(!presence.may_show_pixels());
    }
}
