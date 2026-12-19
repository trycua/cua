// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The operator controls the window observation deadline. A result can
//! contain only effects verified before it was sealed. The next authorized
//! action can mention a later structural event without crediting either
//! input. See cua-driver/models/desktop_state.tla.

use crate::desktop_state::{desktop, DesktopState, Dispatch, Event};
use crate::post_action_wait::{self, PostActionWait};
use crate::step_pacing::{self, StepPacing, BATCH_PACING_ENV};
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Nested executors retain a continuous observer regardless of step index.
pub async fn with_observer<F: Future>(future: F) -> F::Output {
    let mut dispatch = Dispatch::current();
    dispatch.observer = true;
    dispatch.scope(future).await
}

impl Dispatch {
    pub(crate) fn pacing(&self, env: Option<&str>) -> StepPacing {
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
    fn wait_for(&self, tool: &str, requested: PostActionWait, env: Option<&str>) -> PostActionWait {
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
    pub fn plan(&self, bounds: WindowObservationBounds, direct: Duration) -> ObservationPlan {
        self.resolve(
            bounds,
            direct,
            std::env::var(BATCH_PACING_ENV).ok().as_deref(),
        )
    }

    fn resolve(
        &self,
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

/// One cursor per registry. Exclusively caller- and process-scoped.
/// No detached readers, captured window titles or lease references.
#[derive(Default)]
pub(crate) struct ActionCursor(Mutex<Option<Previous>>);

struct Previous {
    owner: Option<String>,
    pid: u32,
    epoch: u64,
    until: Instant,
}

impl ActionCursor {
    pub(crate) async fn observe(
        &self,
        owner: Option<&str>,
        pid: Option<u64>,
        action: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        let timeout = WindowObservationBounds::from_env(
            Duration::from_millis(if cfg!(target_os = "macos") { 1000 } else { 800 }),
            MIN_WINDOW_CHANGE_POLL,
        )
        .timeout;
        self.record(desktop(), owner, pid, timeout, action).await
    }

    async fn record(
        &self,
        state: &DesktopState,
        owner: Option<&str>,
        pid: Option<u64>,
        timeout: Duration,
        action: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        let pid = pid.and_then(|p| u32::try_from(p).ok()).unwrap_or_default();
        let take = || self.0.lock().unwrap_or_else(|p| p.into_inner());
        let earlier = take()
            .take()
            .filter(|p| {
                p.pid == pid
                    && p.owner.as_deref() == owner
                    && Instant::now() <= p.until + Duration::from_secs(10)
            })
            .and_then(|p| state.change_since(p.epoch, p.until, pid));
        let mut dispatch = Dispatch::current();
        dispatch.previous_open = match earlier {
            Some(Event::Open(w) | Event::Modal(w)) if w.id != 0 => Some(w),
            _ => None,
        };
        let mut result = dispatch.scope(action).await;
        if result.is_error != Some(true) && pid != 0 && !timeout.is_zero() {
            *take() = Some(Previous {
                owner: owner.map(str::to_owned),
                pid,
                epoch: state.snapshot().epoch,
                until: Instant::now() + timeout,
            });
            if result
                .structured_content
                .as_ref()
                .is_some_and(|s| s.get("earlier_new_windows").is_some())
            {
                return result;
            }
            if let (Some(event), Some(crate::protocol::Content::Text { text, .. })) =
                (earlier, result.content.first_mut())
            {
                let (what, w) = match event {
                    Event::Open(w) => ("opened", w),
                    Event::Close(w) => ("closed", w),
                    Event::Modal(w) => ("opened a dialog", w),
                    Event::Menu(w, _) => ("opened a menu", w),
                    _ => return result,
                };
                let end = text.find('\n').unwrap_or(text.len());
                text.insert_str(
                    end,
                    &format!(
                        " Window change after the previous action: window {} {what}.",
                        w.id
                    ),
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
        let mut context = Dispatch::default();
        context.observer = true;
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
                        let mut context = Dispatch::default();
                        context.step = step;
                        context.observer = observer;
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
                        let mut explicit = context;
                        explicit.wait = PostActionWait::None;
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
        let state = DesktopState::default();
        let reports = ActionCursor::default();
        let window = crate::desktop_state::Window { id: 9, pid: 7 };
        let second = Duration::from_secs(1);
        for (owner, pid, expected) in [
            ("caller", Some(7), true),
            ("other", Some(7), false),
            ("caller", Some(8), false),
            ("caller", None, false),
        ] {
            reports
                .record(&state, Some("caller"), Some(7), second, async {
                    ToolResult::text("sent")
                })
                .await;
            state.publish(Event::Paint(9));
            state.publish(Event::Open(window));
            let result = reports
                .record(&state, Some(owner), pid, second, async {
                    ToolResult::text("sent\nmore")
                        .with_structured(serde_json::json!({"effect":"unverifiable"}))
                })
                .await;
            assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
            let Content::Text { text, .. } = &result.content[0] else {
                panic!("missing receipt")
            };
            assert_eq!(text.lines().next().unwrap().contains("window 9"), expected);
            let next = reports
                .record(&state, Some(owner), pid, second, async {
                    ToolResult::text("next")
                })
                .await;
            assert!(matches!(&next.content[0], Content::Text {text, ..} if text == "next"));
        }
        for (pid, timeout) in [(None, second), (Some(7), Duration::ZERO)] {
            reports
                .record(&state, Some("caller"), pid, timeout, async {
                    ToolResult::text("sent")
                })
                .await;
            state.publish(Event::Open(window));
            let next = reports
                .record(&state, Some("caller"), pid, second, async {
                    ToolResult::text("next")
                })
                .await;
            assert!(matches!(&next.content[0], Content::Text {text, ..} if text == "next"));
        }
    }
}
