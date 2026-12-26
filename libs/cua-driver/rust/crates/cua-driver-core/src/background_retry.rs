// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded retry around the exact-target background-input decision.
//!
//! [`decide_background_input`] judges one snapshot of facts. Several refusals
//! come from facts that are momentarily missing rather than from a real
//! prohibition: an application whose main thread is busy answers no
//! accessibility request, an `AXMinimized`/`AXHidden` read can time out under
//! load, and element ancestry can fail to resolve while a window rebuilds. The
//! agent cannot do anything useful with those refusals except try again, so
//! the policy tries again itself, within a small budget, and refuses only when
//! the budget is spent. A refusal after waiting says how long it waited.
//!
//! The retry is pure policy. Facts come from a [`FactSource`], which also owns
//! the clock, so the whole loop is testable without a platform or real time.
//!
//! Used by: the macOS adapter (`platform-macos`), the only platform that
//! gathers [`BackgroundTargetFacts`]. Windows and Linux decide delivery with
//! their own policies and do not call this module.

use crate::background_input::{
    refusal_codes, BackgroundInputDecision, BackgroundRefusal, BackgroundTargetFacts,
    ElementAncestry,
};
use std::time::Duration;

/// Where fresh facts and elapsed time come from.
pub trait FactSource {
    /// Gather one fresh snapshot of the target's facts.
    fn gather(&mut self) -> BackgroundTargetFacts;
    /// Time since the first gather. Includes time spent inside `gather`.
    fn elapsed(&mut self) -> Duration;
    /// Wait before the next gather.
    fn pause(&mut self, duration: Duration);
}

/// How long and how often to look again before refusing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Extra gathers for a fact that read as unknown or unproven.
    pub unproven_regathers: u32,
    /// Pause between those gathers (3 x 100 ms is about 300 ms).
    pub unproven_pause: Duration,
    /// Longest total wait for unproven/unknown facts before refusing. Prevents
    /// slow WindowServer or accessibility reads under load from stretching
    /// `unproven_regathers` past a bounded wall-clock ceiling.
    pub unproven_budget: Duration,
    /// Longest total wait for an application that answers no accessibility
    /// request. Probing a blocked application costs one messaging timeout, so
    /// the last probe may end a little after this.
    pub unresponsive_budget: Duration,
    /// Pause between probes of an unresponsive application.
    pub unresponsive_pause: Duration,
}

impl RetryPolicy {
    pub const DEFAULT: RetryPolicy = RetryPolicy {
        unproven_regathers: 3,
        unproven_pause: Duration::from_millis(100),
        unproven_budget: Duration::from_millis(5_000),
        unresponsive_budget: Duration::from_millis(5_000),
        unresponsive_pause: Duration::from_millis(250),
    };
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What the retry did, for diagnostics and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryReport {
    /// Gathers performed, including the first.
    pub gathers: u32,
    /// Total time from the first gather to the final decision.
    pub waited: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transient {
    Unresponsive,
    Unproven,
}

/// Whether `refusal` was decided from facts that may simply be late.
fn transient_cause(
    facts: &BackgroundTargetFacts,
    refusal: &BackgroundRefusal,
) -> Option<Transient> {
    match refusal.code {
        refusal_codes::APP_UNRESPONSIVE if facts.app_unresponsive => Some(Transient::Unresponsive),
        refusal_codes::MINIMIZED_OR_HIDDEN
            if facts.target_minimized.is_none() || facts.app_hidden.is_none() =>
        {
            Some(Transient::Unproven)
        }
        refusal_codes::ELEMENT_OUTSIDE_TARGET_WINDOW
            if facts.element == ElementAncestry::Unproven =>
        {
            Some(Transient::Unproven)
        }
        refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED => Some(Transient::Unproven),
        _ => None,
    }
}

/// Decide with `decide` over facts from `source`, gathering again while the
/// refusal is transient and the budget in `policy` lasts. Returns the final
/// facts and decision. An `Execute` result is returned as soon as it appears;
/// a refusal that waited carries the wait in its reason.
pub fn decide_with_retry<S: FactSource>(
    source: &mut S,
    policy: RetryPolicy,
    decide: impl Fn(&BackgroundTargetFacts) -> BackgroundInputDecision,
) -> (BackgroundTargetFacts, BackgroundInputDecision, RetryReport) {
    let mut gathers = 0u32;
    let mut regathers = 0u32;
    let mut unresponsive_seen = false;
    loop {
        let facts = source.gather();
        gathers += 1;
        let decision = decide(&facts);
        let BackgroundInputDecision::Refuse(mut refusal) = decision else {
            let waited = source.elapsed();
            return (facts, decision, RetryReport { gathers, waited });
        };
        let elapsed = source.elapsed();
        match transient_cause(&facts, &refusal) {
            Some(Transient::Unresponsive) => {
                unresponsive_seen = true;
                if elapsed.saturating_add(policy.unresponsive_pause) < policy.unresponsive_budget {
                    source.pause(policy.unresponsive_pause);
                    continue;
                }
            }
            Some(Transient::Unproven)
                if regathers < policy.unproven_regathers
                    && elapsed.saturating_add(policy.unproven_pause) < policy.unproven_budget =>
            {
                regathers += 1;
                source.pause(policy.unproven_pause);
                continue;
            }
            _ => {}
        }
        if gathers > 1 {
            refusal.reason.push_str(&if unresponsive_seen {
                format!(
                    ". Cua Driver waited {:.1} s ({gathers} checks) for the app to answer \
                     before refusing",
                    elapsed.as_secs_f64()
                )
            } else {
                format!(
                    ". Cua Driver re-checked {} time(s) over {} ms before refusing",
                    gathers - 1,
                    elapsed.as_millis()
                )
            });
        }
        return (
            facts,
            BackgroundInputDecision::Refuse(refusal),
            RetryReport {
                gathers,
                waited: elapsed,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::background_input::{
        decide_background_input, BackgroundAction, ExactWindowTarget, WindowServerOwnership,
    };

    const TARGET: ExactWindowTarget = ExactWindowTarget {
        pid: 42,
        window_id: 700,
    };

    fn good() -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        }
    }

    fn frozen() -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            app_unresponsive: true,
            ax_window_present: false,
            target_minimized: None,
            app_hidden: None,
            ..good()
        }
    }

    /// Scripted source on a virtual clock: each gather costs `gather_cost`,
    /// returns the next scripted facts (the last one repeats).
    struct Script {
        facts: Vec<BackgroundTargetFacts>,
        next: usize,
        now: Duration,
        gather_cost: Duration,
    }

    impl Script {
        fn new(facts: Vec<BackgroundTargetFacts>, gather_cost_ms: u64) -> Self {
            Script {
                facts,
                next: 0,
                now: Duration::ZERO,
                gather_cost: Duration::from_millis(gather_cost_ms),
            }
        }
    }

    impl FactSource for Script {
        fn gather(&mut self) -> BackgroundTargetFacts {
            let facts = self.facts[self.next.min(self.facts.len() - 1)].clone();
            self.next += 1;
            self.now += self.gather_cost;
            facts
        }
        fn elapsed(&mut self) -> Duration {
            self.now
        }
        fn pause(&mut self, duration: Duration) {
            self.now += duration;
        }
    }

    fn run(
        script: &mut Script,
        action: BackgroundAction,
    ) -> (BackgroundInputDecision, RetryReport) {
        let (_, decision, report) = decide_with_retry(script, RetryPolicy::DEFAULT, |facts| {
            decide_background_input(TARGET, facts, action)
        });
        (decision, report)
    }

    fn code(decision: &BackgroundInputDecision) -> &'static str {
        match decision {
            BackgroundInputDecision::Refuse(refusal) => refusal.code,
            BackgroundInputDecision::Execute { .. } => "execute",
        }
    }

    #[test]
    fn readable_facts_run_with_one_gather_and_no_wait() {
        let mut script = Script::new(vec![good()], 5);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert!(decision.is_execute());
        assert_eq!(report.gathers, 1);
        assert_eq!(report.waited, Duration::from_millis(5));
    }

    #[test]
    fn unreadable_minimized_fact_is_read_again_and_runs() {
        let unreadable = BackgroundTargetFacts {
            target_minimized: None,
            ..good()
        };
        let mut script = Script::new(vec![unreadable.clone(), unreadable, good()], 5);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert!(decision.is_execute());
        assert_eq!(report.gathers, 3);
    }

    #[test]
    fn unprovable_visibility_still_refuses_after_three_regathers_over_about_300ms() {
        let unreadable = BackgroundTargetFacts {
            app_hidden: None,
            ..good()
        };
        let mut script = Script::new(vec![unreadable], 0);
        let (decision, report) = run(&mut script, BackgroundAction::GenericKey);
        assert_eq!(code(&decision), refusal_codes::MINIMIZED_OR_HIDDEN);
        assert_eq!(report.gathers, 4);
        assert_eq!(report.waited, Duration::from_millis(300));
        let BackgroundInputDecision::Refuse(refusal) = decision else {
            unreachable!()
        };
        assert!(refusal.reason.contains("re-checked 3 time(s) over 300 ms"));
    }

    #[test]
    fn unproven_element_ancestry_is_read_again() {
        let unproven = BackgroundTargetFacts {
            element: ElementAncestry::Unproven,
            ..good()
        };
        let proven = BackgroundTargetFacts {
            element: ElementAncestry::ProvenDescendant,
            ..good()
        };
        let mut script = Script::new(vec![unproven, proven], 5);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert!(decision.is_execute());
        assert_eq!(report.gathers, 2);
    }

    #[test]
    fn a_window_that_is_truly_off_space_refuses_after_the_short_budget() {
        let off = BackgroundTargetFacts {
            ax_window_present: false,
            ..good()
        };
        let mut script = Script::new(vec![off], 0);
        let (decision, report) = run(&mut script, BackgroundAction::AxSemantic);
        assert_eq!(code(&decision), refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED);
        assert_eq!(report.gathers, 4);
    }

    #[test]
    fn proven_disqualifying_facts_are_never_retried() {
        for facts in [
            BackgroundTargetFacts {
                target_minimized: Some(true),
                ..good()
            },
            BackgroundTargetFacts {
                window_server: WindowServerOwnership::NotFound,
                ..good()
            },
            BackgroundTargetFacts {
                element: ElementAncestry::OutsideTargetWindow,
                ..good()
            },
            BackgroundTargetFacts {
                competing_keyboard_destinations: 1,
                ..good()
            },
            BackgroundTargetFacts {
                screen_locked: true,
                ..good()
            },
        ] {
            let mut script = Script::new(vec![facts], 5);
            let (decision, report) = run(&mut script, BackgroundAction::GenericKey);
            assert!(!decision.is_execute());
            assert_eq!(report.gathers, 1, "{}", code(&decision));
        }
    }

    #[test]
    fn unresponsive_app_that_recovers_inside_the_budget_runs() {
        // Each probe of a blocked app costs the 2 s messaging timeout.
        let mut script = Script::new(vec![frozen(), frozen(), good()], 2_000);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert!(decision.is_execute());
        assert_eq!(report.gathers, 3);
    }

    #[test]
    fn unresponsive_app_refuses_after_the_budget_and_says_how_long_it_waited() {
        let mut script = Script::new(vec![frozen()], 2_000);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert_eq!(code(&decision), refusal_codes::APP_UNRESPONSIVE);
        assert!(report.waited >= RetryPolicy::DEFAULT.unresponsive_budget);
        let BackgroundInputDecision::Refuse(refusal) = decision else {
            unreachable!()
        };
        assert!(
            refusal.reason.contains("waited 6.5 s"),
            "reason: {}",
            refusal.reason
        );
        assert!(refusal.reason.contains("for the app to answer"));
    }

    #[test]
    fn every_pointer_and_key_route_waits_out_a_short_freeze() {
        for action in [
            BackgroundAction::AxSemantic,
            BackgroundAction::WindowPointer,
            BackgroundAction::InsertText,
            BackgroundAction::GenericKey,
            BackgroundAction::ExactWindowKeys,
        ] {
            let mut script = Script::new(vec![frozen(), good()], 2_000);
            let (decision, _) = run(&mut script, action);
            assert!(decision.is_execute(), "{action:?}");
        }
    }

    #[test]
    fn unproven_regathers_stop_when_elapsed_reaches_budget() {
        let unreadable = BackgroundTargetFacts {
            app_hidden: None,
            ..good()
        };
        // Gather 1 ends at 3_000 ms (< 5_000 ms), pauses 100 ms, gather 2 ends
        // at 6_100 ms (>= 5_000 ms) and stops instead of running all 4 gathers.
        let mut script = Script::new(vec![unreadable.clone()], 3_000);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert_eq!(code(&decision), refusal_codes::MINIMIZED_OR_HIDDEN);
        assert_eq!(report.gathers, 2);
        assert_eq!(report.waited, Duration::from_millis(6_100));

        // A single gather that already exhausts the budget stops immediately.
        let mut exhausted = Script::new(vec![unreadable], 5_000);
        let (decision, report) = run(&mut exhausted, BackgroundAction::WindowPointer);
        assert_eq!(code(&decision), refusal_codes::MINIMIZED_OR_HIDDEN);
        assert_eq!(report.gathers, 1);
        assert_eq!(report.waited, Duration::from_millis(5_000));
    }

    #[test]
    fn retry_stops_without_pausing_when_elapsed_plus_pause_reaches_budget() {
        // Unresponsive: 4_900 + 250 >= 5_000 and exact boundary 4_750 + 250 == 5_000.
        for cost_ms in [4_750, 4_900] {
            let mut script = Script::new(vec![frozen(), good()], cost_ms);
            let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
            assert_eq!(code(&decision), refusal_codes::APP_UNRESPONSIVE);
            assert_eq!(report.gathers, 1);
            assert_eq!(report.waited, Duration::from_millis(cost_ms));
            assert_eq!(script.now, Duration::from_millis(cost_ms));
        }
        // Unresponsive just below boundary: 4_749 + 250 < 5_000 still retries once.
        let mut script = Script::new(vec![frozen(), good()], 4_749);
        let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
        assert!(decision.is_execute());
        assert_eq!(report.gathers, 2);

        // Unproven: 4_900 + 100 == 5_000 and 4_950 + 100 > 5_000 stop without pausing.
        let unreadable = BackgroundTargetFacts {
            app_hidden: None,
            ..good()
        };
        for cost_ms in [4_900, 4_950] {
            let mut script = Script::new(vec![unreadable.clone(), good()], cost_ms);
            let (decision, report) = run(&mut script, BackgroundAction::WindowPointer);
            assert_eq!(code(&decision), refusal_codes::MINIMIZED_OR_HIDDEN);
            assert_eq!(report.gathers, 1);
            assert_eq!(report.waited, Duration::from_millis(cost_ms));
            assert_eq!(script.now, Duration::from_millis(cost_ms));
        }
    }

    #[test]
    fn app_unresponsive_refusal_without_unresponsive_fact_does_not_retry() {
        let mut script = Script::new(vec![good(), good()], 100);
        let (_, decision, report) = decide_with_retry(&mut script, RetryPolicy::DEFAULT, |_| {
            BackgroundInputDecision::Refuse(BackgroundRefusal {
                code: refusal_codes::APP_UNRESPONSIVE,
                reason: "cooperative deadline timeout".into(),
                advice: None,
            })
        });
        assert_eq!(code(&decision), refusal_codes::APP_UNRESPONSIVE);
        assert_eq!(report.gathers, 1);
        assert_eq!(script.now, Duration::from_millis(100));
    }
}
