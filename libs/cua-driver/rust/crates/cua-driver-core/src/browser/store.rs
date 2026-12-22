// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opaque browser target and tab ids resolve only in the lifecycle session
//! that bound them. Ending the session drops all its capabilities.

use std::collections::HashMap;
use std::sync::Mutex;

use indexmap::IndexMap;
use uuid::Uuid;

use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::types::{
    BindingQuality, EndpointAccessClass, EndpointTransport, ProcessFingerprint, Rect,
};

#[derive(Debug, Clone)]
pub struct TabRecord {
    pub tab_id: String,
    pub cdp_target_id: String,
    pub title: String,
    pub url: String,
    /// Native-window selection proof captured at bind time. `None` means the
    /// selected tab could not be proven without activating or foregrounding a
    /// page, so the public `active` field must be JSON null.
    pub active: Option<bool>,
    pub generation: u64,
}

/// One bound browser target: the full evidence set captured at bind
/// time, revalidated before every mutation.
#[derive(Debug, Clone)]
pub struct TargetRecord {
    pub target_id: String,
    pub pid: i64,
    pub window_id: u64,
    pub ws_url: String,
    pub endpoint_owner_pid: i64,
    pub endpoint_transport: EndpointTransport,
    pub endpoint_access_class: EndpointAccessClass,
    /// CDP connection generation that minted this capability. Zero denotes
    /// the legacy/non-grant route.
    pub generation: u64,
    /// Internal transport owner that proved an existing-profile grant or a
    /// driver-owned browser lifecycle. The public session remains the target
    /// namespace and is checked independently.
    pub transport_session: Option<String>,
    pub fingerprint: ProcessFingerprint,
    pub native_title: String,
    pub native_bounds: Rect,
    pub cdp_target_id: String,
    /// CDP browser window id, or None for the exact single-page embedded route.
    pub cdp_window_id: Option<i64>,
    pub quality: BindingQuality,
    pub tabs: IndexMap<String, TabRecord>,
}

#[derive(Default)]
struct SessionTargets {
    targets: HashMap<String, TargetRecord>,
}
pub struct BrowserStore {
    inner: Mutex<HashMap<String, SessionTargets>>,
}

impl BrowserStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Mint a target id and insert the record under `session`.
    /// Panics never; the caller has already enforced that `session` is
    /// an explicit (non-default) session.
    pub fn mint_target(&self, session: &str, mut record: TargetRecord) -> String {
        let id = format!("bt-{}", Uuid::new_v4());
        record.target_id = id.clone();
        self.inner
            .lock()
            .unwrap()
            .entry(session.to_owned())
            .or_default()
            .targets
            .insert(id.clone(), record);
        id
    }

    /// A live tab list refresh repeats the full native bind. Keep a capability
    /// only for the same page target in the same proven window and generation.
    /// Normal bind calls still mint independent capabilities.
    pub(super) fn refresh_target(
        &self,
        session: &str,
        id: &str,
        mut fresh: TargetRecord,
    ) -> Result<(), BrowserRefusal> {
        let mut sessions = self.inner.lock().unwrap();
        let prior = sessions
            .get_mut(session)
            .and_then(|s| s.targets.get_mut(id))
            .filter(|old| {
                old.quality == BindingQuality::Exact
                    && fresh.quality == BindingQuality::Exact
                    && old.pid == fresh.pid
                    && old.endpoint_owner_pid == fresh.endpoint_owner_pid
                    && old.fingerprint.matches(&fresh.fingerprint)
                    && old.window_id == fresh.window_id
                    && old.cdp_window_id == fresh.cdp_window_id
                    && old.ws_url == fresh.ws_url
                    && old.endpoint_transport == fresh.endpoint_transport
                    && old.endpoint_access_class == fresh.endpoint_access_class
                    && old.transport_session == fresh.transport_session
                    && old.generation == fresh.generation
            })
            .ok_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserBindingStale,
                    "the original browser binding changed; bind the window again",
                )
            })?;
        let mut old_tabs: HashMap<_, _> = std::mem::take(&mut prior.tabs)
            .into_values()
            .map(|tab| (tab.cdp_target_id.clone(), tab))
            .collect();
        fresh.tabs = fresh
            .tabs
            .into_values()
            .map(|mut tab| {
                if let Some(old) = old_tabs.remove(&tab.cdp_target_id) {
                    tab.tab_id = old.tab_id;
                }
                (tab.tab_id.clone(), tab)
            })
            .collect();
        fresh.target_id = id.into();
        *prior = fresh;
        Ok(())
    }

    /// Mint a fresh tab id.
    pub fn mint_tab_id(&self) -> String {
        format!("tab-{}", Uuid::new_v4())
    }

    /// Look up a target capability. Unknown ids — including ids minted
    /// by a *different* session — refuse with `browser_binding_stale`:
    /// the capability is simply not valid here.
    pub fn get_target(
        &self,
        session: &str,
        target_id: &str,
    ) -> Result<TargetRecord, BrowserRefusal> {
        self.inner
            .lock()
            .unwrap()
            .get(session)
            .and_then(|s| s.targets.get(target_id))
            .cloned()
            .ok_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserBindingStale,
                    format!(
                        "target {target_id} is not a live binding in this session — \
                         re-run get_browser_state with pid + window_id"
                    ),
                )
            })
    }
    /// Drop the whole namespace for an ended session. Wired to
    /// `session::register_session_end_hook` by the engine.
    pub fn remove_session(&self, session: &str) {
        self.inner.lock().unwrap().remove(session);
    }

    /// Invalidate every capability minted for one browser endpoint before a
    /// reconnect generation becomes visible.
    pub fn invalidate_endpoint_generation(&self, pid: i64, generation: u64) -> usize {
        let mut removed = 0;
        for session in self.inner.lock().unwrap().values_mut() {
            let before = session.targets.len();
            session
                .targets
                .retain(|_, target| !(target.pid == pid && target.generation == generation));
            removed += before - session.targets.len();
        }
        removed
    }

    /// Number of live targets in a session (diagnostics/tests).
    pub fn target_count(&self, session: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .get(session)
            .map_or(0, |s| s.targets.len())
    }
}

impl Default for BrowserStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::types::BindingQuality;

    fn record() -> TargetRecord {
        TargetRecord {
            target_id: String::new(),
            pid: 42,
            window_id: 7,
            ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
            endpoint_owner_pid: 42,
            endpoint_transport: EndpointTransport::LegacyJsonVersion,
            endpoint_access_class: EndpointAccessClass::EmbeddedApplication,
            generation: 0,
            transport_session: None,
            fingerprint: ProcessFingerprint {
                pid: 42,
                start_time: Some(1),
                executable: None,
            },
            native_title: "Docs - Chrome".into(),
            native_bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
            cdp_target_id: "CDP1".into(),
            cdp_window_id: Some(11),
            quality: BindingQuality::Exact,
            tabs: IndexMap::new(),
        }
    }

    fn store_with_tab() -> (BrowserStore, String, String) {
        let store = BrowserStore::new();
        let mut target = record();
        let tab_id = store.mint_tab_id();
        target.tabs.insert(
            tab_id.clone(),
            TabRecord {
                tab_id: tab_id.clone(),
                cdp_target_id: "CDP1".into(),
                title: "Example".into(),
                url: "https://example.test".into(),
                active: Some(true),
                generation: 0,
            },
        );
        let id = store.mint_target("sess-a", target);
        (store, id, tab_id)
    }

    #[test]
    fn refreshing_does_not_transfer_capabilities_across_grants_or_tabs() {
        let (store, id, tab) = store_with_tab();
        let original = store.get_target("sess-a", &id).unwrap();
        let mut new_grant = original.clone();
        new_grant.generation += 1;
        let mut new_window = original.clone();
        new_window.window_id += 1;
        for other in [new_grant, new_window] {
            assert!(store.refresh_target("sess-a", &id, other).is_err());
        }
        assert!(store
            .refresh_target("sess-b", &id, original.clone())
            .is_err());
        assert!(store
            .get_target("sess-a", &id)
            .unwrap()
            .tabs
            .contains_key(&tab));
        let mut fresh = record();
        let mut replacement = original.tabs[&tab].clone();
        replacement.tab_id = store.mint_tab_id();
        replacement.cdp_target_id = "another-page".into();
        fresh.tabs.insert(replacement.tab_id.clone(), replacement);
        store.refresh_target("sess-a", &id, fresh).unwrap();
        assert!(!store
            .get_target("sess-a", &id)
            .unwrap()
            .tabs
            .contains_key(&tab));
    }

    #[test]
    fn target_ids_do_not_resolve_in_a_foreign_session() {
        let (store, tid, _) = store_with_tab();
        let err = store.get_target("sess-b", &tid).unwrap_err();
        assert_eq!(err.code, BrowserRefusalCode::BrowserBindingStale);
    }

    #[test]
    fn remove_session_drops_the_whole_namespace() {
        let (store, tid, _) = store_with_tab();
        assert_eq!(store.target_count("sess-a"), 1);
        store.remove_session("sess-a");
        assert_eq!(store.target_count("sess-a"), 0);
        let err = store.get_target("sess-a", &tid).unwrap_err();
        assert_eq!(err.code, BrowserRefusalCode::BrowserBindingStale);
    }

    #[test]
    fn generation_invalidation_is_browser_wide_and_exact() {
        let store = BrowserStore::new();
        let mut old = record();
        old.generation = 1;
        let mut current = record();
        current.generation = 2;
        let mut other_process = record();
        other_process.pid = 99;
        other_process.endpoint_owner_pid = 99;
        other_process.fingerprint.pid = 99;
        other_process.generation = 1;
        store.mint_target("session-a", old);
        store.mint_target("session-b", current);
        store.mint_target("session-c", other_process);

        assert_eq!(store.invalidate_endpoint_generation(42, 1), 1);
        assert_eq!(store.target_count("session-a"), 0);
        assert_eq!(store.target_count("session-b"), 1);
        assert_eq!(store.target_count("session-c"), 1);
    }

    #[test]
    fn minted_ids_are_unique_across_sessions() {
        let store = BrowserStore::new();
        let a = store.mint_target("s1", record());
        let b = store.mint_target("s2", record());
        assert_ne!(a, b, "capability ids must never collide across sessions");
    }
}
