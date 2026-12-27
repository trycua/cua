// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input timing, text batching and the reporting budget for a step.
//!
//! Mouse, key and WebKit timings come from the macOS host environment.
//! Only the host can opt into full report budgets for intermediate steps.
//! Cursor motion never blocks dispatch. See `Skills/cua-driver/EMBEDDING.md`.

use crate::desktop_state::Dispatch;
use std::{
    future::Future,
    ops::Range,
    time::{Duration, Instant},
};

pub const MOUSE_PRIMER_ENV: &str = "CUA_DRIVER_MOUSE_PRIMER_MS";
pub const CLICK_GAP_ENV: &str = "CUA_DRIVER_CLICK_GAP_MS";
pub const MULTI_CLICK_GAP_ENV: &str = "CUA_DRIVER_MULTI_CLICK_GAP_MS";
pub const WEBKIT_SETTLE_ENV: &str = "CUA_DRIVER_WEBKIT_SETTLE_MS";

pub const DEFAULT_MOUSE_PRIMER: Duration = Duration::from_millis(12);
pub const DEFAULT_CLICK_GAP: Duration = Duration::from_millis(28);
pub const DEFAULT_MULTI_CLICK_GAP: Duration = Duration::from_millis(80);
pub const DEFAULT_WEBKIT_SETTLE_CAP: Duration = Duration::from_millis(800);

/// Smallest mouse gap; smaller values are raised, as for key gaps.
pub const MIN_MOUSE_GAP: Duration = Duration::from_millis(2);
/// Largest mouse gap and settle cap; larger values are clamped.
pub const MAX_MOUSE_GAP: Duration = Duration::from_millis(200);
pub const MAX_WEBKIT_SETTLE_CAP: Duration = Duration::from_millis(5000);

fn parse_ms(raw: Option<&str>) -> Option<Duration> {
    raw.and_then(|r| r.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
}

/// Resolve a mouse gap from a raw environment value. Pure.
pub fn mouse_gap_from_raw(raw: Option<&str>, default_gap: Duration) -> Duration {
    parse_ms(raw)
        .unwrap_or(default_gap)
        .clamp(MIN_MOUSE_GAP, MAX_MOUSE_GAP)
}

/// Resolve the WebKit settle cap from a raw environment value. Pure.
pub fn webkit_settle_cap_from_raw(raw: Option<&str>) -> Duration {
    parse_ms(raw)
        .unwrap_or(DEFAULT_WEBKIT_SETTLE_CAP)
        .min(MAX_WEBKIT_SETTLE_CAP)
}

fn mouse_gap_from_env(name: &str, default_gap: Duration) -> Duration {
    mouse_gap_from_raw(std::env::var(name).ok().as_deref(), default_gap)
}

macro_rules! once {
    ($f:ident, $e:expr) => {
        pub fn $f() -> Duration {
            static V: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
            *V.get_or_init(|| $e)
        }
    };
}

/// The gap [`MOUSE_PRIMER_ENV`] or [`CLICK_GAP_ENV`] asks for when the target is
/// confirmed ready: the host's own value if it set one, otherwise none.
pub fn confirmed_mouse_gap(name: &str) -> Duration {
    confirmed_mouse_gap_from_raw(std::env::var(name).ok().as_deref())
}

fn confirmed_mouse_gap_from_raw(raw: Option<&str>) -> Duration {
    parse_ms(raw).map_or(Duration::ZERO, |gap| {
        gap.clamp(MIN_MOUSE_GAP, MAX_MOUSE_GAP)
    })
}

// Keep independent caches. A protected click and a foreground click can
// run in either order in the same host. Explicit host timings win in both.
fn mouse_timing(
    name: &str,
    normal: Duration,
    slots: &'static [std::sync::OnceLock<Duration>; 2],
) -> Duration {
    let direct = crate::desktop_state::DesktopMode::foreground();
    *slots[usize::from(direct)]
        .get_or_init(|| mouse_gap_from_env(name, if direct { MIN_MOUSE_GAP } else { normal }))
}

pub fn mouse_primer_settle() -> Duration {
    static TIMES: [std::sync::OnceLock<Duration>; 2] = [const { std::sync::OnceLock::new() }; 2];
    mouse_timing(MOUSE_PRIMER_ENV, DEFAULT_MOUSE_PRIMER, &TIMES)
}

pub fn click_gap() -> Duration {
    static TIMES: [std::sync::OnceLock<Duration>; 2] = [const { std::sync::OnceLock::new() }; 2];
    mouse_timing(CLICK_GAP_ENV, DEFAULT_CLICK_GAP, &TIMES)
}

once!(
    multi_click_gap,
    mouse_gap_from_env(MULTI_CLICK_GAP_ENV, DEFAULT_MULTI_CLICK_GAP)
);
once!(
    webkit_settle_cap,
    webkit_settle_cap_from_raw(std::env::var(WEBKIT_SETTLE_ENV).ok().as_deref())
);

/// What a bounded poll saw on its last read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    /// The signal held for the stability window; the wait ended early.
    Settled(Duration),
    /// The cap ran out first; the caller proceeds as the fixed wait did.
    TimedOut,
}

/// Wait until `ready()` has been true on two reads `stability` apart, polling
/// every `poll`, for at most `cap` in total. `sleep` is injected so tests run
/// on a fake clock. `now` returns elapsed time since the wait began.
pub fn wait_until_stable(
    cap: Duration,
    poll: Duration,
    stability: Duration,
    mut ready: impl FnMut() -> bool,
    mut now: impl FnMut() -> Duration,
    mut sleep: impl FnMut(Duration),
) -> Settle {
    loop {
        if now() >= cap {
            return Settle::TimedOut;
        }
        if ready() {
            sleep(stability.min(cap.saturating_sub(now())));
            if ready() {
                return Settle::Settled(now());
            }
        }
        if now() >= cap {
            return Settle::TimedOut;
        }
        sleep(poll.min(cap.saturating_sub(now())));
    }
}

fn poll_until_with<T>(
    timeout: Duration,
    poll: Duration,
    now: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
    mut check: impl FnMut() -> Option<T>,
) -> Option<T> {
    loop {
        if let Some(answer) = check() {
            return Some(answer);
        }
        let left = timeout.saturating_sub(now());
        if left.is_zero() {
            return None;
        }
        sleep(poll.min(left));
    }
}

/// Ask `check` every `poll`, blocking, until it answers or `timeout` runs out.
/// It is asked at least once, and once more when the time is up.
pub fn poll_until<T>(
    timeout: Duration,
    poll: Duration,
    check: impl FnMut() -> Option<T>,
) -> Option<T> {
    let start = Instant::now();
    poll_until_with(
        timeout,
        poll,
        move || start.elapsed(),
        std::thread::sleep,
        check,
    )
}

/// [`poll_until`] for a change that something announces: `pause` blocks until
/// the announcement, for at most the time left that it is given.
pub fn await_until<T>(
    timeout: Duration,
    pause: impl FnMut(Duration),
    check: impl FnMut() -> Option<T>,
) -> Option<T> {
    let start = Instant::now();
    poll_until_with(
        timeout,
        Duration::MAX,
        move || start.elapsed(),
        pause,
        check,
    )
}

fn poll_until_held_with(
    timeout: Duration,
    poll: Duration,
    stable: Duration,
    now: impl Fn() -> Duration,
    sleep: impl FnMut(Duration),
    mut ready: impl FnMut() -> bool,
) -> bool {
    let mut since = None;
    poll_until_with(timeout, poll, &now, sleep, || {
        let t = now();
        if !ready() {
            since = None;
            return None;
        }
        let start = *since.get_or_insert(t);
        (t.saturating_sub(start) >= stable).then_some(())
    })
    .is_some()
}

/// Host opt-out: `CUA_DRIVER_INPUT_PACING=fixed` keeps the fixed gaps between
/// the events of a gesture, as if no state could ever be confirmed.
pub const FIXED_WAITS_ENV: &str = "CUA_DRIVER_INPUT_PACING";

fn fixed_waits_from_raw(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| value.trim().eq_ignore_ascii_case("fixed"))
}

/// Whether the host asked for the fixed waits (see [`FIXED_WAITS_ENV`]).
pub fn fixed_waits() -> bool {
    static FIXED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FIXED.get_or_init(|| fixed_waits_from_raw(std::env::var(FIXED_WAITS_ENV).ok().as_deref()))
}

/// Wait until `ready()` has answered yes for `stable`, asking every `poll`,
/// blocking, for at most `timeout`. One no starts the stable time over.
pub fn poll_until_held(
    timeout: Duration,
    poll: Duration,
    stable: Duration,
    ready: impl FnMut() -> bool,
) -> bool {
    let start = Instant::now();
    poll_until_held_with(
        timeout,
        poll,
        stable,
        move || start.elapsed(),
        std::thread::sleep,
        ready,
    )
}

/// Ask `check` after every `poll`, without blocking the runtime, until it
/// holds or `timeout` runs out: for a change that was only just requested.
pub async fn poll_after<F: std::future::Future<Output = bool>>(
    timeout: Duration,
    poll: Duration,
    mut check: impl FnMut() -> F,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        tokio::time::sleep(poll).await;
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// Gap between synthesized key events, in milliseconds.
pub const KEY_GAP_ENV: &str = "CUA_DRIVER_KEY_GAP_MS";

/// Smallest accepted gap. Smaller values (including `0`) are raised, because
/// some targets coalesce or drop events posted back to back.
pub const MIN_KEY_GAP: Duration = Duration::from_millis(2);

/// Largest accepted gap. Larger values are clamped so a typo cannot make
/// every keystroke wait for seconds.
pub const MAX_KEY_GAP: Duration = Duration::from_millis(100);

/// Resolve the key gap from a raw environment value. Pure, so it can be
/// tested without touching the process environment.
pub fn key_gap_from_raw(raw: Option<&str>, default_gap: Duration) -> Duration {
    parse_ms(raw)
        .unwrap_or(default_gap)
        .clamp(MIN_KEY_GAP, MAX_KEY_GAP)
}

/// Resolve the key gap from the daemon environment, falling back to the
/// adapter's default when unset or unparsable.
pub fn key_gap_from_env(default_gap: Duration) -> Duration {
    key_gap_from_raw(std::env::var(KEY_GAP_ENV).ok().as_deref(), default_gap)
}

/// Default `delay_ms`. Zero selects batched delivery.
pub const DEFAULT_DELAY_MS: u64 = 0;

/// Largest accepted `delay_ms`.
pub const MAX_DELAY_MS: u64 = 200;

/// Most text units (UTF-16 units or keycodes) in one batch.
pub const BATCH_UNITS: usize = 16;

/// Per-character pause when a batch's undelivered tail is retyped.
pub const TAIL_DELAY_MS: u64 = 30;

/// How the units of a text are grouped for delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitKind {
    /// Part of a batch.
    Text,
    /// First half of a surrogate pair: stays in the same batch as the next unit.
    Lead,
    /// A key that must be a real press of its own (Return, Tab).
    Key,
}

/// The `delay_ms` a call asked for: the default when absent, clamped to
/// [`MAX_DELAY_MS`].
pub fn delay(requested: Option<u64>) -> u64 {
    requested.unwrap_or(DEFAULT_DELAY_MS).min(MAX_DELAY_MS)
}

/// Whether `delay_ms` selects batched delivery.
pub fn is_batched(delay_ms: u64) -> bool {
    delay_ms == 0
}

/// Split `kinds` into delivery ranges. A [`UnitKind::Key`] is a range of its
/// own; consecutive other units share a range of at most `max` units, and a
/// [`UnitKind::Lead`] is never separated from the unit after it. The ranges
/// cover every unit exactly once, in order.
pub fn plan_chunks(kinds: &[UnitKind], max: usize) -> Vec<Range<usize>> {
    let max = max.max(2);
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < kinds.len() {
        if kinds[i] == UnitKind::Key {
            if start < i {
                out.push(start..i);
            }
            out.push(i..i + 1);
            i += 1;
            start = i;
            continue;
        }
        let mut end = i + 1;
        if kinds[i] == UnitKind::Lead && end < kinds.len() && kinds[end] != UnitKind::Key {
            end += 1;
        }
        // Close the batch before this unit when it would overflow.
        if end - start > max {
            out.push(start..i);
            start = i;
        }
        i = end;
    }
    if start < kinds.len() {
        out.push(start..kinds.len());
    }
    out
}

/// Host opt-in to synchronous macOS reports and full X11 waits, including in batches.
pub const BATCH_PACING_ENV: &str = "CUA_DRIVER_BATCH_PACING";

/// Upper bound for reporting a window change during a batched step.
/// Applies to clients that have not acknowledged X11 input.
pub const BATCH_REPORT_WINDOW: Duration = Duration::from_millis(65);

/// The role of the action being dispatched within the current tool call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepPacing {
    /// A direct call, or the last step of a batch.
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
    let mut context = Dispatch::current();
    context.step = Some(pacing);
    context.scope(future).await
}

/// Whether the action being dispatched is a step of a `run_steps` batch, as
/// opposed to a call the agent made directly.
pub fn in_batch() -> bool {
    Dispatch::current().step.is_some()
}

/// The pacing of the action being dispatched. [`StepPacing::Single`] outside a
/// batch or active observer, and whenever the operator set [`BATCH_PACING_ENV`] to `full`.
pub fn current() -> StepPacing {
    Dispatch::current().pacing(std::env::var(BATCH_PACING_ENV).ok().as_deref())
}

/// Apply the operator switch to a step's pacing. Pure, so tests do not touch
/// the process environment.
pub(crate) fn resolve(pacing: StepPacing, env: Option<&str>) -> StepPacing {
    if full(env) {
        StepPacing::Single
    } else {
        pacing
    }
}

pub(crate) fn full(env: Option<&str>) -> bool {
    env.is_some_and(|value| value.trim().eq_ignore_ascii_case("full"))
}

/// How long the step's result waits for a window change, given the report
/// window of a direct call.
pub fn report_window(direct: Duration) -> Duration {
    current().report_window(direct)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::Cell;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// #6082: the wait ends at the first answer, gives up at the timeout, and
    /// never sleeps past it, so a long poll interval cannot stretch the bound.
    #[test]
    fn poll_until_ends_at_the_first_answer_or_the_timeout() {
        let now = Cell::new(Duration::ZERO);
        let mut sleeps = Vec::new();
        let mut reads = 0;
        let answer = poll_until_with(
            ms(5000),
            ms(1),
            || now.get(),
            |d| {
                sleeps.push(d);
                now.set(now.get() + d);
            },
            || {
                reads += 1;
                (reads >= 3).then_some(reads)
            },
        );
        assert_eq!(answer, Some(3));
        assert_eq!(sleeps, vec![ms(1), ms(1)]);
        assert_eq!(now.get(), ms(2));

        let now = Cell::new(Duration::ZERO);
        let mut sleeps = Vec::new();
        let mut reads = 0;
        let timed_out = poll_until_with(
            ms(30),
            ms(5000),
            || now.get(),
            |d| {
                sleeps.push(d);
                now.set(now.get() + d);
            },
            || {
                reads += 1;
                None::<()>
            },
        );
        assert_eq!(timed_out, None);
        assert_eq!(reads, 2);
        assert_eq!(sleeps, vec![ms(30)]);
        assert_eq!(now.get(), ms(30));
    }

    #[test]
    fn a_held_wait_starts_over_when_the_condition_lapses() {
        let now = Cell::new(Duration::ZERO);
        let mut reads = 0;
        let held = poll_until_held_with(
            ms(5000),
            ms(1),
            ms(20),
            || now.get(),
            |d| now.set(now.get() + d),
            || {
                reads += 1;
                reads != 4
            },
        );
        // Reads 1..=3 hold at 0..=2 ms, read 4 lapses at 3 ms, and read 5 restarts
        // the 20 ms hold at 4 ms, finishing on read 25 at 24 ms.
        assert!(held);
        assert_eq!(reads, 25);
        assert_eq!(now.get(), ms(24));

        let now = Cell::new(Duration::ZERO);
        assert!(!poll_until_held_with(
            ms(10),
            ms(1),
            ms(5000),
            || now.get(),
            |d| now.set(now.get() + d),
            || true,
        ));
        assert_eq!(now.get(), ms(10));

        let now = Cell::new(Duration::ZERO);
        assert!(!poll_until_held_with(
            ms(10),
            ms(1),
            ms(0),
            || now.get(),
            |d| now.set(now.get() + d),
            || false,
        ));
        assert_eq!(now.get(), ms(10));

        // A coarse 25 ms oversleep on the first sleep still completes deterministically
        // once read 2 observes 25 ms elapsed since read 1.
        let now = Cell::new(Duration::ZERO);
        let mut reads = 0;
        let mut sleeps = 0;
        let held = poll_until_held_with(
            ms(5000),
            ms(1),
            ms(20),
            || now.get(),
            |d| {
                sleeps += 1;
                let step = if sleeps == 1 { d.max(ms(25)) } else { d };
                now.set(now.get() + step);
            },
            || {
                reads += 1;
                reads != 4
            },
        );
        assert!(held);
        assert_eq!(reads, 2);
        assert_eq!(now.get(), ms(25));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_after_a_request_never_reads_at_once() {
        let started = tokio::time::Instant::now();
        let reads = Cell::new(0);
        assert!(
            poll_after(ms(0), ms(10), || {
                assert!(started.elapsed() >= ms(10));
                reads.set(reads.get() + 1);
                std::future::ready(true)
            })
            .await
        );
        assert_eq!(reads.get(), 1);
        assert!(started.elapsed() >= ms(10));

        let reads = Cell::new(0);
        let check = || {
            reads.set(reads.get() + 1);
            std::future::ready(false)
        };
        assert!(!poll_after(ms(25), ms(10), check).await);
        assert_eq!(reads.get(), 3);
    }

    #[test]
    fn mouse_gaps_default_parse_and_clamp() {
        assert_eq!(mouse_gap_from_raw(None, ms(28)), ms(28));
        assert_eq!(mouse_gap_from_raw(Some(" 8\n"), ms(28)), ms(8));
        assert_eq!(mouse_gap_from_raw(Some("0"), ms(28)), MIN_MOUSE_GAP);
        assert_eq!(mouse_gap_from_raw(Some("9999"), ms(28)), MAX_MOUSE_GAP);
        for raw in ["", "abc", "-1", "1.5", "8ms"] {
            assert_eq!(mouse_gap_from_raw(Some(raw), ms(28)), ms(28), "{raw:?}");
        }
    }

    #[test]
    fn webkit_cap_defaults_allows_zero_and_clamps() {
        assert_eq!(webkit_settle_cap_from_raw(None), ms(800));
        assert_eq!(webkit_settle_cap_from_raw(Some("0")), ms(0));
        assert_eq!(webkit_settle_cap_from_raw(Some("250")), ms(250));
        assert_eq!(
            webkit_settle_cap_from_raw(Some("99999")),
            MAX_WEBKIT_SETTLE_CAP
        );
        assert_eq!(webkit_settle_cap_from_raw(Some("x")), ms(800));
    }

    #[test]
    fn a_confirmed_target_needs_no_gap_unless_the_host_set_one() {
        assert_eq!(confirmed_mouse_gap_from_raw(None), Duration::ZERO);
        assert_eq!(confirmed_mouse_gap_from_raw(Some("x")), Duration::ZERO);
        assert_eq!(confirmed_mouse_gap_from_raw(Some("20")), ms(20));
        assert_eq!(confirmed_mouse_gap_from_raw(Some("9999")), MAX_MOUSE_GAP);
    }

    #[test]
    fn only_the_word_fixed_asks_for_the_fixed_waits() {
        assert!(fixed_waits_from_raw(Some(" Fixed\n")));
        for raw in [None, Some(""), Some("0"), Some("fast")] {
            assert!(!fixed_waits_from_raw(raw), "{raw:?}");
        }
    }

    /// Fake clock: `sleep` advances it, `ready` flips at `ready_at`.
    fn run(cap: u64, ready_at: u64, flaps: bool) -> Settle {
        let t = Cell::new(0u64);
        let reads = Cell::new(0u32);
        wait_until_stable(
            ms(cap),
            ms(5),
            ms(10),
            || {
                reads.set(reads.get() + 1);
                // `flaps`: ready exactly once, then drops, never stable.
                if flaps {
                    reads.get() == 1
                } else {
                    t.get() >= ready_at
                }
            },
            || ms(t.get()),
            |d| t.set(t.get() + d.as_millis() as u64),
        )
    }

    #[test]
    fn ends_early_once_the_signal_is_stable() {
        match run(800, 30, false) {
            Settle::Settled(d) => assert!(d <= ms(60), "{d:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn already_ready_costs_only_the_stability_window() {
        assert_eq!(run(800, 0, false), Settle::Settled(ms(10)));
    }

    #[test]
    fn times_out_at_the_cap_when_the_signal_never_comes() {
        assert_eq!(run(800, u64::MAX, false), Settle::TimedOut);
    }

    #[test]
    fn a_flapping_signal_is_not_stable() {
        assert_eq!(run(100, 0, true), Settle::TimedOut);
    }

    #[test]
    fn zero_cap_never_waits() {
        assert_eq!(run(0, 0, false), Settle::TimedOut);
    }

    const DEFAULT: Duration = Duration::from_millis(8);

    #[test]
    fn unset_keeps_adapter_default() {
        assert_eq!(key_gap_from_raw(None, DEFAULT), DEFAULT);
    }

    #[test]
    fn valid_values_are_honored() {
        assert_eq!(
            key_gap_from_raw(Some("4"), DEFAULT),
            Duration::from_millis(4)
        );
        assert_eq!(
            key_gap_from_raw(Some(" 20\n"), DEFAULT),
            Duration::from_millis(20)
        );
    }

    #[test]
    fn invalid_values_fall_back_to_default() {
        for raw in ["", "  ", "abc", "-1", "1.5", "8ms", "18446744073709551616"] {
            assert_eq!(key_gap_from_raw(Some(raw), DEFAULT), DEFAULT, "{raw:?}");
        }
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        assert_eq!(key_gap_from_raw(Some("0"), DEFAULT), MIN_KEY_GAP);
        assert_eq!(key_gap_from_raw(Some("1"), DEFAULT), MIN_KEY_GAP);
        assert_eq!(key_gap_from_raw(Some("60000"), DEFAULT), MAX_KEY_GAP);
        assert_eq!(
            key_gap_from_raw(Some(&u64::MAX.to_string()), DEFAULT),
            MAX_KEY_GAP
        );
    }

    use UnitKind::*;

    fn text(n: usize) -> Vec<UnitKind> {
        vec![Text; n]
    }

    #[test]
    fn default_is_batched_and_clamped() {
        assert_eq!(delay(None), 0);
        assert_eq!(delay(Some(30)), 30);
        assert_eq!(delay(Some(9000)), 200);
        assert!(is_batched(0));
        assert!(!is_batched(1));
    }

    #[test]
    fn splits_at_the_limit() {
        let ranges = plan_chunks(&text(40), 16);
        assert_eq!(ranges, vec![0..16, 16..32, 32..40]);
    }

    #[test]
    fn keys_are_their_own_chunks() {
        let kinds = [Text, Text, Key, Text, Key, Key, Text];
        assert_eq!(
            plan_chunks(&kinds, 16),
            vec![0..2, 2..3, 3..4, 4..5, 5..6, 6..7]
        );
    }

    #[test]
    fn surrogate_pairs_are_never_split() {
        // 15 text units, then a pair: the pair would straddle the limit.
        let mut kinds = text(15);
        kinds.extend([Lead, Text]);
        let ranges = plan_chunks(&kinds, 16);
        assert_eq!(ranges, vec![0..15, 15..17]);
        // Pairs inside a batch stay whole at every limit.
        for max in 2..8 {
            let mut kinds = Vec::new();
            for _ in 0..9 {
                kinds.extend([Lead, Text]);
            }
            for r in plan_chunks(&kinds, max) {
                assert_eq!(kinds[r.start], Lead, "limit {max}");
                assert_eq!(r.len() % 2, 0, "limit {max}");
            }
        }
    }

    #[test]
    fn ranges_cover_everything_in_order() {
        let kinds: Vec<UnitKind> = (0..200)
            .map(|i| match i % 23 {
                0 => Key,
                5 => Lead,
                6 => Text,
                _ => Text,
            })
            .collect();
        let ranges = plan_chunks(&kinds, BATCH_UNITS);
        let mut next = 0;
        for r in &ranges {
            assert_eq!(r.start, next);
            assert!(r.len() <= BATCH_UNITS);
            next = r.end;
        }
        assert_eq!(next, kinds.len());
    }

    #[test]
    fn a_lone_trailing_lead_still_terminates() {
        assert_eq!(plan_chunks(&[Text, Lead], 16), vec![0..2]);
        assert_eq!(plan_chunks(&[Lead, Key], 16), vec![0..1, 1..2]);
    }

    #[tokio::test]
    async fn a_direct_call_reports_in_full() {
        assert_eq!(current(), StepPacing::Single);
        assert_eq!(
            report_window(Duration::from_millis(300)),
            Duration::from_millis(300)
        );
    }

    #[tokio::test]
    async fn a_batched_step_caps_the_report_window() {
        scope(StepPacing::Batched, async {
            assert_eq!(current(), StepPacing::Batched);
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

    #[test]
    fn an_announced_change_is_read_after_each_pause_and_once_more_at_the_end() {
        let ms = Duration::from_millis;
        let (pauses, reads) = (Cell::new(0), Cell::new(0));
        // The announcement ends the pause at once: nothing else is slept.
        let found = await_until(
            Duration::from_secs(3600),
            |left| {
                assert!(left > Duration::from_secs(3000));
                pauses.set(pauses.get() + 1);
            },
            || {
                reads.set(reads.get() + 1);
                (reads.get() == 3).then_some("shown")
            },
        );
        assert_eq!((found, pauses.get(), reads.get()), (Some("shown"), 2, 3));

        // Nothing announced: the one pause gets all the time there is.
        reads.set(0);
        let started = Instant::now();
        let missed = await_until(ms(20), std::thread::sleep, || {
            reads.set(reads.get() + 1);
            None::<()>
        });
        assert!(missed.is_none() && started.elapsed() >= ms(20));
        assert_eq!(reads.get(), 2);
    }
}
