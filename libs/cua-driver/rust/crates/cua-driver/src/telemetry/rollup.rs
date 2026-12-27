// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The local daily rollup: bounded counters on disk, flushed at most once per
//! 24 hours, plus the event budget every outbound event draws from.

use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::store::{
    open_lock_file, read_private_file, write_json_atomic, ROLLUP_FILE_NAME, ROLLUP_LOCK_FILE_NAME,
};
use super::{debug_log, execution_mode};

const ROLLUP_STATE_VERSION: u32 = 1;
pub(super) const DAILY_ROLLUP_INTERVAL_SECS: u64 = 24 * 60 * 60;
pub(super) const DAILY_FLUSH_RETRY_BACKOFF_SECS: u64 = 60 * 60;
pub(super) const DAILY_EVENT_CAP_PER_INSTALL: u32 = 10;
pub(super) const MAX_ROLLUP_MAP_KEYS: usize = 128;
const ROLLUP_LOCK_RETRY_TIMEOUT: Duration = Duration::from_millis(50);
const ROLLUP_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(2);
pub(super) const MAX_ROLLUP_FILE_BYTES: u64 = 64 * 1024;

pub(super) type Counters = BTreeMap<String, u64>;

/// The daily summary's own properties, field for field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct RollupCounts {
    pub cli_commands_total: u64,
    pub cli_errors_total: u64,
    pub cli_commands: Counters,
    pub tool_calls_total: u64,
    pub tool_errors_total: u64,
    pub computer_actions_total: u64,
    pub tool_calls: Counters,
    pub transports: Counters,
    pub modalities: Counters,
    pub sessions_started: u64,
    pub sessions_ended: u64,
    pub sessions_explicit: u64,
    pub sessions_implicit: u64,
    pub mcp_sessions_started: u64,
    pub mcp_clients: Counters,
    pub mcp_startups_total: u64,
    pub mcp_startup_errors: u64,
    pub serve_starts: u64,
    pub update_checks_total: u64,
    pub update_checks_available: u64,
    pub update_checks_unavailable: u64,
}

impl RollupCounts {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Every field, so a new one cannot be left out of flush accounting.
    fn parts(&mut self) -> ([&mut u64; 16], [&mut Counters; 5]) {
        let Self {
            cli_commands_total,
            cli_errors_total,
            cli_commands,
            tool_calls_total,
            tool_errors_total,
            computer_actions_total,
            tool_calls,
            transports,
            modalities,
            sessions_started,
            sessions_ended,
            sessions_explicit,
            sessions_implicit,
            mcp_sessions_started,
            mcp_clients,
            mcp_startups_total,
            mcp_startup_errors,
            serve_starts,
            update_checks_total,
            update_checks_available,
            update_checks_unavailable,
        } = self;
        (
            [
                cli_commands_total,
                cli_errors_total,
                tool_calls_total,
                tool_errors_total,
                computer_actions_total,
                sessions_started,
                sessions_ended,
                sessions_explicit,
                sessions_implicit,
                mcp_sessions_started,
                mcp_startups_total,
                mcp_startup_errors,
                serve_starts,
                update_checks_total,
                update_checks_available,
                update_checks_unavailable,
            ],
            [
                cli_commands,
                tool_calls,
                transports,
                modalities,
                mcp_clients,
            ],
        )
    }

    fn subtract(&mut self, mut flushed: Self) {
        let (totals, maps) = self.parts();
        let (flushed_totals, flushed_maps) = flushed.parts();
        for (total, flushed) in totals.into_iter().zip(flushed_totals) {
            *total = total.saturating_sub(*flushed);
        }
        for (map, flushed) in maps.into_iter().zip(flushed_maps) {
            for (key, amount) in flushed.iter().filter(|(_, amount)| **amount > 0) {
                if let Some(count) = map.get_mut(key) {
                    *count = count.saturating_sub(*amount);
                    if *count == 0 {
                        map.remove(key);
                    }
                }
            }
        }
    }

    pub fn summary_properties(&self, window_duration_secs: u64) -> Value {
        let mut properties = serde_json::to_value(self).expect("rollup counts are serializable");
        properties["window_duration_secs"] = window_duration_secs.into();
        properties["execution_mode"] = execution_mode().into();
        properties
    }
}

pub(super) fn bump(total: &mut u64) {
    *total = total.saturating_add(1);
}

pub(super) fn increment_bounded_map(map: &mut Counters, key: &str, delta: u64) {
    if delta == 0 {
        return;
    }
    if let Some(entry) = map.get_mut(key) {
        *entry = entry.saturating_add(delta);
        return;
    }
    // Reserve one slot for `"other"` so the map never exceeds MAX_ROLLUP_MAP_KEYS.
    let reserved = usize::from(key != "other" && !map.contains_key("other"));
    if map.len() + reserved < MAX_ROLLUP_MAP_KEYS {
        map.insert(key.to_owned(), delta);
        return;
    }
    let mut overflow = delta;
    if !map.contains_key("other") {
        while map.len() >= MAX_ROLLUP_MAP_KEYS {
            if let Some((_, value)) = map.pop_last() {
                overflow = overflow.saturating_add(value);
            }
        }
    }
    let other = map.entry("other".to_owned()).or_default();
    *other = other.saturating_add(overflow);
}

fn clamp_bounded_map(map: &mut Counters) {
    let needs_clamp = map.len() > MAX_ROLLUP_MAP_KEYS
        || (map.len() == MAX_ROLLUP_MAP_KEYS && !map.contains_key("other"))
        || map.values().any(|value| *value == 0);
    if needs_clamp {
        for (key, value) in std::mem::take(map) {
            increment_bounded_map(map, &key, value);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct DailyRollupState {
    pub version: u32,
    pub window_started_epoch_secs: Option<u64>,
    pub last_flush_epoch_secs: Option<u64>,
    pub last_flush_attempt_epoch_secs: Option<u64>,
    pub budget_window_started_epoch_secs: Option<u64>,
    pub budget_events_sent: u32,
    pub counts: RollupCounts,
}

impl Default for DailyRollupState {
    fn default() -> Self {
        Self {
            version: ROLLUP_STATE_VERSION,
            window_started_epoch_secs: None,
            last_flush_epoch_secs: None,
            last_flush_attempt_epoch_secs: None,
            budget_window_started_epoch_secs: None,
            budget_events_sent: 0,
            counts: RollupCounts::default(),
        }
    }
}

/// Counts claimed for one delivery attempt.
pub(super) struct PendingRollupFlush {
    pub counts: RollupCounts,
    pub window_duration_secs: u64,
}

impl DailyRollupState {
    fn budget_window_open(&self, now: u64) -> bool {
        self.budget_window_started_epoch_secs
            .is_some_and(|started| now.saturating_sub(started) < DAILY_ROLLUP_INTERVAL_SECS)
    }

    fn has_budget(&self, now: u64) -> bool {
        !self.budget_window_open(now) || self.budget_events_sent < DAILY_EVENT_CAP_PER_INSTALL
    }

    fn try_reserve_budget(&mut self, now: u64) -> bool {
        if !self.has_budget(now) {
            return false;
        }
        if !self.budget_window_open(now) {
            self.budget_window_started_epoch_secs = Some(now);
            self.budget_events_sent = 0;
        }
        self.budget_events_sent += 1;
        true
    }

    fn flush_due(&self, now: u64) -> bool {
        let interval_passed = |since: u64| now.saturating_sub(since) >= DAILY_ROLLUP_INTERVAL_SECS;
        // A clock that moved back must not hold the flush for longer than one backoff.
        let backing_off = |attempt: u64| {
            if now >= attempt {
                now - attempt < DAILY_FLUSH_RETRY_BACKOFF_SECS
            } else {
                attempt - now <= DAILY_FLUSH_RETRY_BACKOFF_SECS
            }
        };
        !self.counts.is_empty()
            && self.window_started_epoch_secs.is_some_and(interval_passed)
            && self.last_flush_epoch_secs.is_none_or(interval_passed)
            && !self.last_flush_attempt_epoch_secs.is_some_and(backing_off)
    }
}

pub(super) fn load_rollup_state(home: &Path) -> Result<DailyRollupState, String> {
    let bytes = read_private_file(&home.join(ROLLUP_FILE_NAME), MAX_ROLLUP_FILE_BYTES)?;
    let mut state: DailyRollupState = bytes
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    state.version = ROLLUP_STATE_VERSION;
    for map in state.counts.parts().1 {
        clamp_bounded_map(map);
    }
    Ok(state)
}

pub(super) fn write_rollup_state(home: &Path, state: &DailyRollupState) -> Result<(), String> {
    write_json_atomic(&home.join(ROLLUP_FILE_NAME), state)
}

/// Lock the rollup without ever holding up the caller for long.
fn lock_rollup(home: &Path) -> Result<File, String> {
    let lock = open_lock_file(home, ROLLUP_LOCK_FILE_NAME)?;
    let deadline = std::time::Instant::now() + ROLLUP_LOCK_RETRY_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err("lock busy; skipping update".to_owned());
                }
                std::thread::sleep(left.min(ROLLUP_LOCK_RETRY_INTERVAL));
            }
            Err(TryLockError::Error(error)) => return Err(format!("failed to lock: {error}")),
        }
    }
}

/// Run `edit` on the locked state, and persist the state only when it returns
/// a result. `None` also covers every reason the state was unavailable.
fn edit_state<R>(home: &Path, edit: impl FnOnce(&mut DailyRollupState) -> Option<R>) -> Option<R> {
    let run = || -> Result<Option<R>, String> {
        let _lock = lock_rollup(home)?;
        let mut state = load_rollup_state(home)?;
        let Some(result) = edit(&mut state) else {
            return Ok(None);
        };
        write_rollup_state(home, &state)?;
        Ok(Some(result))
    };
    run()
        .map_err(|error| debug_log(format_args!("telemetry rollup: {error}")))
        .ok()
        .flatten()
}

pub(super) fn has_daily_budget_available(home: &Path, now: u64) -> bool {
    lock_rollup(home)
        .and_then(|_lock| load_rollup_state(home))
        .is_ok_and(|state| state.has_budget(now))
}

pub(super) fn reserve_daily_budget(home: &Path, now: u64) -> bool {
    edit_state(home, |state| state.try_reserve_budget(now).then_some(())).is_some()
}

pub(super) fn update_rollup_and_claim_flush(
    home: &Path,
    now: u64,
    mutate: impl FnOnce(&mut RollupCounts),
) -> Option<PendingRollupFlush> {
    edit_state(home, |state| {
        mutate(&mut state.counts);
        if !state.counts.is_empty() {
            state.window_started_epoch_secs.get_or_insert(now);
        }
        // Keep counts and last_flush_epoch_secs intact until HTTP 2xx confirms
        // delivery so cli::exit or shutdown timeouts never drop accumulated data.
        let claimed = state.flush_due(now) && state.try_reserve_budget(now);
        Some(claimed.then(|| {
            state.last_flush_attempt_epoch_secs = Some(now);
            PendingRollupFlush {
                counts: state.counts.clone(),
                window_duration_secs: state
                    .window_started_epoch_secs
                    .map_or(0, |started| now.saturating_sub(started)),
            }
        }))
    })
    .flatten()
}

pub(super) fn commit_rollup_flush(home: &Path, pending: &PendingRollupFlush, attempt_now: u64) {
    edit_state(home, |state| {
        // Ignore stale or duplicate confirmations (for example after reset-id
        // or after a later retry attempt claimed a superset of counts).
        if state.last_flush_attempt_epoch_secs != Some(attempt_now) {
            return None;
        }
        state.counts.subtract(pending.counts.clone());
        state.last_flush_epoch_secs = Some(attempt_now);
        state.last_flush_attempt_epoch_secs = None;
        state.window_started_epoch_secs = (!state.counts.is_empty()).then_some(attempt_now);
        Some(())
    });
}
