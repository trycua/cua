// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one-time warm-up of a platform's capture subsystem: at most one probe
//! at a time, retried after a failure, done for good once a capture worked.

use crate::health_report::CaptureReadiness;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

enum Warmup {
    Cold {
        reason: String,
        warmup_ms: Option<u64>,
    },
    Warming,
    Ready {
        warmup_ms: u64,
    },
}

/// Process-wide warm-up state. A real capture may report it ready too.
pub struct CaptureWarmup {
    /// `None` until the first warm-up starts.
    state: Mutex<Option<Warmup>>,
}

impl CaptureWarmup {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Warmup>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What a health report says. Never starts a probe.
    pub fn readiness(&self) -> CaptureReadiness {
        let (reason, warmup_ms) = match &*self.lock() {
            Some(Warmup::Ready { warmup_ms }) => (None, Some(*warmup_ms)),
            Some(Warmup::Warming) => (Some("warming".into()), None),
            Some(Warmup::Cold { reason, warmup_ms }) => (Some(reason.clone()), *warmup_ms),
            None => (Some("not_started".into()), None),
        };
        CaptureReadiness {
            ready: reason.is_none(),
            reason,
            warmup_ms,
        }
    }

    /// A capture completed after `warmup_ms`. The first one counts.
    pub fn mark_ready(&self, warmup_ms: u64) {
        self.finish(Warmup::Ready { warmup_ms });
    }

    fn finish(&self, next: Warmup) {
        let mut state = self.lock();
        if !matches!(*state, Some(Warmup::Ready { .. })) {
            *state = Some(next);
        }
    }

    fn fail(&self, reason: impl Into<String>, warmup_ms: Option<u64>) {
        let reason = reason.into();
        self.finish(Warmup::Cold { reason, warmup_ms });
    }

    /// Warm up on a new thread, unless a warm-up runs or one succeeded.
    /// `blocked` names what must be granted first, so the probe never raises a
    /// prompt. `probe` answers whether it got a frame, or why it could not
    /// tell. Returns whether a thread was started.
    pub fn start(
        &'static self,
        thread_name: &str,
        blocked: impl FnOnce() -> Option<&'static str> + Send + 'static,
        probe: impl FnOnce() -> Result<bool, &'static str> + Send + 'static,
    ) -> bool {
        {
            let mut state = self.lock();
            if matches!(*state, Some(Warmup::Warming | Warmup::Ready { .. })) {
                return false;
            }
            *state = Some(Warmup::Warming);
        }
        let spawned = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let run = std::panic::AssertUnwindSafe(|| self.run(blocked, probe));
                if std::panic::catch_unwind(run).is_err() {
                    self.fail("warmup_panicked", None);
                }
            });
        match spawned {
            Ok(_) => true,
            Err(error) => {
                self.fail(format!("spawn_failed: {error}"), None);
                false
            }
        }
    }

    fn run(
        &self,
        blocked: impl FnOnce() -> Option<&'static str>,
        probe: impl FnOnce() -> Result<bool, &'static str>,
    ) {
        if let Some(reason) = blocked() {
            return self.fail(reason, None);
        }
        let started = Instant::now();
        let outcome = probe();
        let warmup_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let reason = match outcome {
            Ok(true) => {
                tracing::info!(warmup_ms, "screen capture startup warm-up succeeded");
                return self.mark_ready(warmup_ms);
            }
            Ok(false) => "probe_returned_no_frame",
            Err(reason) => reason,
        };
        tracing::warn!(warmup_ms, reason, "screen capture startup warm-up failed");
        self.fail(reason, Some(warmup_ms));
    }
}

impl Default for CaptureWarmup {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn reason(warmup: &CaptureWarmup) -> Option<String> {
        let readiness = warmup.readiness();
        assert_eq!(readiness.ready, readiness.reason.is_none());
        readiness.reason
    }

    #[test]
    fn a_warmup_is_ready_only_after_a_completed_probe() {
        let warmup = CaptureWarmup::new();
        assert_eq!(reason(&warmup).as_deref(), Some("not_started"));
        for missing in ["screen_recording_not_granted", "consent_not_recorded"] {
            warmup.run(|| Some(missing), || panic!("probed without {missing}"));
            assert_eq!(reason(&warmup).as_deref(), Some(missing));
            assert_eq!(warmup.readiness().warmup_ms, None);
        }
        warmup.run(|| None, || Ok(false));
        assert_eq!(reason(&warmup).as_deref(), Some("probe_returned_no_frame"));
        warmup.run(|| None, || Err("probe_timed_out"));
        assert_eq!(reason(&warmup).as_deref(), Some("probe_timed_out"));
        assert!(warmup.readiness().warmup_ms.is_some());
        warmup.run(|| None, || Ok(true));
        assert_eq!(reason(&warmup), None);
        // Neither a later failure nor a slower capture changes a ready one.
        let ready = warmup.readiness();
        warmup.fail("late", None);
        warmup.mark_ready(u64::MAX);
        assert_eq!(warmup.readiness(), ready);
    }

    #[test]
    fn one_probe_runs_at_a_time_and_none_once_ready() {
        static WARMUP: CaptureWarmup = CaptureWarmup::new();
        let settled = || {
            let end = Instant::now() + Duration::from_secs(5);
            while reason(&WARMUP).as_deref() == Some("warming") && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            reason(&WARMUP)
        };
        assert!(WARMUP.start("test-warmup", || None, || panic!("probe died")));
        assert_eq!(settled().as_deref(), Some("warmup_panicked"));

        let (entered, probing) = mpsc::channel();
        let (finish, blocked) = mpsc::channel::<()>();
        let probe = move || {
            let _ = entered.send(());
            let _ = blocked.recv();
            Ok(true)
        };
        assert!(WARMUP.start("test-warmup", || None, probe));
        probing.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(reason(&WARMUP).as_deref(), Some("warming"));
        assert!(!WARMUP.start("test-warmup", || None, || Ok(true)));
        finish.send(()).unwrap();
        assert_eq!(settled(), None);
        assert!(!WARMUP.start("test-warmup", || None, || Ok(false)));
    }
}
