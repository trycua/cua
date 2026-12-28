// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How long the steps of an action took. One log line when it ends, a warning when it was slow.

use std::time::{Duration, Instant};

const SLOW: Duration = Duration::from_secs(1);

pub(crate) struct Steps {
    action: &'static str,
    target: (u32, Option<u64>),
    foreground: bool,
    started: Instant,
    steps: Vec<(&'static str, u64)>,
}

impl Steps {
    pub(crate) fn start(
        action: &'static str,
        target: (u32, Option<u64>),
        foreground: bool,
    ) -> Self {
        Self {
            action,
            target,
            foreground,
            started: Instant::now(),
            steps: Vec::new(),
        }
    }

    pub(crate) fn started(&self) -> Instant {
        self.started
    }

    /// Count the time since `started` to `step`.
    pub(crate) fn add(&mut self, step: &'static str, started: Instant) {
        self.put(step, started.elapsed().as_millis() as u64);
    }

    pub(crate) fn put(&mut self, step: &'static str, value: u64) {
        self.steps.push((step, value));
    }
}

impl Drop for Steps {
    fn drop(&mut self) {
        let (pid, window) = self.target;
        let total = self.started.elapsed();
        let (action, foreground, steps) = (self.action, self.foreground, &self.steps);
        let total_ms = total.as_millis() as u64;
        if total > SLOW {
            tracing::warn!(pid, ?window, foreground, total_ms, ?steps, "slow {action}");
        } else {
            tracing::debug!(pid, ?window, foreground, total_ms, ?steps, "{action}");
        }
    }
}
