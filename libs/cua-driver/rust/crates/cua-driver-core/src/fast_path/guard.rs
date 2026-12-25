// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Run the checks at act time and turn their verdict into what the action
//! does: go on, go on at another point, or refuse. The adapter supplies the
//! live readings, and each is taken only when a verdict needs it.

use super::classify::{classify, HitInfo, TargetClass, TreeStats};
use super::fingerprint::{
    verify_element, Delivery, ElementFingerprint, ElementObservation, HitOutcome,
};
use super::pixel_guard::{self, CropSource, PixelGuardConfig};
use super::reason::{Reason, Verdict};
use super::store::GuardStore;
use super::window::{verify_window, PointerDelivery, WindowFingerprint, WindowObservation};
use super::{mode, wire, FastPathMode, Rect};
use crate::desktop_state::{desktop, Dispatch, Window};
use crate::protocol::ToolResult;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the caller does after a guard.
pub enum Outcome {
    /// Act. `summary` goes into the result under `fast_path`; `relocate` is
    /// a point offset in screen points for a proven pure move.
    Proceed {
        summary: Option<Value>,
        relocate: Option<(f64, f64)>,
    },
    Refuse(ToolResult),
}

impl Outcome {
    fn proceed(summary: Option<Value>) -> Self {
        Self::Proceed {
            summary,
            relocate: None,
        }
    }
}

/// One guarded action, from its first reading to its outcome.
struct Check<'a> {
    tool: &'a str,
    pid: i32,
    window_id: u64,
    started: Instant,
}

impl Check<'_> {
    /// `scale` is how many units of a relocation make one screen point.
    fn finish(
        self,
        verdict: Verdict,
        class: Option<TargetClass>,
        verified: &str,
        scale: f64,
    ) -> Outcome {
        let ms = millis(self.started);
        let tool = self.tool;
        tracing::debug!(
            target: "cua_driver::fast_path",
            tool, verified, check_ms = ms, verdict = ?verdict, "fast-path check"
        );
        let summary = || Some(wire::check_summary(&verdict, class, verified, ms));
        match &verdict {
            Verdict::Refuse { reason, detail } if mode().enforces() => {
                Outcome::Refuse(wire::refusal(
                    tool,
                    *reason,
                    detail,
                    class,
                    self.pid,
                    Some(self.window_id),
                    ms,
                ))
            }
            Verdict::Relocated { dx, dy } if mode().enforces() => Outcome::Proceed {
                summary: summary(),
                relocate: Some((dx / scale, dy / scale)),
            },
            _ => Outcome::proceed(summary()),
        }
    }
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// The token path: check the cached element `index` of `snapshot_id` against
/// its fingerprint. `hit_test` is given when the action is delivered as a
/// pointer event at the element's centre, and says what is at that point.
pub fn guard_element(
    store: &GuardStore,
    pid: i32,
    window_id: u64,
    (snapshot_id, index): (u32, usize),
    now: impl FnOnce() -> ElementObservation,
    hit_test: Option<impl FnOnce((f64, f64)) -> HitOutcome>,
) -> Outcome {
    if !mode().checks() {
        return Outcome::proceed(None);
    }
    let check = Check {
        tool: "click",
        pid,
        window_id,
        started: Instant::now(),
    };
    let Some((_, _, want)) = store.element(snapshot_id, index) else {
        // Read before the flag was on: nothing to compare.
        return Outcome::proceed(Some(wire::check_summary(&Verdict::Ok, None, "none", 0.0)));
    };
    let now = now();
    let delivery = if hit_test.is_some() {
        Delivery::Pixel
    } else {
        Delivery::Semantic
    };
    let hit = hit_test.and_then(|test| now.frame.map(|frame| test(frame.center())));
    let mut verdict = verify_element(&want, &now, delivery, hit);
    // Pixel delivery recomputes the point from the live frame anyway, so a
    // proven pure move is fine once the new point hits the element.
    if let Verdict::Relocated { .. } = verdict {
        verdict = if hit == Some(HitOutcome::Target) {
            Verdict::Ok
        } else {
            Verdict::refuse(
                Reason::Moved,
                "the element moved and is covered at its new spot",
            )
        };
    }
    check.finish(verdict, Some(TargetClass::Rich), "ax", 1.0)
}

/// The live readings of one point in one window.
pub trait PointNative: Send + 'static {
    /// The element a hit-test returned.
    type Hit;
    fn window(&self, want: &WindowFingerprint) -> WindowObservation;
    fn hit(&self, screen: (f64, f64)) -> Option<Self::Hit>;
    fn describe(&self, hit: &Self::Hit) -> HitInfo;
    /// `hit` or one of its ancestors has the fingerprint's role and label:
    /// a click at a point carries no reference, only what was seen there.
    fn matches(&self, hit: &Self::Hit, want: &ElementFingerprint) -> bool;
    /// Crops of the window itself. A capture whose size is not `size` means
    /// that the window changed.
    fn crops(&self, size: (usize, usize)) -> impl CropSource;
}

/// A pointer action at one point of a window.
pub struct PointerAction<'a> {
    pub tool: &'a str,
    pub session: Option<String>,
    pub pid: i32,
    pub window_id: u64,
    /// In window points.
    pub local: (f64, f64),
    /// In screen points.
    pub screen: (f64, f64),
    pub foreground: bool,
}

/// The pixel path: window guards for every action, then the element check
/// where the tree saw an element at the point, or the pixel check where it
/// did not (sparse, no tree, remote surfaces).
pub async fn guard_pixel(
    store: Arc<GuardStore>,
    action: PointerAction<'_>,
    native: impl PointNative,
) -> Outcome {
    if !mode().checks() {
        return Outcome::proceed(None);
    }
    let PointerAction {
        tool,
        session,
        pid,
        window_id,
        local,
        screen,
        foreground,
    } = action;
    let check = Check {
        tool,
        pid,
        window_id,
        started: Instant::now(),
    };
    let (verdict, class, verified, scale) = tokio::task::spawn_blocking(move || {
        let session = session.as_deref();
        let at = (session, pid, window_id);
        verify_point(&store, at, local, screen, foreground, &native)
    })
    .await
    .unwrap_or((Verdict::Ok, None, "none", 1.0));
    check.finish(verdict, class, verified, scale)
}

type Verified = (Verdict, Option<TargetClass>, &'static str, f64);

fn verify_point(
    store: &GuardStore,
    (session, pid, window_id): (Option<&str>, i32, u64),
    local: (f64, f64),
    screen: (f64, f64),
    foreground: bool,
    native: &impl PointNative,
) -> Verified {
    let image = store.image(session, pid, window_id);
    let window = image
        .as_ref()
        .map(|i| i.window)
        .or_else(|| store.window(session, pid, window_id));
    if let Some(want) = window.as_ref() {
        let delivery = if foreground {
            PointerDelivery::Screen
        } else {
            PointerDelivery::Background
        };
        let verdict = verify_window(want, &native.window(want), delivery);
        if !verdict.is_ok() {
            return (verdict, None, "window", 1.0);
        }
    }
    let hit = native.hit(screen);
    let info = hit.as_ref().map(|hit| native.describe(hit));
    let frame = window.map_or(Rect::new(0.0, 0.0, 0.0, 0.0), |w| w.frame);
    let stats = store
        .latest_stats(session, pid, window_id)
        .map(|(elements, thin_frames)| TreeStats {
            elements,
            thin_frames,
        });
    let class = classify(info.as_ref(), stats.as_ref(), frame);
    let seen = store.element_at(session, pid, window_id, screen.0, screen.1);

    // Rich target the agent saw in the tree: the element there now must be
    // the one it saw (or contain the hit).
    if class == TargetClass::Rich {
        if let (Some(want), Some(hit)) = (seen.as_ref(), hit.as_ref()) {
            let verdict = if native.matches(hit, want) {
                Verdict::Ok
            } else {
                Verdict::refuse(
                    Reason::HitMismatch,
                    format!(
                        "you saw {} {:?} at this point; something else is there now",
                        want.role,
                        want.label.clone().unwrap_or_default()
                    ),
                )
            };
            return (verdict, Some(class), "ax", 1.0);
        }
    }
    // Sparse, remote, or a rich point the tree never listed: pixels.
    let Some(read) = image else {
        return (Verdict::Ok, Some(class), "window_only", 1.0);
    };
    let scale = read.window.scale.max(1.0);
    let point = (local.0 * scale, local.1 * scale);
    let config = PixelGuardConfig::for_scale(scale, class == TargetClass::Remote);
    let mut crops = native.crops((read.image.width, read.image.height));
    let check = pixel_guard::check(&read.image, point, &config, &mut crops);
    (check.verdict, Some(class), "pixels", scale)
}

/// How many parents upward from a link may match an enclosing text element.
const MAX_LINK_TEXT_ANCESTORS: usize = 3;

/// Whether `hit`, the element at `target`'s centre, stands for `target`.
///
/// `within` says that it is the target or something inside it. For an inline
/// link, the macOS hit-test often returns the enclosing text instead of the
/// link itself, so a link also accepts a text element that holds it, reached
/// through text elements only: crossing a layout or clipping container
/// (`AXGroup`, `AXScrollArea`, `AXSheet`, `AXWindow`, `AXWebArea`) would accept
/// anything around it.
pub fn hit_outcome<E: PartialEq>(
    role: &str,
    within: bool,
    hit: &E,
    target: &E,
    parent: impl Fn(&E) -> Option<E>,
    role_of: impl Fn(&E) -> Option<String>,
) -> HitOutcome {
    let encloses = || {
        let mut next = parent(target);
        for _ in 0..MAX_LINK_TEXT_ANCESTORS {
            let Some(text) = next
                .filter(|e| matches!(role_of(e).as_deref(), Some("AXStaticText" | "AXTextArea")))
            else {
                return false;
            };
            if &text == hit {
                return true;
            }
            next = parent(&text);
        }
        false
    };
    if within || (role == "AXLink" && encloses()) {
        HitOutcome::Target
    } else {
        HitOutcome::Other
    }
}

/// Whether a window can receive a screen-point click at a point of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cover {
    /// On screen, holds the point, and no other interactive window covers it.
    Uncovered,
    /// This other window, not the driver's, is in front and would receive the
    /// click (or pass-through could not be confirmed).
    Covered(Window),
    /// The target is not on screen.
    TargetMissing,
    /// The target is on screen, but does not hold the point.
    PointOutsideTarget,
}

/// How long a raise may take to show in the window order.
const RAISE_SETTLE: Duration = Duration::from_millis(250);
const RAISE_POLL: Duration = Duration::from_millis(15);

/// A foreground click withheld because the target window could not be
/// confirmed uncovered at the point after activation.
#[derive(Debug)]
pub struct Occluded {
    pub target: Window,
    pub detail: &'static str,
    pub check_ms: f64,
}

impl std::fmt::Display for Occluded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail)
    }
}

impl std::error::Error for Occluded {}

/// Check, once foreground activation has raised `target`, that nothing covers
/// the point a global event is about to hit. `probe` reads the window order.
///
/// Returns `Ok(Some(summary))` in `shadow` mode when the check would have
/// refused, `Ok(None)` when uncovered or when checks are off, and
/// `Err(Occluded)` when enforcing and the target stayed blocked past
/// [`RAISE_SETTLE`].
pub fn ensure_uncovered(
    target: Window,
    probe: impl FnMut() -> Cover,
) -> anyhow::Result<Option<Value>> {
    let dispatch = Dispatch::current();
    let deadline = dispatch.limit(Instant::now() + RAISE_SETTLE);
    let wait = |until| desktop().changed_after(desktop().snapshot().epoch, until);
    uncovered_by(mode(), target, deadline, || dispatch.check(), probe, wait)
}

fn uncovered_by(
    mode: FastPathMode,
    target: Window,
    deadline: Instant,
    mut check_cancel: impl FnMut() -> anyhow::Result<()>,
    mut probe: impl FnMut() -> Cover,
    mut wait_until: impl FnMut(Instant),
) -> anyhow::Result<Option<Value>> {
    if !mode.checks() {
        return Ok(None);
    }
    let started = Instant::now();
    let (cover, detail) = loop {
        check_cancel()?;
        let blocked = match probe() {
            Cover::Uncovered => return Ok(None),
            Cover::Covered(by) if by.pid == target.pid => {
                (Some(by.id), "another window covers the point")
            }
            Cover::Covered(by) => (Some(by.id), "another app's window is at the point"),
            Cover::TargetMissing => (None, "target window is no longer on screen"),
            Cover::PointOutsideTarget => (None, "point is outside the target window"),
        };
        check_cancel()?;
        let now = Instant::now();
        if now >= deadline {
            break blocked;
        }
        wait_until(deadline.min(now + RAISE_POLL));
    };
    let check_ms = millis(started);
    tracing::debug!(
        target: "cua_driver::fast_path",
        window_id = target.id,
        ?cover,
        check_ms,
        detail,
        "fast-path occlusion check"
    );
    if mode.enforces() {
        return Err(anyhow::Error::new(Occluded {
            target,
            detail,
            check_ms,
        }));
    }
    let verdict = Verdict::refuse(Reason::Occluded, detail);
    Ok(Some(wire::check_summary(
        &verdict, None, "window", check_ms,
    )))
}

/// The refusal for an [`Occluded`] delivery error; `None` for any other.
pub fn occluded_result(tool: &str, error: &anyhow::Error) -> Option<ToolResult> {
    let occluded = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Occluded>())?;
    Some(wire::refusal(
        tool,
        Reason::Occluded,
        occluded.detail,
        None,
        occluded.target.pid as i32,
        Some(occluded.target.id),
        occluded.check_ms,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_path::pixel::GrayImage;
    use crate::fast_path::store::SnapshotFingerprints;

    const TARGET: Window = Window { pid: 42, id: 7 };
    const OTHER: Window = Window { pid: 99, id: 9 };

    #[test]
    fn an_occluded_delivery_keeps_the_guard_refusal_through_context() {
        let error = anyhow::Error::new(Occluded {
            target: TARGET,
            detail: "another window covers the point",
            check_ms: 1.0,
        })
        .context("foreground click failed")
        .context("delivery wrapper");
        let refusal = occluded_result("click", &error).expect("typed error in chain");
        let structured = refusal.structured_content.expect("structured refusal");
        assert_eq!(structured["reason"], "occluded");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["next_call"]["args"]["window_id"], 7);
        assert!(occluded_result("click", &anyhow::anyhow!("other")).is_none());
    }

    #[test]
    fn ensure_uncovered_fails_closed_for_missing_outside_and_covered_targets() {
        for (cover, expected_detail) in [
            (Cover::TargetMissing, "target window is no longer on screen"),
            (
                Cover::PointOutsideTarget,
                "point is outside the target window",
            ),
            (
                Cover::Covered(Window { pid: 42, id: 9 }),
                "another window covers the point",
            ),
            (
                Cover::Covered(OTHER),
                "another app's window is at the point",
            ),
        ] {
            let err = uncovered_by(
                FastPathMode::Guard,
                TARGET,
                Instant::now(),
                || Ok(()),
                || cover,
                |_| panic!("must not wait after deadline"),
            )
            .expect_err("must fail closed");
            let refusal = occluded_result("click", &err).expect("occluded error");
            let structured = refusal.structured_content.expect("structured refusal");
            assert_eq!(structured["reason"], "occluded");
            assert_eq!(structured["detail"], expected_detail);
        }
    }

    #[test]
    fn ensure_uncovered_retries_all_blocked_states_and_reports_shadow_verdict() {
        let mut states = [
            Cover::Covered(OTHER),
            Cover::TargetMissing,
            Cover::PointOutsideTarget,
            Cover::Uncovered,
        ]
        .into_iter();
        let mut waits = 0;
        let outcome = uncovered_by(
            FastPathMode::Guard,
            TARGET,
            Instant::now() + Duration::from_secs(1),
            || Ok(()),
            || states.next().unwrap_or(Cover::Uncovered),
            |_| waits += 1,
        )
        .expect("should succeed once window settles");
        assert_eq!(outcome, None);
        assert_eq!(waits, 3);

        // Shadow mode succeeds while carrying `would_refuse` and `detail`.
        let shadow = uncovered_by(
            FastPathMode::Shadow,
            TARGET,
            Instant::now(),
            || Ok(()),
            || Cover::TargetMissing,
            |_| {},
        )
        .expect("shadow mode does not refuse")
        .expect("shadow summary");
        assert_eq!(shadow["would_refuse"], "occluded");
        assert_eq!(shadow["detail"], "target window is no longer on screen");

        // Off mode returns immediately without probing or checking cancellation.
        let off = uncovered_by(
            FastPathMode::Off,
            TARGET,
            Instant::now(),
            || panic!("off mode skips cancellation check"),
            || panic!("off mode skips probe"),
            |_| panic!("off mode skips wait"),
        )
        .expect("off mode succeeds");
        assert_eq!(off, None);
    }

    #[test]
    fn ensure_uncovered_stops_immediately_when_cancelled() {
        let mut checks = 0;
        let mut waits = 0;
        let err = uncovered_by(
            FastPathMode::Guard,
            TARGET,
            Instant::now() + Duration::from_secs(5),
            || {
                checks += 1;
                if checks >= 2 {
                    anyhow::bail!("input interrupted: request ended");
                }
                Ok(())
            },
            || Cover::TargetMissing,
            |_| waits += 1,
        )
        .expect_err("cancelled dispatch returns error");
        assert!(occluded_result("click", &err).is_none());
        assert!(err.to_string().contains("input interrupted"));
        assert_eq!(waits, 0);
    }

    #[test]
    fn axlink_hit_accepts_bounded_enclosing_text_parent_only() {
        // 0: AXWindow
        // 1: AXGroup (parent 0)
        // 2: AXScrollArea (parent 1)
        // 3: AXStaticText (parent 2)
        // 4: AXLink (parent 3)
        // 5: sibling AXStaticText (parent 2)
        // 6: AXTextArea (parent 2)
        // 7: AXLink (parent 6)
        // 8: AXStaticText (parent 3) -- hop 2
        // 9: AXStaticText (parent 8) -- hop 1
        // 10: AXLink (parent 9)
        // 11: AXStaticText (parent 9)
        // 12: AXLink (parent 11) -- node 3 is 4 hops away (> MAX_LINK_TEXT_ANCESTORS)
        // 13: AXStaticText (parent 0)
        // 14: AXGroup (parent 13)
        // 15: AXLink (parent 14) -- separated from AXStaticText by AXGroup
        // 16: AXSheet (parent 0)
        // 17: AXLink (parent 16)
        // 18: None role (parent 3)
        // 19: AXLink (parent 18)
        let tree: [(Option<usize>, Option<&str>); 20] = [
            (None, Some("AXWindow")),
            (Some(0), Some("AXGroup")),
            (Some(1), Some("AXScrollArea")),
            (Some(2), Some("AXStaticText")),
            (Some(3), Some("AXLink")),
            (Some(2), Some("AXStaticText")),
            (Some(2), Some("AXTextArea")),
            (Some(6), Some("AXLink")),
            (Some(3), Some("AXStaticText")),
            (Some(8), Some("AXStaticText")),
            (Some(9), Some("AXLink")),
            (Some(9), Some("AXStaticText")),
            (Some(11), Some("AXLink")),
            (Some(0), Some("AXStaticText")),
            (Some(13), Some("AXGroup")),
            (Some(14), Some("AXLink")),
            (Some(0), Some("AXSheet")),
            (Some(16), Some("AXLink")),
            (Some(3), None),
            (Some(18), Some("AXLink")),
        ];
        let outcome = |role: &str, within: bool, hit: usize, target: usize| {
            hit_outcome(
                role,
                within,
                &hit,
                &target,
                |&id| tree[id].0,
                |&id| tree[id].1.map(str::to_owned),
            )
        };
        let matches = |hit, link| outcome("AXLink", false, hit, link) == HitOutcome::Target;

        // Direct AXStaticText and AXTextArea parents match.
        assert!(matches(3, 4));
        assert!(matches(6, 7));
        // Nested text up to MAX_LINK_TEXT_ANCESTORS (3 hops) matches; 4 hops fails.
        assert!(matches(3, 10));
        assert!(!matches(3, 12));
        // Sibling static text and unrelated nodes fail.
        assert!(!matches(5, 4));
        // Generic containers never match, even when direct or enclosing.
        for container in [0, 1, 2] {
            assert!(!matches(container, 4), "container {container}");
        }
        assert!(!matches(16, 17));
        assert!(!matches(14, 15));
        // Walk stops at generic containers and unreadable roles.
        assert!(!matches(13, 15));
        assert!(!matches(3, 19));

        // Only a link consults the enclosing-text fallback.
        assert_eq!(outcome("AXButton", false, 3, 4), HitOutcome::Other);
        assert_eq!(outcome("AXButton", true, 0, 4), HitOutcome::Target);
    }

    /// One read of a button in a window, and the live state a test changes.
    #[derive(Clone)]
    struct Live {
        window: Rect,
        pid: i32,
        hit: Option<&'static str>,
        captured: bool,
    }

    const WINDOW: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 400.0,
        h: 300.0,
    };
    const BUTTON: Rect = Rect {
        x: 100.0,
        y: 100.0,
        w: 80.0,
        h: 24.0,
    };

    fn fingerprint() -> ElementFingerprint {
        ElementFingerprint {
            role: "AXButton".into(),
            label: Some("Save".into()),
            frame: Some(BUTTON),
            ..Default::default()
        }
    }

    fn read() -> Arc<GuardStore> {
        let store = GuardStore::default();
        store.put_snapshot(
            1,
            SnapshotFingerprints {
                session: None,
                pid: 42,
                window_id: 7,
                elements: vec![fingerprint()],
                element_count: 40,
                thin_frames: 0,
            },
        );
        store.put_window(
            None,
            42,
            WindowFingerprint {
                window_id: 7,
                pid: 42,
                frame: WINDOW,
                scale: 1.0,
            },
        );
        Arc::new(store)
    }

    impl PointNative for Live {
        type Hit = &'static str;
        fn window(&self, want: &WindowFingerprint) -> WindowObservation {
            WindowObservation {
                exists: true,
                pid: self.pid,
                frame: self.window,
                scale: want.scale,
                visible: true,
                pid_at_point: None,
                covered_at_point: None,
            }
        }
        fn hit(&self, _: (f64, f64)) -> Option<&'static str> {
            self.hit
        }
        fn describe(&self, _: &&'static str) -> HitInfo {
            HitInfo {
                role: Some("AXButton".into()),
                has_label: true,
                frame: Some(BUTTON),
                ..Default::default()
            }
        }
        fn matches(&self, hit: &&'static str, want: &ElementFingerprint) -> bool {
            want.label.as_deref() == Some(*hit)
        }
        fn crops(&self, _: (usize, usize)) -> impl CropSource {
            struct Never(bool);
            impl CropSource for Never {
                fn capture(&mut self, _: i64, _: i64, _: usize, _: usize) -> Option<GrayImage> {
                    assert!(self.0, "no picture was read");
                    None
                }
                fn sleep_ms(&mut self, _: u64) {}
            }
            Never(self.captured)
        }
    }

    fn with_mode(mode: FastPathMode) -> impl Drop {
        struct Restore(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
        impl Drop for Restore {
            fn drop(&mut self) {
                super::super::set_mode(FastPathMode::Off);
            }
        }
        let lock = super::super::tests_lock();
        super::super::set_mode(mode);
        Restore(lock)
    }

    fn reason(outcome: Outcome) -> Option<Value> {
        match outcome {
            Outcome::Refuse(refusal) => Some(refusal.structured_content?["reason"].take()),
            Outcome::Proceed { .. } => None,
        }
    }

    #[test]
    fn a_token_is_checked_against_what_was_read() {
        type HitTest = fn((f64, f64)) -> HitOutcome;
        let store = read();
        let seen = |dx: f64| ElementObservation {
            valid: true,
            role: Some("AXButton".into()),
            label: Some("Save".into()),
            frame: Some(Rect {
                x: BUTTON.x + dx,
                ..BUTTON
            }),
            ..Default::default()
        };
        let guard = |now: ElementObservation, hit: Option<HitTest>| {
            guard_element(&store, 42, 7, (1, 0), || now, hit)
        };
        {
            let _mode = with_mode(FastPathMode::Off);
            let never = || panic!("off reads nothing");
            let outcome = guard_element(&store, 42, 7, (1, 0), never, None::<HitTest>);
            assert!(matches!(outcome, Outcome::Proceed { summary: None, .. }));
        }
        let _mode = with_mode(FastPathMode::Guard);
        assert_eq!(reason(guard(seen(0.0), None)), None);
        let renamed = ElementObservation {
            role: Some("AXLink".into()),
            ..seen(0.0)
        };
        assert_eq!(reason(guard(renamed, None)).unwrap(), "role_changed");
        // A move is fine once the new centre hits the element.
        let at_new_centre: HitTest = |(x, _)| {
            assert_eq!(x, 190.0);
            HitOutcome::Target
        };
        assert_eq!(reason(guard(seen(50.0), Some(at_new_centre))), None);
        let covered: HitTest = |_| HitOutcome::Other;
        assert!(reason(guard(seen(50.0), Some(covered))).is_some());
    }

    #[tokio::test]
    // The mode is process-wide, and nothing here waits on another test.
    #[allow(clippy::await_holding_lock)]
    async fn a_point_is_checked_against_the_window_and_the_tree() {
        let store = read();
        let live = Live {
            window: WINDOW,
            pid: 42,
            hit: Some("Save"),
            captured: false,
        };
        let guard = |live: Live, screen| {
            let action = PointerAction {
                tool: "click",
                session: None,
                pid: 42,
                window_id: 7,
                local: screen,
                screen,
                foreground: false,
            };
            guard_pixel(store.clone(), action, live)
        };
        let on_button = BUTTON.center();
        let verified = |outcome| match outcome {
            Outcome::Proceed { summary, .. } => summary.unwrap()["verified"].take(),
            Outcome::Refuse(refusal) => panic!("{refusal:?}"),
        };
        let _mode = with_mode(FastPathMode::Guard);
        assert_eq!(verified(guard(live.clone(), on_button).await), "ax");
        // Nothing was read there, and no picture was taken.
        let elsewhere = guard(live.clone(), (10.0, 10.0)).await;
        assert_eq!(verified(elsewhere), "window_only");
        let replaced = Live {
            hit: Some("Delete"),
            ..live.clone()
        };
        let outcome = guard(replaced.clone(), on_button).await;
        assert_eq!(reason(outcome).unwrap(), "hit_mismatch");
        let other_owner = Live { pid: 99, ..live };
        let outcome = guard(other_owner, on_button).await;
        assert_eq!(reason(outcome).unwrap(), "window_changed");

        // Shadow mode says so and acts.
        super::super::set_mode(FastPathMode::Shadow);
        let Outcome::Proceed { summary, .. } = guard(replaced, on_button).await else {
            panic!("shadow never refuses");
        };
        assert_eq!(summary.unwrap()["would_refuse"], "hit_mismatch");
    }
}
