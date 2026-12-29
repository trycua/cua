// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The operator controls the window observation deadline. A result can
//! contain only effects verified before it was sealed. The next authorized
//! action can mention a later structural event without crediting either
//! input. See cua-driver-live/models/desktop_state.tla.

use crate::desktop_state::{desktop, DesktopMode, DesktopState, Dispatch, Event};
use crate::pacing::{self, StepPacing, BATCH_PACING_ENV};
use crate::post_action_wait::{self, PostActionWait};
use std::future::Future;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

/// macOS can compare the current windows without waiting for a future one.
/// The timeout bounds the independent suppression lease in every mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacReport {
    Disabled,
    Deferred,
    Sample,
    Wait(Duration),
}

/// What the adapter reported about windows during one action.
#[derive(Default)]
pub(crate) struct WindowReport {
    /// A pixel fallback can supersede a failed AX attempt in the same action.
    /// Only the final comparison determines which events are still unreported.
    end: Mutex<Option<(u64, Instant)>>,
    names_previous_open: AtomicBool,
}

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
        pacing::resolve(role, env)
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

    /// Foreground input has no implicit before/after inventory. Hosts can
    /// still request full reports or read the window afterwards.
    pub fn sample_windows(&self) -> bool {
        self.mode == DesktopMode::Background
            || pacing::full(std::env::var(BATCH_PACING_ENV).ok().as_deref())
    }

    pub fn macos_report(&self, timeout: Duration) -> MacReport {
        self.mac_report(timeout, std::env::var(BATCH_PACING_ENV).ok().as_deref())
    }

    fn mac_report(&self, timeout: Duration, env: Option<&str>) -> MacReport {
        if timeout.is_zero() || (self.mode == DesktopMode::Foreground && !pacing::full(env)) {
            MacReport::Disabled
        } else if self.wait == PostActionWait::None {
            MacReport::Deferred
        } else if pacing::full(env) {
            MacReport::Wait(timeout.min(Duration::from_millis(95)))
        } else if self.observer {
            MacReport::Deferred
        } else {
            MacReport::Sample
        }
    }

    /// A notification racing the final quiet read belongs to the detached
    /// watch, even if it arrives before the registry finishes the receipt.
    pub fn seal_window_report(&self, epoch: u64, until: Instant) -> Instant {
        let Some(report) = &self.window_report else {
            return until;
        };
        let mut end = report.end.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = end.map_or(until, |(_, prior)| until.min(prior));
        *end = Some((epoch, deadline));
        deadline
    }

    /// The adapter's own text names [`Self::previous_open`], so the receipt
    /// does not mention it again.
    pub fn name_previous_open(&self) {
        if let Some(report) = &self.window_report {
            report.names_previous_open.store(true, Ordering::Release);
        }
    }

    /// Resolve the synchronous report budget before leaving the dispatch
    /// task. A shorter report cannot shorten a native focus guard.
    pub fn report_budget(&self, timeout: Duration, direct: Duration) -> Duration {
        self.resolve(
            timeout,
            direct,
            std::env::var(BATCH_PACING_ENV).ok().as_deref(),
        )
    }

    fn resolve(&self, timeout: Duration, direct: Duration, env: Option<&str>) -> Duration {
        match self.wait {
            PostActionWait::None => Duration::ZERO,
            PostActionWait::Default => self.pacing(env).report_window(direct).min(timeout),
        }
    }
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
        if DesktopMode::foreground() {
            // A later isolated action cannot attribute a prior open across
            // a foreground handoff.
            self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
            return action.await;
        }
        let timeout = window_change_timeout();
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
        let report = (cfg!(any(target_os = "macos", test)) && pid != 0 && !timeout.is_zero())
            .then(|| Arc::new(WindowReport::default()));
        dispatch.window_report = report.clone();
        let mut result = dispatch.scope(action).await;
        if result.is_error != Some(true) && pid != 0 && !timeout.is_zero() {
            let (epoch, until) = report
                .as_ref()
                .and_then(|report| *report.end.lock().unwrap_or_else(|p| p.into_inner()))
                .unwrap_or_else(|| (state.snapshot().epoch, Instant::now() + timeout));
            *take() = Some(Previous {
                owner: owner.map(str::to_owned),
                pid,
                epoch,
                until,
            });
            if report.is_some_and(|report| report.names_previous_open.load(Ordering::Acquire)) {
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

/// Kept in the embedded environment allowlist for existing hosts. Native
/// notifications replaced timed reads, so this value has no effect.
pub const WINDOW_CHANGE_POLL_ENV: &str = "CUA_DRIVER_WINDOW_CHANGE_POLL_MS";

pub const DEFAULT_WINDOW_CHANGE_TIMEOUT: Duration =
    Duration::from_millis(if cfg!(target_os = "macos") { 1000 } else { 800 });
pub const MAX_WINDOW_CHANGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Host bound for late attribution and the synchronous report. Zero
/// disables both. It does not disable ownership or input safety checks.
pub fn window_change_timeout() -> Duration {
    timeout_from(std::env::var(WINDOW_CHANGE_TIMEOUT_ENV).ok().as_deref())
}

pub fn timeout_from(raw: Option<&str>) -> Duration {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_WINDOW_CHANGE_TIMEOUT)
        .min(MAX_WINDOW_CHANGE_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_keeps_adapter_defaults() {
        assert_eq!(timeout_from(None), DEFAULT_WINDOW_CHANGE_TIMEOUT);
    }

    #[test]
    fn valid_values_are_honored() {
        assert_eq!(timeout_from(Some("200")), Duration::from_millis(200));
        assert_eq!(timeout_from(Some(" 300\t")), Duration::from_millis(300));
    }

    #[test]
    fn zero_timeout_skips_observation() {
        assert_eq!(timeout_from(Some("0")), Duration::ZERO);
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
            assert_eq!(
                timeout_from(Some(raw)),
                DEFAULT_WINDOW_CHANGE_TIMEOUT,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn too_large_values_are_clamped() {
        assert_eq!(timeout_from(Some("600000")), MAX_WINDOW_CHANGE_TIMEOUT);
        assert_eq!(
            timeout_from(Some(&u64::MAX.to_string())),
            MAX_WINDOW_CHANGE_TIMEOUT
        );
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
        for tool in ["expect", "get_window_state"] {
            assert_eq!(
                context.wait_for(tool, PostActionWait::Default, None),
                PostActionWait::Default
            );
        }
    }

    #[test]
    fn host_bounds_apply_to_the_whole_watch_and_cap_every_report() {
        for timeout in [0, 35, 600, 800, 2000] {
            let timeout = timeout_from(Some(&timeout.to_string()));
            for direct in [timeout, Duration::from_millis(300)] {
                for step in [None, Some(StepPacing::Single), Some(StepPacing::Batched)] {
                    for observer in [false, true] {
                        let mut context = Dispatch::default();
                        context.step = step;
                        context.observer = observer;
                        let normal = direct.min(timeout);
                        let short = observer || step == Some(StepPacing::Batched);
                        let plan = context.resolve(timeout, direct, None);
                        assert_eq!(
                            plan,
                            if short {
                                normal.min(pacing::BATCH_REPORT_WINDOW)
                            } else {
                                normal
                            }
                        );
                        assert_eq!(context.resolve(timeout, direct, Some(" Full ")), normal);
                        let mut explicit = context;
                        explicit.wait = PostActionWait::None;
                        assert_eq!(
                            explicit.resolve(timeout, direct, Some("full")),
                            Duration::ZERO
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn macos_compares_once_unless_the_host_or_observer_chooses_otherwise() {
        use MacReport::*;
        for step in [None, Some(StepPacing::Single), Some(StepPacing::Batched)] {
            for observer in [false, true] {
                let mut d = Dispatch::default();
                d.step = step;
                d.observer = observer;
                let second = Duration::from_secs(1);
                assert_eq!(
                    d.mac_report(second, None),
                    if observer { Deferred } else { Sample }
                );
                assert_eq!(
                    d.mac_report(second, Some(" Full ")),
                    Wait(Duration::from_millis(95))
                );
                let short = Duration::from_millis(35);
                assert_eq!(d.mac_report(short, Some("full")), Wait(short));
                d.wait = PostActionWait::None;
                assert_eq!(d.mac_report(second, Some("full")), Deferred);
                assert_eq!(d.mac_report(Duration::ZERO, None), Disabled);
            }
        }
    }

    #[tokio::test]
    async fn an_open_racing_the_quiet_read_is_not_lost_or_given_a_new_deadline() {
        use crate::protocol::ToolResult;
        let state = DesktopState::default();
        let reports = ActionCursor::default();
        let window = crate::desktop_state::Window { id: 9, pid: 7 };
        let second = Duration::from_secs(1);
        for expired in [false, true] {
            reports
                .record(&state, None, Some(7), second, async {
                    let end = if expired {
                        Instant::now() - second
                    } else {
                        Instant::now() + second
                    };
                    Dispatch::current().seal_window_report(state.snapshot().epoch, end);
                    state.publish(Event::Modal(window));
                    ToolResult::text("sent")
                })
                .await;
            reports
                .record(&state, None, Some(7), second, async {
                    assert_eq!(
                        Dispatch::current().previous_open(),
                        (!expired).then_some(window)
                    );
                    ToolResult::text("next")
                })
                .await;
        }
    }

    #[tokio::test]
    async fn a_fallback_advances_the_last_reported_epoch_without_extending_the_watch() {
        use crate::protocol::ToolResult;
        let state = DesktopState::default();
        let reports = ActionCursor::default();
        let second = Duration::from_secs(1);
        let first = crate::desktop_state::Window { id: 1, pid: 7 };
        let later = crate::desktop_state::Window { id: 2, pid: 7 };
        for expired in [false, true] {
            reports
                .record(&state, None, Some(7), second, async {
                    let until = if expired {
                        Instant::now() - second
                    } else {
                        Instant::now() + second
                    };
                    let dispatch = Dispatch::current();
                    dispatch.seal_window_report(state.snapshot().epoch, until);
                    state.publish(Event::Open(first));
                    dispatch.seal_window_report(state.snapshot().epoch, Instant::now() + second);
                    state.publish(Event::Open(later));
                    ToolResult::text("fallback reported window 1")
                })
                .await;
            reports
                .record(&state, None, Some(7), second, async {
                    assert_eq!(
                        Dispatch::current().previous_open(),
                        (!expired).then_some(later)
                    );
                    ToolResult::text("next")
                })
                .await;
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
        // An adapter that names the window itself is not repeated.
        let sent = || async { ToolResult::text("sent") };
        reports.record(&state, None, Some(7), second, sent()).await;
        state.publish(Event::Open(window));
        let named = reports
            .record(&state, None, Some(7), second, async {
                Dispatch::current().name_previous_open();
                sent().await
            })
            .await;
        assert!(matches!(&named.content[0], Content::Text {text, ..} if text == "sent"));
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
