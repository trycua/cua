// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One verdict from a complete or partial read of the field after typing, and
//! the two polls that wait for it.

use std::future::Future;
use std::time::Duration;

/// Value read from an accessible for post-write read-back verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadbackValue {
    /// The complete value or text of the element was read.
    Complete(String),
    /// Only a bounded slice of the element's text was read because it exceeded
    /// the read cap. A match proves the write landed; a miss stays
    /// unverifiable because the text may sit outside the slice.
    Truncated(String),
    /// No value could be read (password field, missing `Value`/`Text`,
    /// unreadable character count, timeout, or gone element).
    Unavailable,
}

impl ReadbackValue {
    pub fn into_option(self) -> Option<String> {
        match self {
            Self::Complete(value) | Self::Truncated(value) => Some(value),
            Self::Unavailable => None,
        }
    }
}

/// What a post-write AT-SPI read-back proved about the typed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadbackVerdict {
    /// The element contains the typed text (or agrees with it numerically) and,
    /// when a pre-write snapshot was available, actually changed.
    Confirmed { seen: String },
    /// The element was read completely and does not reflect the write: either
    /// it does not contain the typed text, or it stayed identical to the
    /// pre-write snapshot.
    Mismatch { seen: String, unchanged: bool },
    /// The write could neither be confirmed nor contradicted from read-back
    /// (empty/whitespace-only text, unavailable read-back, or a truncated slice
    /// that did not show a change).
    Unverifiable,
}

/// Numeric-aware equality for read-back comparison (`"40"` == `"40.0"`).
///
/// The tolerance absorbs the rounding of a control that stores an `f32` or
/// shows six decimals. It stays below half a unit however large the number, so
/// two different phone numbers or ids never agree.
pub fn values_agree(wanted: &str, observed: &str) -> bool {
    let wanted = wanted.trim();
    let observed = observed.trim();
    if wanted == observed {
        return true;
    }
    // f64 cannot tell neighbouring integers apart above 2^53.
    if let (Ok(a), Ok(b)) = (wanted.parse::<i128>(), observed.parse::<i128>()) {
        return a == b;
    }
    match (wanted.parse::<f64>(), observed.parse::<f64>()) {
        (Ok(a), Ok(b)) => {
            let difference = (a - b).abs();
            difference <= (1e-7 * a.abs()).max(1e-6) && difference < 0.5
        }
        _ => false,
    }
}

/// Classify a single post-write read-back against the typed `text` and an
/// optional pre-write snapshot `before`.
pub fn classify_readback(
    text: &str,
    before: &ReadbackValue,
    after: ReadbackValue,
) -> ReadbackVerdict {
    if text.trim().is_empty() {
        return ReadbackVerdict::Unverifiable;
    }
    let matches = |seen: &str| seen.contains(text) || values_agree(text, seen);
    match after {
        ReadbackValue::Complete(seen) => {
            let unchanged = matches!(before, ReadbackValue::Complete(prev) if prev == &seen);
            if matches(&seen) && !unchanged {
                ReadbackVerdict::Confirmed { seen }
            } else {
                ReadbackVerdict::Mismatch { seen, unchanged }
            }
        }
        ReadbackValue::Truncated(seen) => {
            let unchanged = matches!(before, ReadbackValue::Truncated(prev) if prev == &seen);
            if matches(&seen) && !unchanged {
                ReadbackVerdict::Confirmed { seen }
            } else {
                ReadbackVerdict::Unverifiable
            }
        }
        ReadbackValue::Unavailable => ReadbackVerdict::Unverifiable,
    }
}

/// Ask `read` until the write is confirmed, becomes unreadable, or `budget`
/// elapses.
///
/// A confirming read or `ReadbackValue::Unavailable` returns on the first
/// iteration with no pause. Only a non-confirming readable value (such as an
/// async Gecko/e10s write still in flight, or a silent drop) retries until
/// `budget`. `pause` gets what is left of the budget, and ends early when the
/// element may read differently.
pub async fn poll_readback<F, Fut>(
    text: &str,
    before: &ReadbackValue,
    budget: Duration,
    mut pause: impl AsyncFnMut(Duration),
    mut read: F,
) -> ReadbackVerdict
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ReadbackValue>,
{
    if text.trim().is_empty() {
        return ReadbackVerdict::Unverifiable;
    }
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let after = read().await;
        let unavailable = matches!(after, ReadbackValue::Unavailable);
        let verdict = classify_readback(text, before, after);
        if matches!(verdict, ReadbackVerdict::Confirmed { .. }) || unavailable {
            return verdict;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return verdict;
        }
        pause(deadline - now).await;
    }
}

/// Whether `text` is safe to verify via post-keystroke AT-SPI text read-back.
///
/// Whitespace-only strings are never verified (matching AT-SPI read-back), and
/// strings containing line breaks or tabs are skipped because `Return` and
/// `Tab` can submit forms, move focus, or trigger editor auto-indentation,
/// which would turn valid key delivery into a false mismatch.
pub fn supports_key_readback(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(|ch| matches!(ch, '\n' | '\r' | '\t'))
}

/// Outcome of [`poll_readback_guarded`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardedReadback {
    pub verdict: ReadbackVerdict,
    pub focus_lost: bool,
}

/// Platform operations driven by [`poll_readback_guarded`].
pub trait ReadbackHost {
    fn remaining(&mut self) -> Duration;
    fn read(&mut self, timeout: Duration) -> ReadbackValue;
    fn still_focused(&mut self, timeout: Duration) -> bool;
    /// Wait until the editable may read differently, for at most `left`.
    fn pause(&mut self, left: Duration);
}

/// Poll an AT-SPI editable until `text` appears, read-back becomes unavailable,
/// KWin focus leaves the target window, or the budget expires.
///
/// Reads before checking focus so text that already landed just as focus moved
/// away is still reported as [`ReadbackVerdict::Confirmed`]. Returns
/// immediately on confirmation, unavailability, or focus loss with no sleep.
pub fn poll_readback_guarded(
    text: &str,
    before: &ReadbackValue,
    host: &mut impl ReadbackHost,
) -> GuardedReadback {
    if !supports_key_readback(text) {
        return GuardedReadback {
            verdict: ReadbackVerdict::Unverifiable,
            focus_lost: false,
        };
    }
    loop {
        let rem = host.remaining();
        let after = host.read(rem.max(Duration::from_millis(1)));
        let unavailable = matches!(after, ReadbackValue::Unavailable);
        let verdict = classify_readback(text, before, after);
        if matches!(verdict, ReadbackVerdict::Confirmed { .. }) || unavailable {
            return GuardedReadback {
                verdict,
                focus_lost: false,
            };
        }
        let rem = host.remaining();
        if rem.is_zero() {
            return GuardedReadback {
                verdict,
                focus_lost: false,
            };
        }
        if !host.still_focused(rem) {
            return GuardedReadback {
                verdict,
                focus_lost: true,
            };
        }
        let rem = host.remaining();
        if rem.is_zero() {
            return GuardedReadback {
                verdict,
                focus_lost: false,
            };
        }
        host.pause(rem);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn classify_readback_distinguishes_confirmed_mismatch_and_unverifiable() {
        let empty = ReadbackValue::Complete(String::new());
        // Firefox #8296: field started empty and stayed empty after accepted insert.
        assert_eq!(
            classify_readback("hello world!", &empty, empty.clone()),
            ReadbackVerdict::Mismatch {
                seen: String::new(),
                unchanged: true,
            }
        );
        // Without a pre-write snapshot, empty read-back is still a mismatch.
        assert_eq!(
            classify_readback("hello world!", &ReadbackValue::Unavailable, empty.clone()),
            ReadbackVerdict::Mismatch {
                seen: String::new(),
                unchanged: false,
            }
        );
        // Typing a substring that was already present without mutating the field
        // must not produce a false confirmation.
        let cat = ReadbackValue::Complete("cat".into());
        assert_eq!(
            classify_readback("a", &cat, cat.clone()),
            ReadbackVerdict::Mismatch {
                seen: "cat".into(),
                unchanged: true,
            }
        );
        assert_eq!(
            classify_readback("a", &cat, ReadbackValue::Complete("cata".into())),
            ReadbackVerdict::Confirmed {
                seen: "cata".into()
            }
        );
        // Spin button reformatting "-40" -> "-40.0".
        assert_eq!(
            classify_readback(
                "-40",
                &ReadbackValue::Unavailable,
                ReadbackValue::Complete("-40.0".into())
            ),
            ReadbackVerdict::Confirmed {
                seen: "-40.0".into()
            }
        );
        // Truncated slice: a new match confirms; a miss or unchanged slice stays unverifiable.
        assert_eq!(
            classify_readback(
                "needle",
                &ReadbackValue::Truncated("old".into()),
                ReadbackValue::Truncated("old needle".into())
            ),
            ReadbackVerdict::Confirmed {
                seen: "old needle".into()
            }
        );
        assert_eq!(
            classify_readback(
                "needle",
                &ReadbackValue::Truncated("old needle".into()),
                ReadbackValue::Truncated("old needle".into())
            ),
            ReadbackVerdict::Unverifiable
        );
        assert_eq!(
            classify_readback(
                "needle",
                &ReadbackValue::Unavailable,
                ReadbackValue::Truncated("somewhere else".into())
            ),
            ReadbackVerdict::Unverifiable
        );
        // Unavailable read-back (e.g. password field) stays unverifiable.
        assert_eq!(
            classify_readback(
                "secret",
                &ReadbackValue::Unavailable,
                ReadbackValue::Unavailable
            ),
            ReadbackVerdict::Unverifiable
        );
        // Empty or whitespace-only input is never misreported as a mismatch.
        assert_eq!(
            classify_readback("   ", &empty, ReadbackValue::Complete("   ".into())),
            ReadbackVerdict::Unverifiable
        );
        assert_eq!(
            classify_readback("", &empty, empty.clone()),
            ReadbackVerdict::Unverifiable
        );
    }

    #[tokio::test]
    async fn poll_readback_returns_immediately_on_confirm_or_unavailable_and_waits_for_async() {
        let before = ReadbackValue::Complete(String::new());
        let budget = Duration::from_millis(80);
        let pause =
            async |left: Duration| tokio::time::sleep(left.min(Duration::from_millis(5))).await;

        // Synchronous confirm: single read.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let verdict = poll_readback("hello", &before, budget, pause, move || {
            let calls_ref = calls_ref.clone();
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                ReadbackValue::Complete("hello".into())
            }
        })
        .await;
        assert_eq!(
            verdict,
            ReadbackVerdict::Confirmed {
                seen: "hello".into()
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Unavailable (e.g. password field): single read, no sleep.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let verdict = poll_readback("secret", &before, budget, pause, move || {
            let calls_ref = calls_ref.clone();
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                ReadbackValue::Unavailable
            }
        })
        .await;
        assert_eq!(verdict, ReadbackVerdict::Unverifiable);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Async e10s update landing on the third read.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let verdict = poll_readback("hello", &before, budget, pause, move || {
            let calls_ref = calls_ref.clone();
            async move {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    ReadbackValue::Complete(String::new())
                } else {
                    ReadbackValue::Complete("hello".into())
                }
            }
        })
        .await;
        assert_eq!(
            verdict,
            ReadbackVerdict::Confirmed {
                seen: "hello".into()
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Persistent silent drop: exhausts budget and reports mismatch.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let verdict = poll_readback(
            "hello",
            &before,
            Duration::from_millis(20),
            pause,
            move || {
                let calls_ref = calls_ref.clone();
                async move {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    ReadbackValue::Complete(String::new())
                }
            },
        )
        .await;
        assert_eq!(
            verdict,
            ReadbackVerdict::Mismatch {
                seen: String::new(),
                unchanged: true,
            }
        );
        assert!(calls.load(Ordering::SeqCst) >= 2);

        // Whitespace-only skips polling completely.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let verdict = poll_readback("   ", &before, budget, pause, move || {
            let calls_ref = calls_ref.clone();
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                ReadbackValue::Complete("   ".into())
            }
        })
        .await;
        assert_eq!(verdict, ReadbackVerdict::Unverifiable);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Borrowed `async fn` probe matching `atspi::native::verify_typed_ref`.
        async fn read_borrowed(
            role: &str,
            expected: &str,
            counter: &AtomicUsize,
            opt: Option<&str>,
            flag: bool,
        ) -> ReadbackValue {
            let _ = (role, opt, flag);
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                ReadbackValue::Complete(String::new())
            } else {
                ReadbackValue::Complete(expected.to_owned())
            }
        }
        let expected = "ok".to_owned();
        let counter = AtomicUsize::new(0);
        let verdict = poll_readback("ok", &before, budget, pause, || {
            read_borrowed("entry", &expected, &counter, None, true)
        })
        .await;
        assert_eq!(verdict, ReadbackVerdict::Confirmed { seen: "ok".into() });
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_readback_follows_its_notice_and_ends_at_the_budget_without_one() {
        let before = ReadbackValue::Complete(String::new());
        let budget = Duration::from_millis(200);
        let landed = tokio::sync::Notify::new();
        let pause = async |left: Duration| {
            let _ = tokio::time::timeout(left, landed.notified()).await;
        };
        // The write lands 3 ms in, and its notice alone prompts the read.
        let started = tokio::time::Instant::now();
        let lands = started + Duration::from_millis(3);
        let read = || async {
            let now = tokio::time::Instant::now() >= lands;
            ReadbackValue::Complete(if now { "ok" } else { "" }.into())
        };
        let (verdict, ()) =
            tokio::join!(poll_readback("ok", &before, budget, pause, read), async {
                tokio::time::sleep_until(lands).await;
                landed.notify_waiters();
            });
        assert_eq!(verdict, ReadbackVerdict::Confirmed { seen: "ok".into() });
        assert_eq!(started.elapsed(), Duration::from_millis(3));

        let started = tokio::time::Instant::now();
        let reads = AtomicUsize::new(0);
        let verdict = poll_readback("ok", &before, budget, pause, || async {
            reads.fetch_add(1, Ordering::SeqCst);
            before.clone()
        })
        .await;
        assert!(matches!(verdict, ReadbackVerdict::Mismatch { .. }));
        assert_eq!(started.elapsed(), budget);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn values_agree_is_numeric_aware() {
        assert!(values_agree("40", "40.0"));
        assert!(values_agree("40", " 40 "));
        assert!(values_agree("abc", "abc"));
        assert!(!values_agree("40", "41"));
        assert!(!values_agree("40", "forty"));
    }

    #[test]
    fn large_numbers_agree_only_when_they_show_the_same_value() {
        for (wanted, observed) in [
            ("5551234568", "5551234567"),
            ("-10000001", "-10000002"),
            ("1234567.25", "1234567.75"),
            ("100000.01", "100000.05"),
            // Adjacent integers that round to the same f64.
            ("9007199254740993", "9007199254740992"),
        ] {
            assert!(!values_agree(wanted, observed), "{wanted} != {observed}");
        }
        for (wanted, observed) in [
            ("5551234568", "5551234568.0"),
            ("10000000", "1e7"),
            ("0010000001", "10000001"),
            // The nearest f32, as toolkits that store one report it.
            ("99.9", "99.9000015258789"),
            ("1234567.9", "1234567.875"),
            ("3.14159265358979", "3.1415927410125732"),
            ("0.1234567890123", "0.123457"),
        ] {
            assert!(values_agree(wanted, observed), "{wanted} == {observed}");
        }
    }

    #[test]
    fn a_dropped_write_of_a_neighbouring_large_number_is_a_mismatch() {
        let before = ReadbackValue::Complete("5551234567".into());
        assert_eq!(
            classify_readback("5551234568", &ReadbackValue::Unavailable, before),
            ReadbackVerdict::Mismatch {
                seen: "5551234567".into(),
                unchanged: false,
            }
        );
    }

    #[test]
    fn supports_key_readback_skips_blank_newlines_and_tabs() {
        assert!(supports_key_readback("R3-"));
        assert!(supports_key_readback("hello world"));
        assert!(!supports_key_readback(""));
        assert!(!supports_key_readback("   "));
        assert!(!supports_key_readback("a\nb"));
        assert!(!supports_key_readback("a\r\nb"));
        assert!(!supports_key_readback("a\rb"));
        assert!(!supports_key_readback("a\tb"));
    }

    const PAUSE: Duration = Duration::from_millis(25);

    struct FakeReadbackHost {
        remaining: Duration,
        reads: VecDeque<(ReadbackValue, Duration)>,
        focus: VecDeque<(bool, Duration)>,
        pauses: Vec<Duration>,
        read_calls: usize,
        focus_calls: usize,
    }

    impl FakeReadbackHost {
        fn new(remaining: Duration) -> Self {
            Self {
                remaining,
                reads: VecDeque::new(),
                focus: VecDeque::new(),
                pauses: Vec::new(),
                read_calls: 0,
                focus_calls: 0,
            }
        }
    }

    impl ReadbackHost for FakeReadbackHost {
        fn remaining(&mut self) -> Duration {
            self.remaining
        }

        fn read(&mut self, timeout: Duration) -> ReadbackValue {
            self.read_calls += 1;
            let (value, cost) = self.reads.pop_front().expect("unexpected read call");
            self.remaining = self.remaining.saturating_sub(cost.min(timeout));
            value
        }

        fn still_focused(&mut self, timeout: Duration) -> bool {
            self.focus_calls += 1;
            let (held, cost) = self
                .focus
                .pop_front()
                .expect("unexpected still_focused call");
            self.remaining = self.remaining.saturating_sub(cost.min(timeout));
            held
        }

        fn pause(&mut self, left: Duration) {
            self.pauses.push(left);
            self.remaining = self.remaining.saturating_sub(left.min(PAUSE));
        }
    }

    #[test]
    fn poll_readback_guarded_confirms_async_update_and_stops_immediately() {
        let before = ReadbackValue::Complete("base:A0-R1-R2-".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([
            (before.clone(), Duration::from_millis(2)),
            (
                ReadbackValue::Complete("base:A0-R1-R2-R3-".into()),
                Duration::from_millis(2),
            ),
        ]);
        host.focus = VecDeque::from([(true, Duration::from_millis(1))]);

        let out = poll_readback_guarded("R3-", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Confirmed {
                    seen: "base:A0-R1-R2-R3-".into(),
                },
                focus_lost: false,
            }
        );
        assert_eq!(host.read_calls, 2);
        assert_eq!(host.focus_calls, 1);
        assert_eq!(host.pauses, vec![Duration::from_millis(197)]);
    }

    #[test]
    fn poll_readback_guarded_reports_focus_loss_without_a_pause() {
        let before = ReadbackValue::Complete("base:A0-".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([(before.clone(), Duration::from_millis(2))]);
        host.focus = VecDeque::from([(false, Duration::from_millis(1))]);

        let out = poll_readback_guarded("S1-", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Mismatch {
                    seen: "base:A0-".into(),
                    unchanged: true,
                },
                focus_lost: true,
            }
        );
        assert!(host.pauses.is_empty());
    }

    #[test]
    fn poll_readback_guarded_keeps_partial_progress_when_focus_is_lost() {
        let before = ReadbackValue::Complete(String::new());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([
            (before.clone(), Duration::from_millis(2)),
            (
                ReadbackValue::Complete("wx".into()),
                Duration::from_millis(2),
            ),
            // Would confirm, but focus is gone before this read.
            (
                ReadbackValue::Complete("wxy".into()),
                Duration::from_millis(2),
            ),
        ]);
        host.focus = VecDeque::from([
            (true, Duration::from_millis(1)),
            (false, Duration::from_millis(1)),
        ]);

        let out = poll_readback_guarded("wxy", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Mismatch {
                    seen: "wx".into(),
                    unchanged: false,
                },
                focus_lost: true,
            }
        );
        assert_eq!(host.read_calls, 2);
        assert_eq!(host.focus_calls, 2);
        assert_eq!(host.pauses, vec![Duration::from_millis(197)]);
    }

    #[test]
    fn poll_readback_guarded_reports_mismatch_when_focus_held_until_budget() {
        let before = ReadbackValue::Complete("base:A0-".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(30));
        host.reads = VecDeque::from([
            (before.clone(), Duration::from_millis(2)),
            (before.clone(), Duration::from_millis(5)),
        ]);
        host.focus = VecDeque::from([(true, Duration::from_millis(1))]);

        let out = poll_readback_guarded("S1-", &before, &mut host);
        assert_eq!(
            out,
            GuardedReadback {
                verdict: ReadbackVerdict::Mismatch {
                    seen: "base:A0-".into(),
                    unchanged: true,
                },
                focus_lost: false,
            }
        );
    }

    #[test]
    fn poll_readback_guarded_stops_on_unavailable_and_skips_unsupported_text() {
        let before = ReadbackValue::Complete("base".into());
        let mut host = FakeReadbackHost::new(Duration::from_millis(200));
        host.reads = VecDeque::from([(ReadbackValue::Unavailable, Duration::from_millis(1))]);
        assert_eq!(
            poll_readback_guarded("x", &before, &mut host),
            GuardedReadback {
                verdict: ReadbackVerdict::Unverifiable,
                focus_lost: false,
            }
        );
        assert_eq!(host.focus_calls, 0);
        assert!(host.pauses.is_empty());

        let mut skipped = FakeReadbackHost::new(Duration::from_millis(200));
        assert_eq!(
            poll_readback_guarded("hi\n", &before, &mut skipped),
            GuardedReadback {
                verdict: ReadbackVerdict::Unverifiable,
                focus_lost: false,
            }
        );
        assert_eq!(skipped.read_calls, 0);
    }
}
