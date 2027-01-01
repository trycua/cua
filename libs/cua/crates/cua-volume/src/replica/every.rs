// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Work the tick loop does once per period, the first time at once.

use std::time::{Duration, Instant};

/// Says when periodic work is due.
///
/// "Never done" is its own state, not a made-up time in the past: on Windows
/// an `Instant` cannot be earlier than the machine's start, so subtracting an
/// hour from one panics during the first hour after a boot.
#[derive(Debug)]
pub(super) struct Every {
    period: Duration,
    last: Option<Instant>,
}

impl Every {
    pub(super) fn new(period: Duration) -> Every {
        Every { period, last: None }
    }

    /// Whether the work is due at `now`. If it is, the next period starts.
    pub(super) fn due(&mut self, now: Instant) -> bool {
        let due = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= self.period);
        if due {
            self.last = Some(now);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The earliest instant this platform can express: on Windows the
    /// machine's start, elsewhere far before it.
    fn clock_start() -> Instant {
        let mut at = Instant::now();
        let mut step = Duration::from_secs(u64::MAX / 2);
        while !step.is_zero() {
            match at.checked_sub(step) {
                Some(earlier) => at = earlier,
                None => step /= 2,
            }
        }
        at
    }

    #[test]
    fn work_is_due_at_once_on_a_machine_that_just_started() {
        let boot = clock_start();
        assert_eq!(boot.checked_sub(Duration::from_secs(1)), None);
        let mut every = Every::new(Duration::from_secs(60));
        assert!(every.due(boot));
        assert!(!every.due(boot + Duration::from_secs(59)));
        assert!(every.due(boot + Duration::from_secs(60)));
    }

    #[test]
    fn each_period_starts_when_the_work_was_last_due() {
        let t = Instant::now();
        let mut every = Every::new(Duration::from_secs(2));
        assert!(every.due(t));
        assert!(every.due(t + Duration::from_secs(3)));
        assert!(!every.due(t + Duration::from_secs(4)));
        assert!(every.due(t + Duration::from_secs(5)));
    }
}
