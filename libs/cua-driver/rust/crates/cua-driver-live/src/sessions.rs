// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Named sessions that outlive a connection, for one-shot CLI calls.
//!
//! `cua-driver apps select 42` and the `cua-driver computer` after it are two
//! processes. Both name the same session, so the second sees the app, the view
//! and the browser the first one left. One connection uses a session at a
//! time; another waits for it. A session ends when stopped or left idle.

use super::{new_session, preview, target, transport::Desktop, Driver, Grant, Live, SdkAdapter};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::time::Instant;

pub const IDLE_TTL: Duration = Duration::from_secs(30 * 60);
pub const MAX_NAME: usize = 128;
const MAX_SESSIONS: usize = 64;

pub(crate) struct Parked {
    pub live: Live,
    pub viewer: preview::Viewer,
    pub desktop: Desktop,
}

struct Entry {
    parked: Arc<tokio::sync::Mutex<Parked>>,
    used: Instant,
}

/// The named sessions of one daemon.
#[derive(Clone)]
pub struct Sessions(Arc<Inner>);

struct Inner {
    entries: Mutex<HashMap<String, Entry>>,
    ttl: Duration,
    sweeping: std::sync::Once,
}

impl Default for Sessions {
    fn default() -> Self {
        Self::with_ttl(IDLE_TTL)
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= MAX_NAME && !name.chars().any(char::is_control)
}

impl Sessions {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self(Arc::new(Inner {
            entries: Mutex::default(),
            ttl,
            sweeping: std::sync::Once::new(),
        }))
    }

    /// The session `name`, new when there is none. The options of the call at
    /// hand always apply, so an earlier call cannot leave more allowed.
    pub(crate) fn open(
        &self,
        sdk: &Arc<SdkAdapter>,
        name: &str,
        grant: Grant,
    ) -> Result<Arc<tokio::sync::Mutex<Parked>>, String> {
        if !valid_name(name) {
            return Err(format!(
                "a session name has 1 to {MAX_NAME} printable bytes"
            ));
        }
        self.sweep_in_background();
        let gone = self.0.expire();
        drop(gone);
        let mut entries = self.0.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(name) {
            entry.used = Instant::now();
            return Ok(entry.parked.clone());
        }
        if entries.len() >= MAX_SESSIONS {
            return Err(format!(
                "{MAX_SESSIONS} sessions are open. Stop one with `cua-driver session stop <name>`"
            ));
        }
        let desktop = Desktop::from_adapter(sdk.clone());
        let mut driver = Driver::new(sdk.driver(), target::Target::unbound(), grant);
        driver.transport = Some(desktop.transport().into());
        let (mut live, viewer) = new_session(driver, false);
        live.named = true;
        let parked = Arc::new(tokio::sync::Mutex::new(Parked {
            live,
            viewer,
            desktop,
        }));
        entries.insert(
            name.to_owned(),
            Entry {
                parked: parked.clone(),
                used: Instant::now(),
            },
        );
        Ok(parked)
    }

    /// Open `name` if it is not open yet.
    pub fn start(&self, sdk: &Arc<SdkAdapter>, name: &str) -> Result<(), String> {
        self.open(sdk, name, Grant::default()).map(drop)
    }

    /// Count the idle time from the end of a call.
    pub(crate) fn touch(&self, name: &str) {
        if let Some(entry) = self.0.entries.lock().unwrap().get_mut(name) {
            entry.used = Instant::now();
        }
    }

    /// End `name`. Returns whether there was one. A call still running on it
    /// finishes first.
    pub async fn stop(&self, name: &str) -> bool {
        let entry = self.0.entries.lock().unwrap().remove(name);
        let Some(entry) = entry else { return false };
        entry.parked.lock().await.live.stop().await;
        true
    }

    /// End every session, before the runtime shuts down.
    pub async fn stop_all(&self) {
        let entries = std::mem::take(&mut *self.0.entries.lock().unwrap());
        for entry in entries.into_values() {
            entry.parked.lock().await.live.stop().await;
        }
    }

    pub fn list(&self) -> Value {
        drop(self.0.expire());
        let entries = self.0.entries.lock().unwrap();
        let mut rows: Vec<_> = entries
            .iter()
            .map(|(name, entry)| {
                let idle = entry.used.elapsed();
                // A session in use is not idle and not ours to look into.
                let selected = match entry.parked.try_lock() {
                    Ok(parked) => json!(super::desktop::selection(&parked.live)),
                    Err(_) => Value::Null,
                };
                json!({"session":name, "selected":selected, "busy":selected.is_null(),
                    "idle_seconds":idle.as_secs(),
                    "expires_in_seconds":self.0.ttl.saturating_sub(idle).as_secs()})
            })
            .collect();
        rows.sort_by_key(|row| row["session"].to_string());
        json!({"sessions":rows})
    }

    fn sweep_in_background(&self) {
        let weak: Weak<Inner> = Arc::downgrade(&self.0);
        let every = (self.0.ttl / 4).clamp(Duration::from_millis(50), Duration::from_secs(60));
        self.0.sweeping.call_once(|| {
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    let Some(inner) = weak.upgrade() else { break };
                    drop(inner.expire());
                }
            });
        });
    }
}

impl Inner {
    /// Take out the sessions left idle. Dropping one closes its views and ends
    /// its transport.
    fn expire(&self) -> Vec<Entry> {
        let mut entries = self.entries.lock().unwrap();
        entries
            .extract_if(|_, entry| {
                entry.used.elapsed() >= self.ttl && entry.parked.try_lock().is_ok()
            })
            .map(|(_, entry)| entry)
            .collect()
    }
}
