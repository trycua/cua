// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A clock that reads real time plus a manual advance only tests move.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Real time plus a manual advance that only tests move, so a test makes
/// time pass (a cache entry expiring, a stream staying open long enough) by
/// advancing it rather than by sleeping past, or racing, a real-time bound.
#[derive(Debug, Clone, Default)]
pub struct Clock(Arc<AtomicU64>);

impl Clock {
    /// Moves this clock (and every clone) forward by `by`.
    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::Relaxed);
    }

    /// Now: `Instant::now()` plus every advance so far.
    pub fn now(&self) -> Instant {
        Instant::now() + Duration::from_millis(self.0.load(Ordering::Relaxed))
    }

    /// Unix seconds: real Unix time plus every advance so far.
    pub fn unix_secs(&self) -> u64 {
        crate::assertion::now_secs().saturating_add(self.0.load(Ordering::Relaxed) / 1000)
    }
}

/// UTC year-month packed as `YYYY * 100 + MM`, so months compare as numbers.
pub fn period_key_of(unix_secs: u64) -> u32 {
    // Howard Hinnant's civil_from_days.
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as u32)
        .saturating_mul(100)
        .saturating_add(month as u32)
}

/// Unix seconds at which the month after `key` starts.
pub fn next_period_start(key: u32) -> u64 {
    let (year, month) = (i64::from(key / 100), i64::from(key % 100));
    let (year, month) = if month >= 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    // Howard Hinnant's days_from_civil, for the first of the month.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).unwrap_or(0) * 86_400
}

/// The [`period_key_of`] key of a `YYYY-MM` text.
pub fn parse_period(text: &str) -> Option<u32> {
    let (year, month) = text.split_once('-')?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(year, 4) || !digits(month, 2) {
        return None;
    }
    let (year, month): (u32, u32) = (year.parse().ok()?, month.parse().ok()?);
    (year >= 1970 && (1..=12).contains(&month)).then_some(year * 100 + month)
}

/// Formats a [`period_key_of`] key as `YYYY-MM`.
pub fn format_period_key(key: u32) -> String {
    format!("{:04}-{:02}", key / 100, key % 100)
}

/// `YYYY-MM` (UTC) of a Unix time.
pub fn period_of(unix_secs: u64) -> String {
    format_period_key(period_key_of(unix_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_ends_where_the_next_one_starts() {
        assert_eq!(next_period_start(202612), 1_798_761_600);
        let mut at = 0;
        for _ in 0..2400 {
            let key = period_key_of(at);
            let next = next_period_start(key);
            assert_eq!(period_key_of(next - 1), key);
            assert_ne!(period_key_of(next), key);
            assert_eq!(parse_period(&format_period_key(key)), Some(key));
            at = next;
        }
        for bad in [
            "", "2027", "2027-13", "2027-00", "27-01", "2027-1", "+027-01",
        ] {
            assert_eq!(parse_period(bad), None, "{bad}");
        }
    }

    #[test]
    fn periods_are_utc_months() {
        assert_eq!(period_of(0), "1970-01");
        assert_eq!(period_key_of(0), 197001);
        assert_eq!(period_of(951_782_400), "2000-02"); // leap day
        assert_eq!(period_of(1_798_761_599), "2026-12"); // 2026-12-31 23:59:59
        assert_eq!(period_of(1_798_761_600), "2027-01"); // 2027-01-01 00:00:00
        assert_eq!(period_key_of(1_798_761_600), 202701);
    }

    #[test]
    fn clock_advances_unix_secs() {
        let c = Clock::default();
        let before = c.unix_secs();
        c.advance(Duration::from_secs(32 * 86_400));
        let after = c.unix_secs();
        assert!(after >= before + 32 * 86_400);
        assert_ne!(period_of(before), period_of(after));
    }
}
