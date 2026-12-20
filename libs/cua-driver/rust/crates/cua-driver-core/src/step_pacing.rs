// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How an action is paced when it is one step of a batch.
//!
//! Cursor overlay motion is non-blocking across both direct and batched calls
//! (see [`glide_wait_limit`]): the cursor glides and retargets smoothly on its
//! render thread without ever stalling input execution.
//!
//! For the post-action window-change observation that reports a menu, dialog,
//! or new window an action opened, `run_steps` and `run_script` mark non-final
//! steps with [`StepPacing::Batched`] so platform adapters shorten that
//! observation window (see [`BATCH_REPORT_WINDOW`]). The window watch keeps
//! running detached. Without a continuous observer, direct calls and the
//! last step of a known batch keep the full report window. The shared
//! [observation context](crate::window_observation) owns both scopes.
//!
//! The marker is a task-local set by the batch executors. Callers cannot set it
//! through arguments, and a daemon operator can turn the window-watch
//! shortening off with [`BATCH_PACING_ENV`]. See `Skills/cua-driver/EMBEDDING.md`.

use crate::window_observation::ObservationContext;
use std::future::Future;
use std::time::Duration;

/// Daemon environment switch. `full` keeps the full window-change report
/// window for every step of a batch, as for a direct call. Any other value, or
/// none, applies the batch pacing.
pub const BATCH_PACING_ENV: &str = "CUA_DRIVER_BATCH_PACING";

/// Cursor motion never stalls an interaction; retained as zero for callers
/// that inspect the constant.
pub const BATCH_GLIDE_WAIT: Duration = Duration::ZERO;

/// How long a batched step waits for a window change to show before it returns.
/// The watch continues detached for the rest of its deadline, and a late change
/// is reported on the next action's result.
pub const BATCH_REPORT_WINDOW: Duration = Duration::from_millis(100);

/// The role of the action being dispatched within the current tool call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepPacing {
    /// A direct call, or the last step of a batch: full waits.
    #[default]
    Single,
    /// A step that another step follows: shortened waits.
    Batched,
}

impl StepPacing {
    pub(crate) fn report_window(self, direct: Duration) -> Duration {
        match self {
            Self::Single => direct,
            Self::Batched => direct.min(BATCH_REPORT_WINDOW),
        }
    }
}

/// Run `future` with `pacing` as the pacing of every action it dispatches.
pub async fn scope<F: Future>(pacing: StepPacing, future: F) -> F::Output {
    let mut context = ObservationContext::current();
    context.step = Some(pacing);
    context.scope(future).await
}

/// Whether the action being dispatched is a step of a `run_steps` batch or a
/// `run_script` program, as opposed to a call the agent made directly.
pub fn in_batch() -> bool {
    ObservationContext::current().step.is_some()
}

/// The pacing of the action being dispatched. [`StepPacing::Single`] outside a
/// batch or active observer, and whenever the operator set [`BATCH_PACING_ENV`] to `full`.
pub fn current() -> StepPacing {
    ObservationContext::current().pacing(std::env::var(BATCH_PACING_ENV).ok().as_deref())
}

/// Apply the operator switch to a step's pacing. Pure, so tests do not touch
/// the process environment.
pub(crate) fn resolve(pacing: StepPacing, env: Option<&str>) -> StepPacing {
    match env {
        Some(value) if value.trim().eq_ignore_ascii_case("full") => StepPacing::Single,
        _ => pacing,
    }
}

/// Cursor motion never stalls an interaction: both direct and batched actions
/// execute immediately while the cursor glides and retargets concurrently.
pub fn glide_wait_limit(_direct: Duration) -> Duration {
    Duration::ZERO
}

/// How long the step's result waits for a window change, given the report
/// window of a direct call.
pub fn report_window(direct: Duration) -> Duration {
    current().report_window(direct)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cursor_motion_never_stalls_direct_or_batched_calls() {
        assert_eq!(current(), StepPacing::Single);
        let direct = Duration::from_secs(8);
        assert_eq!(glide_wait_limit(direct), Duration::ZERO);
        assert_eq!(
            report_window(Duration::from_millis(300)),
            Duration::from_millis(300)
        );
    }

    #[tokio::test]
    async fn a_batched_step_caps_report_window_and_never_waits_on_glide() {
        scope(StepPacing::Batched, async {
            assert_eq!(current(), StepPacing::Batched);
            assert_eq!(glide_wait_limit(Duration::from_secs(8)), Duration::ZERO);
            assert_eq!(
                report_window(Duration::from_millis(300)),
                BATCH_REPORT_WINDOW
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_caps_never_lengthen_a_shorter_wait() {
        scope(StepPacing::Batched, async {
            let short = Duration::from_millis(40);
            assert_eq!(glide_wait_limit(short), Duration::ZERO);
            assert_eq!(report_window(short), short);
        })
        .await;
    }

    #[tokio::test]
    async fn a_scope_marks_its_calls_as_inside_a_batch() {
        assert!(!in_batch());
        scope(StepPacing::Single, async {
            assert!(in_batch(), "the last step of a batch is still a batch step");
        })
        .await;
        scope(StepPacing::Batched, async {
            assert!(in_batch());
        })
        .await;
        assert!(!in_batch());
    }

    #[tokio::test]
    async fn a_nested_single_scope_restores_full_waits() {
        scope(StepPacing::Batched, async {
            scope(StepPacing::Single, async {
                assert_eq!(current(), StepPacing::Single);
            })
            .await;
            assert_eq!(current(), StepPacing::Batched);
        })
        .await;
    }

    #[test]
    fn the_operator_switch_turns_the_shortening_off() {
        assert_eq!(resolve(StepPacing::Batched, None), StepPacing::Batched);
        assert_eq!(resolve(StepPacing::Batched, Some("")), StepPacing::Batched);
        assert_eq!(
            resolve(StepPacing::Batched, Some("fast")),
            StepPacing::Batched
        );
        assert_eq!(
            resolve(StepPacing::Batched, Some(" Full ")),
            StepPacing::Single
        );
        assert_eq!(
            resolve(StepPacing::Single, Some("full")),
            StepPacing::Single
        );
    }
}
