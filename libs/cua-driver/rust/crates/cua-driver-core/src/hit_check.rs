// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `click` `verify_hit` (#6031): post an element's pixel click only when a
//! hit test at its centre finds the element.
//!
//! An element's accessibility action is not always usable, and the caller's
//! fallback is a pixel click at the element's centre. When something covers
//! that point the click lands on whatever is on top. With `verify_hit` the
//! adapter brings the element's window to the front, reads the element's
//! centre, hit-tests that point and posts one left pixel click there only
//! when the hit element is the target or one of its descendants. Every other
//! outcome sends nothing and refuses with a stable code.
//!
//! This module owns the platform-free parts: argument validation, the
//! ancestor walk and the refusal mapping. Adapters supply "front", "centre",
//! "hit" and "post" through [`HitProbe`] and their own fronting and posting.

use crate::protocol::ToolResult;
use serde_json::{json, Value};

/// How many ancestors of the hit element the walk compares with the target.
pub const MAX_ANCESTORS: usize = 16;

/// The `verify_hit` input property, the same on every backend.
pub fn verify_hit_schema() -> Value {
    json!({
        "type": "boolean",
        "description": "With element_token only: bring the element's window to the front, hit-test the \
            element's centre, and post one left pixel click there only when the hit element is the \
            target or inside it. Otherwise nothing is sent and the click is refused with \
            hit_mismatch, hit_check_unavailable or foreground_unavailable. Valid with the default \
            press action, the left button, no modifier and no x/y; it is foreground delivery. \
            With count above 1 the hit test runs again before every press, and a press whose \
            check fails is not sent; the result then names the clicks sent (effect partial). \
            Default false."
    })
}

/// Why a `verify_hit` click sent nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitRefusal {
    /// Another element, or none, is at the element's centre, or the element
    /// has no on-screen centre.
    HitMismatch,
    /// The centre read, the hit test or the ancestor walk failed, or the
    /// backend cannot hit-test.
    HitCheckUnavailable,
    /// The element's window did not come to the front.
    ForegroundUnavailable,
}

impl HitRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::HitMismatch => "hit_mismatch",
            Self::HitCheckUnavailable => "hit_check_unavailable",
            Self::ForegroundUnavailable => "foreground_unavailable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::HitMismatch => "The element is not what a hit test finds at its centre, so a click there would land on something else.",
            Self::HitCheckUnavailable => "The hit test at the element's centre could not be completed.",
            Self::ForegroundUnavailable => "The element's window did not come to the front, so its centre cannot be hit-tested.",
        }
    }
}

/// A `verify_hit` refusal: `status: "refused"`, the code and a message that
/// says nothing was sent.
pub fn refusal(refusal: HitRefusal, detail: &str) -> ToolResult {
    let message = if detail.is_empty() {
        format!("click: {} Nothing was sent.", refusal.message())
    } else {
        format!("click: {} ({detail}) Nothing was sent.", refusal.message())
    };
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "code": refusal.code(),
        "effect": "refused",
        "verify_hit": true,
        "refusal": { "code": refusal.code(), "message": message },
    }))
}

/// The refusal for a backend with no hit test.
pub fn unsupported(backend: &str) -> ToolResult {
    refusal(
        HitRefusal::HitCheckUnavailable,
        &format!("the {backend} backend has no hit test"),
    )
}

fn invalid(detail: &str) -> ToolResult {
    let message = format!("click: {detail} Nothing was sent.");
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "code": "invalid_arguments",
        "effect": "refused",
        "refusal": { "code": "invalid_arguments", "message": message },
    }))
}

fn present(args: &Value, key: &str) -> Option<Value> {
    args.get(key).filter(|value| !value.is_null()).cloned()
}

/// Whether the call asks for `verify_hit`. A `true` is accepted only with
/// `element_token`, the default press action, the left button, no modifier
/// and no `x`/`y`; any other combination is refused with `invalid_arguments`
/// before any input.
pub fn requested(args: &Value) -> Result<bool, ToolResult> {
    let Some(raw) = present(args, "verify_hit") else {
        return Ok(false);
    };
    let Some(on) = raw.as_bool() else {
        return Err(invalid("verify_hit must be a boolean."));
    };
    if !on {
        return Ok(false);
    }
    if !present(args, "element_token").is_some_and(|token| token.is_string()) {
        return Err(invalid("verify_hit needs element_token."));
    }
    if present(args, "x").is_some() || present(args, "y").is_some() {
        return Err(invalid("verify_hit takes element_token, not x/y."));
    }
    if let Some(action) = present(args, "action") {
        if action.as_str() != Some("press") {
            return Err(invalid(
                "verify_hit is valid only with the default press action.",
            ));
        }
    }
    if let Some(button) = present(args, "button") {
        if !matches!(button.as_str(), Some("" | "left")) {
            return Err(invalid("verify_hit is valid only with the left button."));
        }
    }
    if let Some(modifier) = present(args, "modifier") {
        if !modifier.as_array().is_some_and(Vec::is_empty) {
            return Err(invalid("verify_hit is valid only with no modifier."));
        }
    }
    if let Some(mode) = present(args, "delivery_mode") {
        if !mode
            .as_str()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("foreground"))
        {
            return Err(invalid(
                "verify_hit fronts the window, so it is foreground delivery: omit delivery_mode \
                 or pass \"foreground\".",
            ));
        }
    }
    if let Some(count) = present(args, "count") {
        if !count.as_u64().is_some_and(|count| count >= 1) {
            return Err(invalid("click.count must be at least 1."));
        }
    }
    Ok(true)
}

/// The reads a backend supplies for the hit check. `Err` is a failed read;
/// `Ok(None)` is an answer of "nothing".
pub trait HitProbe {
    type Element;
    /// The element's centre on screen, in the space `hit` and the posted
    /// click use.
    fn centre(&mut self, target: &Self::Element) -> Result<Option<(f64, f64)>, String>;
    /// The element at a screen point, across every window.
    fn hit(&mut self, x: f64, y: f64) -> Result<Option<Self::Element>, String>;
    fn parent(&mut self, element: &Self::Element) -> Result<Option<Self::Element>, String>;
    fn same(&mut self, a: &Self::Element, b: &Self::Element) -> Result<bool, String>;
}

/// Whether `hit` is `target` or a descendant of it within
/// [`MAX_ANCESTORS`] ancestors.
pub fn hits_target<P: HitProbe>(
    probe: &mut P,
    hit: P::Element,
    target: &P::Element,
) -> Result<bool, String> {
    let mut current = hit;
    for depth in 0..=MAX_ANCESTORS {
        if probe.same(&current, target)? {
            return Ok(true);
        }
        if depth == MAX_ANCESTORS {
            break;
        }
        match probe.parent(&current)? {
            Some(parent) => current = parent,
            None => break,
        }
    }
    Ok(false)
}

/// Read the target's centre and hit-test it. Returns the point to click, or
/// the refusal and its detail. The adapter fronts the window before and
/// posts the click after, with nothing awaited in between.
pub fn check<P: HitProbe>(
    probe: &mut P,
    target: &P::Element,
) -> Result<(f64, f64), (HitRefusal, String)> {
    let (x, y) = match probe.centre(target) {
        Ok(Some(point)) if point.0.is_finite() && point.1.is_finite() => point,
        Ok(_) => {
            return Err((
                HitRefusal::HitMismatch,
                "the element has no on-screen centre".into(),
            ))
        }
        Err(error) => {
            return Err((
                HitRefusal::HitCheckUnavailable,
                format!("reading the element's centre failed: {error}"),
            ))
        }
    };
    hit_at(probe, target, x, y)?;
    Ok((x, y))
}

/// How long [`check_settled`] lets a just-fronted window's stacking settle.
pub const SETTLE_BUDGET: std::time::Duration = std::time::Duration::from_millis(600);
const SETTLE_STEP: std::time::Duration = std::time::Duration::from_millis(50);

/// [`check`] right after fronting: the window server can report the window
/// focused before its stacking reaches the hit test, so a `hit_mismatch` is
/// retried until `budget` runs out. Every other answer returns at once, and
/// nothing passes without a hit test that finds the target.
pub fn check_settled<P: HitProbe>(
    probe: &mut P,
    target: &P::Element,
    budget: std::time::Duration,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<(f64, f64), (HitRefusal, String)> {
    let mut waited = std::time::Duration::ZERO;
    loop {
        match check(probe, target) {
            Err((HitRefusal::HitMismatch, _)) if waited < budget => {
                sleep(SETTLE_STEP);
                waited += SETTLE_STEP;
            }
            verdict => return verdict,
        }
    }
}

/// How a run of presses ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Presses {
    /// Every press was checked and sent.
    Sent,
    /// The check before the first press failed: nothing was sent.
    Refused(HitRefusal, String),
    /// `sent` presses went out, then the check before the next one failed
    /// and the rest were not sent (`effect: "partial"`, `clicks_sent`).
    Stopped {
        sent: usize,
        refusal: HitRefusal,
        detail: String,
    },
    /// Sending press `sent + 1` failed; it may have been partly delivered.
    Failed { sent: usize, error: String },
}

/// Send `count` presses, running `check` right before each one: `count`
/// applies as for a pixel click, and every press needs its own passing
/// check, so one hit test never covers a press after something changed.
pub fn press_each(
    count: usize,
    mut check: impl FnMut(usize) -> Result<(), (HitRefusal, String)>,
    mut press: impl FnMut(usize) -> Result<(), String>,
) -> Presses {
    for index in 0..count.max(1) {
        if let Err((refusal, detail)) = check(index) {
            return if index == 0 {
                Presses::Refused(refusal, detail)
            } else {
                Presses::Stopped {
                    sent: index,
                    refusal,
                    detail,
                }
            };
        }
        if let Err(error) = press(index) {
            return Presses::Failed { sent: index, error };
        }
    }
    Presses::Sent
}

/// The error a stopped multi-click returns: some presses were sent.
pub fn stopped(sent: usize, count: usize, refusal: HitRefusal, detail: &str) -> ToolResult {
    ToolResult::error(format!(
        "click: verify_hit sent {sent} of {count} presses, then stopped: {} ({detail})",
        refusal.message()
    ))
    .with_structured(json!({
        "code": refusal.code(),
        "verify_hit": true,
        "clicks_sent": sent,
        "effect": "partial",
    }))
}

/// Hit-test one point: `Ok` only when the element there is the target or
/// inside it. An adapter whose posting step moves the pointer first runs
/// this again after the move, immediately before the button goes down.
pub fn hit_at<P: HitProbe>(
    probe: &mut P,
    target: &P::Element,
    x: f64,
    y: f64,
) -> Result<(), (HitRefusal, String)> {
    let hit = match probe.hit(x, y) {
        Ok(Some(hit)) => hit,
        Ok(None) => {
            return Err((
                HitRefusal::HitMismatch,
                format!("no element at ({x:.0},{y:.0})"),
            ))
        }
        Err(error) => {
            return Err((
                HitRefusal::HitCheckUnavailable,
                format!("the hit test at ({x:.0},{y:.0}) failed: {error}"),
            ))
        }
    };
    match hits_target(probe, hit, target) {
        Ok(true) => Ok(()),
        Ok(false) => Err((
            HitRefusal::HitMismatch,
            format!("another element is at ({x:.0},{y:.0})"),
        )),
        Err(error) => Err((
            HitRefusal::HitCheckUnavailable,
            format!("walking up from the hit element failed: {error}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Elements are ids; `parents[id]` is its parent.
    #[derive(Default)]
    struct Fake {
        centre: Option<Result<Option<(f64, f64)>, String>>,
        hit: Option<Result<Option<u32>, String>>,
        parents: std::collections::HashMap<u32, u32>,
        parent_error_at: Option<u32>,
        same_error: bool,
        parent_reads: usize,
        /// Answers for successive hit tests, before `hit` takes over.
        hits: std::collections::VecDeque<Result<Option<u32>, String>>,
    }

    impl HitProbe for Fake {
        type Element = u32;
        fn centre(&mut self, _: &u32) -> Result<Option<(f64, f64)>, String> {
            self.centre.clone().unwrap_or(Ok(Some((10.0, 20.0))))
        }
        fn hit(&mut self, _: f64, _: f64) -> Result<Option<u32>, String> {
            if let Some(next) = self.hits.pop_front() {
                return next;
            }
            self.hit.clone().unwrap_or(Ok(Some(1)))
        }
        fn parent(&mut self, element: &u32) -> Result<Option<u32>, String> {
            self.parent_reads += 1;
            if self.parent_error_at == Some(*element) {
                return Err("parent read failed".into());
            }
            Ok(self.parents.get(element).copied())
        }
        fn same(&mut self, a: &u32, b: &u32) -> Result<bool, String> {
            if self.same_error {
                return Err("compare failed".into());
            }
            Ok(a == b)
        }
    }

    /// A chain `start -> start+1 -> ... -> start+len`.
    fn chain(start: u32, len: u32) -> std::collections::HashMap<u32, u32> {
        (start..start + len).map(|id| (id, id + 1)).collect()
    }

    #[test]
    fn the_target_itself_is_a_hit() {
        let mut probe = Fake::default();
        assert_eq!(check(&mut probe, &1), Ok((10.0, 20.0)));
        assert_eq!(probe.parent_reads, 0);
    }

    #[test]
    fn a_descendant_of_the_target_is_a_hit() {
        let mut probe = Fake {
            hit: Some(Ok(Some(100))),
            parents: chain(100, 3),
            ..Fake::default()
        };
        assert_eq!(check(&mut probe, &103), Ok((10.0, 20.0)));
    }

    #[test]
    fn the_walk_reaches_exactly_max_ancestors() {
        let mut probe = Fake {
            hit: Some(Ok(Some(100))),
            parents: chain(100, 40),
            ..Fake::default()
        };
        let deepest = 100 + MAX_ANCESTORS as u32;
        assert!(hits_target(&mut probe, 100, &deepest).unwrap());
        let mut probe = Fake {
            parents: chain(100, 40),
            ..Fake::default()
        };
        assert!(!hits_target(&mut probe, 100, &(deepest + 1)).unwrap());
        assert_eq!(probe.parent_reads, MAX_ANCESTORS);
    }

    #[test]
    fn a_just_fronted_window_gets_the_settle_budget_and_no_more() {
        let budget = std::time::Duration::from_millis(200);
        // Covered for two reads, then the fronted target is on top.
        let mut probe = Fake {
            hits: [Ok(Some(9)), Ok(Some(9))].into_iter().collect(),
            ..Fake::default()
        };
        let mut slept = Vec::new();
        assert_eq!(
            check_settled(&mut probe, &1, budget, |step| slept.push(step)),
            Ok((10.0, 20.0))
        );
        assert_eq!(slept.len(), 2);
        // Covered for good: refused once the budget is spent.
        let mut probe = Fake {
            hit: Some(Ok(Some(9))),
            ..Fake::default()
        };
        let mut slept = std::time::Duration::ZERO;
        let refused = check_settled(&mut probe, &1, budget, |step| slept += step);
        assert_eq!(refused.unwrap_err().0, HitRefusal::HitMismatch);
        assert_eq!(slept, budget);
        // A failed read is not retried.
        let mut probe = Fake {
            hit: Some(Err("ElementFromPoint failed".into())),
            ..Fake::default()
        };
        let mut sleeps = 0;
        let refused = check_settled(&mut probe, &1, budget, |_| sleeps += 1);
        assert_eq!(refused.unwrap_err().0, HitRefusal::HitCheckUnavailable);
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn every_press_needs_its_own_passing_check() {
        let mut pressed = Vec::new();
        assert_eq!(
            press_each(
                3,
                |_| Ok(()),
                |i| {
                    pressed.push(i);
                    Ok(())
                }
            ),
            Presses::Sent
        );
        assert_eq!(pressed, [0, 1, 2]);

        // Covered before the first press: nothing is sent.
        let mut pressed = 0;
        let outcome = press_each(
            2,
            |_| Err((HitRefusal::HitMismatch, "covered".into())),
            |_| {
                pressed += 1;
                Ok(())
            },
        );
        assert_eq!(
            outcome,
            Presses::Refused(HitRefusal::HitMismatch, "covered".into())
        );
        assert_eq!(pressed, 0);

        // The first press opens something over the target: the second
        // press is checked, fails and is not sent.
        let mut probe = Fake::default();
        let covered = std::cell::Cell::new(false);
        let mut pressed = 0;
        let outcome = press_each(
            2,
            |_| {
                if covered.get() {
                    probe.hit = Some(Ok(Some(9)));
                }
                hit_at(&mut probe, &1, 10.0, 20.0)
            },
            |_| {
                pressed += 1;
                covered.set(true);
                Ok(())
            },
        );
        let Presses::Stopped { sent, refusal, .. } = outcome else {
            panic!("expected a stop after the first press: {outcome:?}");
        };
        assert_eq!((sent, refusal, pressed), (1, HitRefusal::HitMismatch, 1));

        let failed = press_each(
            2,
            |_| Ok(()),
            |i| {
                if i == 1 {
                    Err("SendInput".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            failed,
            Presses::Failed {
                sent: 1,
                error: "SendInput".into()
            }
        );

        let result = stopped(1, 2, HitRefusal::HitMismatch, "covered");
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["effect"], "partial");
        assert_eq!(structured["clicks_sent"], 1);
        assert_eq!(structured["code"], "hit_mismatch");
    }

    #[test]
    fn a_point_recheck_uses_the_same_walk() {
        let mut probe = Fake {
            hit: Some(Ok(Some(100))),
            parents: chain(100, 2),
            ..Fake::default()
        };
        assert_eq!(hit_at(&mut probe, &102, 3.0, 4.0), Ok(()));
        let (refusal, detail) = hit_at(&mut probe, &7, 3.0, 4.0).unwrap_err();
        assert_eq!(refusal, HitRefusal::HitMismatch);
        assert!(detail.contains("(3,4)"), "{detail}");
    }

    #[test]
    fn another_element_is_a_mismatch() {
        let mut probe = Fake {
            hit: Some(Ok(Some(7))),
            parents: chain(7, 2),
            ..Fake::default()
        };
        let (refusal, detail) = check(&mut probe, &1).unwrap_err();
        assert_eq!(refusal, HitRefusal::HitMismatch);
        assert!(detail.contains("another element"), "{detail}");
    }

    #[test]
    fn nothing_at_the_point_is_a_mismatch() {
        let mut probe = Fake {
            hit: Some(Ok(None)),
            ..Fake::default()
        };
        assert_eq!(
            check(&mut probe, &1).unwrap_err().0,
            HitRefusal::HitMismatch
        );
    }

    #[test]
    fn no_on_screen_centre_is_a_mismatch() {
        for centre in [Ok(None), Ok(Some((f64::NAN, 1.0)))] {
            let mut probe = Fake {
                centre: Some(centre),
                ..Fake::default()
            };
            assert_eq!(
                check(&mut probe, &1).unwrap_err().0,
                HitRefusal::HitMismatch
            );
        }
    }

    #[test]
    fn failed_reads_make_the_check_unavailable() {
        let cases = [
            Fake {
                centre: Some(Err("AXPosition failed".into())),
                ..Fake::default()
            },
            Fake {
                hit: Some(Err("ElementFromPoint failed".into())),
                ..Fake::default()
            },
            Fake {
                hit: Some(Ok(Some(5))),
                parents: chain(5, 3),
                parent_error_at: Some(6),
                ..Fake::default()
            },
            Fake {
                same_error: true,
                ..Fake::default()
            },
        ];
        for mut probe in cases {
            assert_eq!(
                check(&mut probe, &1).unwrap_err().0,
                HitRefusal::HitCheckUnavailable
            );
        }
    }

    #[test]
    fn refusals_carry_status_code_and_say_nothing_was_sent() {
        for (kind, code) in [
            (HitRefusal::HitMismatch, "hit_mismatch"),
            (HitRefusal::HitCheckUnavailable, "hit_check_unavailable"),
            (HitRefusal::ForegroundUnavailable, "foreground_unavailable"),
        ] {
            let result = refusal(kind, "detail");
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.as_ref().unwrap();
            assert_eq!(structured["status"], "refused");
            assert_eq!(structured["code"], code);
            assert_eq!(structured["refusal"]["code"], code);
            let message = structured["refusal"]["message"].as_str().unwrap();
            assert!(message.contains("Nothing was sent"), "{message}");
        }
        let linux = unsupported("X11");
        let structured = linux.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "hit_check_unavailable");
        assert!(structured["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("X11 backend has no hit test"));
    }

    fn code_of(result: ToolResult) -> String {
        result.structured_content.unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn verify_hit_off_or_absent_changes_nothing() {
        assert_eq!(requested(&json!({ "x": 1, "y": 2 })).ok(), Some(false));
        assert_eq!(
            requested(&json!({ "x": 1, "y": 2, "verify_hit": false })).ok(),
            Some(false)
        );
        assert_eq!(
            requested(&json!({ "element_token": "s00000001:3", "verify_hit": null })).ok(),
            Some(false)
        );
    }

    #[test]
    fn verify_hit_accepts_the_plain_element_click() {
        for args in [
            json!({ "element_token": "s00000001:3", "verify_hit": true }),
            json!({
                "element_token": "s00000001:3", "verify_hit": true, "action": "press",
                "button": "left", "modifier": [], "count": 2,
                "delivery_mode": "foreground"
            }),
        ] {
            assert_eq!(requested(&args).ok(), Some(true), "{args}");
        }
    }

    #[test]
    fn verify_hit_refuses_every_other_combination() {
        let token = "s00000001:3";
        for args in [
            json!({ "element_token": token, "verify_hit": "yes" }),
            json!({ "pid": 1, "x": 1, "y": 2, "verify_hit": true }),
            json!({ "element_token": token, "x": 1, "y": 2, "verify_hit": true }),
            json!({ "element_token": token, "x": 1, "verify_hit": true }),
            json!({ "element_token": token, "action": "show_menu", "verify_hit": true }),
            json!({ "element_token": token, "action": "expand", "verify_hit": true }),
            json!({ "element_token": token, "button": "right", "verify_hit": true }),
            json!({ "element_token": token, "button": "middle", "verify_hit": true }),
            json!({ "element_token": token, "modifier": ["cmd"], "verify_hit": true }),
            json!({ "element_token": token, "count": 0, "verify_hit": true }),
            json!({ "element_token": token, "delivery_mode": "background", "verify_hit": true }),
        ] {
            let refused = requested(&args).expect_err(&args.to_string());
            assert_eq!(refused.is_error, Some(true));
            assert_eq!(code_of(refused), "invalid_arguments", "{args}");
        }
    }
}
