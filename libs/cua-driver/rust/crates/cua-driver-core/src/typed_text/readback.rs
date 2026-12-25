// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One verdict from a complete or partial read of the field after typing, and
//! the poll that waits for it.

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
pub fn values_agree(wanted: &str, observed: &str) -> bool {
    let wanted = wanted.trim();
    let observed = observed.trim();
    if wanted == observed {
        return true;
    }
    match (wanted.parse::<f64>(), observed.parse::<f64>()) {
        (Ok(a), Ok(b)) => (a - b).abs() <= 1e-6 * a.abs().max(1.0),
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

/// Poll `read` until the write is confirmed, becomes unreadable, or `budget`
/// elapses.
///
/// A confirming read or `ReadbackValue::Unavailable` returns on the first
/// iteration with no sleep. Only a non-confirming readable value (such as an
/// async Gecko/e10s write still in flight, or a silent drop) retries until
/// `budget`.
pub async fn poll_readback<F, Fut>(
    text: &str,
    before: &ReadbackValue,
    budget: Duration,
    interval: Duration,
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
        if now >= deadline || interval.is_zero() {
            return verdict;
        }
        tokio::time::sleep(interval.min(deadline - now)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let interval = Duration::from_millis(5);

        // Synchronous confirm: single read.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let verdict = poll_readback("hello", &before, budget, interval, move || {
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
        let verdict = poll_readback("secret", &before, budget, interval, move || {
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
        let verdict = poll_readback("hello", &before, budget, interval, move || {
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
            Duration::from_millis(5),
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
        let verdict = poll_readback("   ", &before, budget, interval, move || {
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
        let verdict = poll_readback("ok", &before, budget, interval, || {
            read_borrowed("entry", &expected, &counter, None, true)
        })
        .await;
        assert_eq!(verdict, ReadbackVerdict::Confirmed { seen: "ok".into() });
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn values_agree_is_numeric_aware() {
        assert!(values_agree("40", "40.0"));
        assert!(values_agree("40", " 40 "));
        assert!(values_agree("abc", "abc"));
        assert!(!values_agree("40", "41"));
        assert!(!values_agree("40", "forty"));
    }
}
