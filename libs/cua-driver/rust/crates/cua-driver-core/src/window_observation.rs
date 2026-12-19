// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Post-action observation policy (see cua-driver/models/observation.tla).
//!
//! The host limits the entire watch. The action waits only for the report
//! portion. Neither deadline replaces target, delivery or focus checks.
//! A continuous observer belongs to the caller, independently of where an
//! individual SDK call sits in a batch.
//!
//! After an input action, the macOS adapter and the Linux X11 foreground
//! transaction poll the window set for a short time to report a menu, dialog,
//! or new window the action opened. That poll is the dominant latency of a
//! background action that opens nothing. An embedding host that already
//! observes its target continuously can bound it at trusted launch through the
//! daemon environment:
//!
//! - [`WINDOW_CHANGE_TIMEOUT_ENV`] (`CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS`):
//!   the observation deadline in milliseconds. `0` skips the observation.
//! - [`WINDOW_CHANGE_POLL_ENV`] (`CUA_DRIVER_WINDOW_CHANGE_POLL_MS`): the
//!   interval between window-set reads in milliseconds.
//!
//! Unset, empty, or unparsable values keep each adapter's default. The
//! bounds are read from the daemon process environment only; no tool
//! argument can change them. See `Skills/cua-driver/EMBEDDING.md` for what a
//! shorter or zero bound costs on each platform.

use crate::post_action_wait::{self, PostActionWait};
use crate::step_pacing::{self, StepPacing, BATCH_PACING_ENV};
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// The nested dispatch context. Capture it before spawning work. No part
/// of the observer or batch marker comes from a tool argument.
#[derive(Clone, Copy, Debug, Default)]
pub struct ObservationContext {
    pub(crate) step: Option<StepPacing>,
    pub(crate) wait: PostActionWait,
    observer: bool,
}

tokio::task_local! {
    static CURRENT: ObservationContext;
}

/// Run an action while the caller is watching and rechecking its target.
/// A nested single-step executor changes only the step position.
pub async fn with_observer<F: Future>(future: F) -> F::Output {
    ObservationContext {
        observer: true,
        ..ObservationContext::current()
    }
    .scope(future)
    .await
}

impl ObservationContext {
    pub fn current() -> Self {
        CURRENT.try_with(|context| *context).unwrap_or_default()
    }

    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        CURRENT.scope(self, future).await
    }

    pub(crate) fn pacing(self, env: Option<&str>) -> StepPacing {
        let role = if self.observer {
            StepPacing::Batched
        } else {
            self.step.unwrap_or_default()
        };
        step_pacing::resolve(role, env)
    }

    /// Parse the existing per-call option only on platforms and tools
    /// that advertise it. An observer never changes the wire arguments.
    pub(crate) fn action_wait(
        self,
        tool: &str,
        args: &serde_json::Value,
    ) -> Result<PostActionWait, (String, serde_json::Value)> {
        if !post_action_wait::accepts(tool) {
            return Ok(PostActionWait::Default);
        }
        let requested = post_action_wait::from_args(tool, args)?;
        Ok(self.wait_for(
            tool,
            requested,
            std::env::var(BATCH_PACING_ENV).ok().as_deref(),
        ))
    }

    /// Only tools with a detachable report can return immediately. In
    /// particular, X11 must still collect synchronous delivery evidence.
    fn wait_for(self, tool: &str, requested: PostActionWait, env: Option<&str>) -> PostActionWait {
        if self.observer
            && self.pacing(env) == StepPacing::Batched
            && post_action_wait::accepts(tool)
        {
            PostActionWait::None
        } else {
            requested
        }
    }

    /// Resolve the synchronous budget before leaving the dispatch task.
    /// X11 uses the entire host deadline for a direct call. macOS has a
    /// separate direct report cap and supports an explicit detached wait.
    pub fn plan(self, bounds: WindowObservationBounds, direct: Duration) -> ObservationPlan {
        self.resolve(
            bounds,
            direct,
            std::env::var(BATCH_PACING_ENV).ok().as_deref(),
        )
    }

    fn resolve(
        self,
        bounds: WindowObservationBounds,
        direct: Duration,
        env: Option<&str>,
    ) -> ObservationPlan {
        let report = match self.wait {
            PostActionWait::None => Duration::ZERO,
            PostActionWait::Default => self.pacing(env).report_window(direct),
        };
        ObservationPlan {
            bounds,
            report: report.min(bounds.timeout),
        }
    }
}

/// Immutable budgets for a native worker. A quiet observation can continue
/// for the remainder of `bounds.timeout` after `report` elapses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservationPlan {
    pub bounds: WindowObservationBounds,
    pub report: Duration,
}

/// One handoff slot per runtime. A detached reader has only a weak
/// reference. The next action supersedes it before sending input, and
/// another caller or target cannot receive its report.
#[derive(Default)]
pub(crate) struct LateReports(Mutex<Option<Pending>>);

struct Pending {
    owner: Option<String>,
    pid: Option<u64>,
    change: Arc<OnceLock<(Instant, String)>>,
}

#[derive(Clone, Default)]
pub struct LateReporter(Weak<OnceLock<(Instant, String)>>);

tokio::task_local! {
    static REPORTER: LateReporter;
}

impl LateReporter {
    /// Capture before transferring an action to a blocking worker.
    pub fn current() -> Self {
        REPORTER.try_with(Clone::clone).unwrap_or_default()
    }

    pub fn active(&self) -> bool {
        self.0.strong_count() != 0
    }

    /// Informational only. The action's delivery evidence is already sealed.
    pub fn record(&self, change: String) {
        if let Some(slot) = self.0.upgrade() {
            let _ = slot.set((Instant::now(), change));
        }
    }
}

impl LateReports {
    pub(crate) async fn observe(
        &self,
        owner: Option<&str>,
        pid: Option<u64>,
        action: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        let pending = Pending {
            owner: owner.map(str::to_owned),
            pid,
            change: Arc::default(),
        };
        let reporter = LateReporter(Arc::downgrade(&pending.change));
        let earlier = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(pending)
            .filter(|previous| {
                previous.owner.as_deref() == owner && previous.pid.is_some() && previous.pid == pid
            })
            .and_then(|previous| previous.change.get().cloned())
            .filter(|(at, _)| at.elapsed() <= Duration::from_secs(10));
        let mut result = REPORTER.scope(reporter, action).await;
        if let Some((_, change)) = earlier.filter(|_| result.is_error != Some(true)) {
            // Include the note in the first line used by run_steps, without
            // making it part of the current action's machine evidence.
            if let Some(crate::protocol::Content::Text { text, .. }) = result.content.first_mut() {
                let end = text.find('\n').unwrap_or(text.len());
                text.insert_str(
                    end,
                    &format!(" Window change after the previous action: {change}."),
                );
            }
        }
        result
    }
}

/// Post-action observation deadline, in milliseconds.
pub const WINDOW_CHANGE_TIMEOUT_ENV: &str = "CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS";

/// Interval between window-set reads during the observation, in milliseconds.
pub const WINDOW_CHANGE_POLL_ENV: &str = "CUA_DRIVER_WINDOW_CHANGE_POLL_MS";

/// Largest accepted deadline. Larger values are clamped so a typo cannot make
/// every action wait for minutes.
pub const MAX_WINDOW_CHANGE_TIMEOUT: Duration = Duration::from_millis(10_000);

/// Smallest accepted poll interval. Smaller values (including `0`) are raised
/// so the observation never spins.
pub const MIN_WINDOW_CHANGE_POLL: Duration = Duration::from_millis(5);

/// Largest accepted poll interval.
pub const MAX_WINDOW_CHANGE_POLL: Duration = Duration::from_millis(1_000);

/// Resolved observation bounds for one action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowObservationBounds {
    /// Deadline for the observation. Zero means "do not observe".
    pub timeout: Duration,
    /// Interval between reads. At least [`MIN_WINDOW_CHANGE_POLL`], and never
    /// longer than a non-zero `timeout` that is itself above that minimum, so
    /// the observation cannot overshoot a short deadline by a whole poll.
    pub poll: Duration,
}

impl WindowObservationBounds {
    /// True when the host asked to skip the observation entirely.
    pub fn skips_observation(&self) -> bool {
        self.timeout.is_zero()
    }

    /// Resolve bounds from raw environment values. Pure, so it can be tested
    /// without touching the process environment.
    pub fn from_raw(
        timeout_raw: Option<&str>,
        poll_raw: Option<&str>,
        default_timeout: Duration,
        default_poll: Duration,
    ) -> Self {
        let timeout = parse_millis(timeout_raw)
            .unwrap_or(default_timeout)
            .min(MAX_WINDOW_CHANGE_TIMEOUT);
        let poll = parse_millis(poll_raw)
            .unwrap_or(default_poll)
            .min(timeout.max(MIN_WINDOW_CHANGE_POLL))
            .clamp(MIN_WINDOW_CHANGE_POLL, MAX_WINDOW_CHANGE_POLL);
        Self { timeout, poll }
    }

    /// Resolve bounds from the daemon environment, falling back to the
    /// adapter's own defaults for anything unset or unparsable.
    pub fn from_env(default_timeout: Duration, default_poll: Duration) -> Self {
        let timeout = std::env::var(WINDOW_CHANGE_TIMEOUT_ENV).ok();
        let poll = std::env::var(WINDOW_CHANGE_POLL_ENV).ok();
        Self::from_raw(
            timeout.as_deref(),
            poll.as_deref(),
            default_timeout,
            default_poll,
        )
    }
}

/// Parse a non-negative whole number of milliseconds. Anything else (empty,
/// negative, fractional, non-numeric, or overflowing `u64`) is `None`.
fn parse_millis(raw: Option<&str>) -> Option<Duration> {
    raw?.trim().parse::<u64>().ok().map(Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1000);
    const DEFAULT_POLL: Duration = Duration::from_millis(50);

    fn bounds(timeout: Option<&str>, poll: Option<&str>) -> WindowObservationBounds {
        WindowObservationBounds::from_raw(timeout, poll, DEFAULT_TIMEOUT, DEFAULT_POLL)
    }

    #[test]
    fn unset_keeps_adapter_defaults() {
        let b = bounds(None, None);
        assert_eq!(b.timeout, DEFAULT_TIMEOUT);
        assert_eq!(b.poll, DEFAULT_POLL);
        assert!(!b.skips_observation());
    }

    #[test]
    fn valid_values_are_honored() {
        let b = bounds(Some("200"), Some("20"));
        assert_eq!(b.timeout, Duration::from_millis(200));
        assert_eq!(b.poll, Duration::from_millis(20));
        let padded = bounds(Some(" 300 "), Some("\t25\n"));
        assert_eq!(padded.timeout, Duration::from_millis(300));
        assert_eq!(padded.poll, Duration::from_millis(25));
    }

    #[test]
    fn zero_timeout_skips_observation() {
        let b = bounds(Some("0"), None);
        assert_eq!(b.timeout, Duration::ZERO);
        assert!(b.skips_observation());
        // The poll interval stays non-zero even though it is unused.
        assert_eq!(b.poll, MIN_WINDOW_CHANGE_POLL);
    }

    #[test]
    fn invalid_values_fall_back_to_defaults() {
        for raw in [
            "",
            "  ",
            "abc",
            "-1",
            "1.5",
            "100ms",
            "18446744073709551616",
        ] {
            let b = bounds(Some(raw), Some(raw));
            assert_eq!(b.timeout, DEFAULT_TIMEOUT, "timeout for {raw:?}");
            assert_eq!(b.poll, DEFAULT_POLL, "poll for {raw:?}");
        }
    }

    #[test]
    fn too_large_values_are_clamped() {
        let b = bounds(Some("600000"), Some("5000"));
        assert_eq!(b.timeout, MAX_WINDOW_CHANGE_TIMEOUT);
        assert_eq!(b.poll, MAX_WINDOW_CHANGE_POLL);
        let max = bounds(Some(&u64::MAX.to_string()), None);
        assert_eq!(max.timeout, MAX_WINDOW_CHANGE_TIMEOUT);
    }

    #[test]
    fn zero_or_tiny_poll_is_raised_to_the_minimum() {
        assert_eq!(bounds(None, Some("0")).poll, MIN_WINDOW_CHANGE_POLL);
        assert_eq!(bounds(None, Some("1")).poll, MIN_WINDOW_CHANGE_POLL);
    }

    #[test]
    fn poll_never_exceeds_a_short_timeout() {
        let b = bounds(Some("30"), Some("200"));
        assert_eq!(b.timeout, Duration::from_millis(30));
        assert_eq!(b.poll, Duration::from_millis(30));
        // The adapter default poll is capped the same way.
        assert_eq!(bounds(Some("10"), None).poll, Duration::from_millis(10));
        // A timeout below the poll floor still polls at the floor.
        assert_eq!(bounds(Some("2"), None).poll, MIN_WINDOW_CHANGE_POLL);
    }

    #[test]
    fn only_live_actions_with_a_detachable_report_can_skip_the_wait() {
        let context = ObservationContext {
            observer: true,
            ..Default::default()
        };
        let expected = if cfg!(target_os = "macos") {
            PostActionWait::None
        } else {
            PostActionWait::Default
        };
        assert_eq!(
            context.wait_for("click", PostActionWait::Default, None),
            expected
        );
        assert_eq!(
            context.wait_for("click", PostActionWait::Default, Some(" FULL ")),
            PostActionWait::Default
        );
        for tool in ["expect", "move_cursor"] {
            assert_eq!(
                context.wait_for(tool, PostActionWait::Default, None),
                PostActionWait::Default
            );
        }
    }

    #[test]
    fn host_bounds_apply_to_the_whole_watch_and_cap_every_report() {
        for timeout in [0, 35, 600, 800, 2000] {
            let bounds = bounds(Some(&timeout.to_string()), None);
            for direct in [bounds.timeout, Duration::from_millis(300)] {
                for step in [None, Some(StepPacing::Single), Some(StepPacing::Batched)] {
                    for observer in [false, true] {
                        let context = ObservationContext {
                            step,
                            observer,
                            ..Default::default()
                        };
                        let normal = direct.min(bounds.timeout);
                        let short = observer || step == Some(StepPacing::Batched);
                        let plan = context.resolve(bounds, direct, None);
                        assert_eq!(plan.bounds, bounds);
                        assert_eq!(
                            plan.report,
                            if short {
                                normal.min(step_pacing::BATCH_REPORT_WINDOW)
                            } else {
                                normal
                            }
                        );
                        assert_eq!(
                            context.resolve(bounds, direct, Some(" Full ")).report,
                            normal
                        );
                        let explicit = ObservationContext {
                            wait: PostActionWait::None,
                            ..context
                        };
                        assert_eq!(
                            explicit.resolve(bounds, direct, Some("full")).report,
                            Duration::ZERO
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_late_change_is_scoped_read_once_and_never_delivery_evidence() {
        use crate::protocol::{Content, ToolResult};
        let reports = LateReports::default();
        for (owner, pid, expected) in [
            ("caller", 7, true),
            ("other", 7, false),
            ("caller", 8, false),
        ] {
            let mut tail = LateReporter::default();
            reports
                .observe(Some("caller"), Some(7), async {
                    tail = LateReporter::current();
                    ToolResult::text("sent")
                })
                .await;
            assert!(tail.active());
            tail.record("appeared: window 9".into());
            let result = reports
                .observe(Some(owner), Some(pid), async {
                    ToolResult::text("sent\nmore")
                        .with_structured(serde_json::json!({"effect":"unverifiable"}))
                })
                .await;
            assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
            let Content::Text { text, .. } = &result.content[0] else {
                panic!("missing receipt")
            };
            assert_eq!(text.lines().next().unwrap().contains("window 9"), expected);
            assert!(!tail.active());
            tail.record("stale".into());
            let next = reports
                .observe(Some(owner), Some(pid), async { ToolResult::text("next") })
                .await;
            assert!(matches!(&next.content[0], Content::Text {text, ..} if text == "next"));
        }
        // Unknown target PIDs must never cross-match (None == None).
        let mut unknown_tail = LateReporter::default();
        reports
            .observe(Some("caller"), None, async {
                unknown_tail = LateReporter::current();
                ToolResult::text("sent")
            })
            .await;
        unknown_tail.record("appeared: other app dialog".into());
        let unrelated = reports
            .observe(Some("caller"), None, async { ToolResult::text("sent") })
            .await;
        assert!(matches!(&unrelated.content[0], Content::Text { text, .. } if text == "sent"));
    }
}
