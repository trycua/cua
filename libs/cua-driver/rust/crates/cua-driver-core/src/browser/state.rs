// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One projection of the WebSocket's ordered events. Only the Page session
//! registered for a proven tab can change its document or dialog. Events
//! never grant access to a target, including a newly announced child frame.

use super::cdp_ws::{CdpConnection, CdpDialogState, CdpEvent, CdpMethodPolicy};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, OnceCell};
use tokio::time::{timeout_at, Instant};

const SETTLE: Duration = Duration::from_secs(4);

#[derive(Default)]
pub(super) struct BrowserState {
    inner: Mutex<Inner>,
    changed: Notify,
    discovery: OnceCell<()>,
}

#[derive(Default)]
struct Inner {
    pages: HashMap<String, Page>,
    dialogs: HashMap<String, CdpDialogState>,
    next_dialog: u64,
}

#[derive(Default)]
struct Page {
    session: String,
    events: Arc<OnceCell<()>>,
    frame: String,
    loader: Option<String>,
    context: Option<i64>,
    nav_epoch: u64,
    deadline: Option<Instant>,
}

impl Page {
    fn started(&mut self) {
        // Redirects share a single budget. A timed-out stream cannot hold
        // each subsequent observation for another four seconds.
        self.deadline.get_or_insert_with(|| Instant::now() + SETTLE);
    }

    fn update(&mut self, method: &str, p: &Value) -> bool {
        let main = p["frameId"].as_str() == Some(&self.frame);
        match method {
            "Page.frameRequestedNavigation" if main && p["disposition"] == "currentTab" => {
                self.started()
            }
            "Page.frameStartedNavigating" | "Page.frameStartedLoading" if main => self.started(),
            "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                let Some(id) = p["frame"]["id"].as_str() else {
                    return false;
                };
                self.frame = id.into();
                self.loader = p["frame"]["loaderId"].as_str().map(str::to_owned);
                self.nav_epoch += 1;
                self.started();
                if p["type"] == "BackForwardCacheRestore" {
                    self.deadline = None;
                }
            }
            "Page.navigatedWithinDocument" if main => {
                self.nav_epoch += 1;
                self.deadline = None;
            }
            "Page.lifecycleEvent" if main => {
                let loader = p["loaderId"].as_str();
                match p["name"].as_str() {
                    Some("init") => {
                        self.loader = loader.map(str::to_owned);
                        self.started();
                    }
                    Some("DOMContentLoaded" | "load") if loader == self.loader.as_deref() => {
                        self.deadline = None
                    }
                    _ => return false,
                }
            }
            "Page.frameStoppedLoading" if main => self.deadline = None,
            "Page.domContentEventFired" => self.deadline = None,
            "Runtime.executionContextCreated" => {
                let ctx = &p["context"];
                if ctx["auxData"]["isDefault"] == true && ctx["auxData"]["frameId"] == self.frame {
                    self.context = ctx["id"].as_i64();
                }
                return false;
            }
            "Runtime.executionContextDestroyed"
                if self.context.is_some() && p["executionContextId"].as_i64() == self.context =>
            {
                self.context = None;
                self.started();
            }
            "Runtime.executionContextsCleared" if self.context.take().is_some() => self.started(),
            _ => return false,
        }
        true
    }
}

impl BrowserState {
    pub fn register(&self, session: &str, target: &str) {
        let mut inner = self.inner.lock().unwrap();
        // Chrome uses the top frame id as the page target id. A later
        // top-level frameNavigated event supplies the authoritative id.
        inner.pages.insert(
            target.into(),
            Page {
                session: session.into(),
                frame: target.into(),
                ..Default::default()
            },
        );
        self.changed.notify_waiters();
    }

    pub fn has_page(&self, target: &str) -> bool {
        self.inner.lock().unwrap().pages.contains_key(target)
    }

    pub fn unregister(&self, session: &str, target: Option<&str>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(id) = target {
            if !inner
                .pages
                .get(id)
                .is_some_and(|page| page.session == session)
            {
                return;
            }
        }
        inner.pages.retain(|_, page| page.session != session);
        for dialog in inner
            .dialogs
            .values_mut()
            .filter(|d| d.session_id == session)
        {
            // The dialog still blocks the renderer after its only owner leaves.
            dialog.detached = true;
        }
        self.changed.notify_waiters();
    }

    pub fn close(&self) {
        *self.inner.lock().unwrap() = Inner::default();
        self.changed.notify_waiters();
    }

    pub fn event(&self, event: &CdpEvent) {
        let p = &event.params;
        let method = event.method.as_str();
        if event.session_id.is_none() {
            match method {
                "Target.detachedFromTarget" => {
                    if let Some(session) = p["sessionId"].as_str() {
                        self.unregister(session, None);
                    }
                }
                "Target.targetDestroyed" | "Target.targetCrashed" => {
                    if let Some(target) = p["targetId"].as_str() {
                        let mut inner = self.inner.lock().unwrap();
                        inner.pages.remove(target);
                        inner.dialogs.remove(target);
                        self.changed.notify_waiters();
                    }
                }
                _ => {}
            }
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let Inner {
            pages,
            dialogs,
            next_dialog,
        } = &mut *inner;
        let Some((target, page)) = pages
            .iter_mut()
            .find(|(_, page)| Some(&page.session) == event.session_id.as_ref())
        else {
            return;
        };
        match method {
            "Page.javascriptDialogOpening" => {
                let kind = p["type"]
                    .as_str()
                    .filter(|kind| matches!(*kind, "alert" | "confirm" | "prompt" | "beforeunload"))
                    .unwrap_or("other");
                *next_dialog += 1;
                dialogs.insert(
                    target.clone(),
                    CdpDialogState {
                        generation: *next_dialog,
                        kind: kind.to_owned(),
                        session_id: page.session.clone(),
                        detached: false,
                    },
                );
            }
            "Page.javascriptDialogClosed" => {
                dialogs.remove(target);
            }
            _ if !page.update(method, p) => return,
            _ => {}
        }
        self.changed.notify_waiters();
    }

    pub fn dialog(&self, target: &str) -> Option<CdpDialogState> {
        self.inner.lock().unwrap().dialogs.get(target).cloned()
    }

    pub fn clear_dialog(&self, target: &str, generation: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner
            .dialogs
            .get(target)
            .is_some_and(|d| d.generation == generation)
        {
            inner.dialogs.remove(target);
            self.changed.notify_waiters();
        }
    }

    pub async fn dialog_opened(&self, target: &str) -> CdpDialogState {
        loop {
            let changed = self.changed.notified();
            if let Some(dialog) = self.dialog(target) {
                return dialog;
            }
            changed.await;
        }
    }

    pub async fn enable(&self, conn: &CdpConnection, target: &str) {
        let Some((session, events)) = self
            .inner
            .lock()
            .unwrap()
            .pages
            .get(target)
            .map(|page| (page.session.clone(), page.events.clone()))
        else {
            return;
        };
        events
            .get_or_init(|| async {
                // Page.enable is already active for dialogs. DOMContentLoaded
                // remains available if an older browser lacks lifecycle events.
                let subscribe = |session, method, params| {
                    conn.call_with_timeout(
                        session,
                        method,
                        params,
                        super::engine::DIALOG_SUBSCRIPTION_TIMEOUT,
                    )
                };
                let _ = subscribe(
                    Some(&session),
                    "Page.setLifecycleEventsEnabled",
                    json!({"enabled":true}),
                )
                .await;
                // Existing-profile sockets deliberately prohibit these two
                // instrumentation commands. Page events also cover those tabs.
                if conn.method_policy() == CdpMethodPolicy::Unrestricted {
                    let _ = subscribe(Some(&session), "Runtime.enable", json!({})).await;
                    self.discovery
                        .get_or_init(|| async {
                            let _ = subscribe(
                                None,
                                "Target.setDiscoverTargets",
                                json!({"discover":true}),
                            )
                            .await;
                        })
                        .await;
                }
            })
            .await;
    }

    /// Wait only while the event stream says the main document is changing.
    /// A renderer interruption needs a real commit, never just a lost context.
    pub async fn settled(&self, target: &str, interrupted_at: Option<u64>) -> Option<u64> {
        let end = Instant::now() + SETTLE;
        loop {
            // Register before checking state so a commit between that check
            // and the first poll cannot be lost (notify_waiters, not notify_one).
            let changed = self.changed.notified();
            let (epoch, deadline) = {
                let inner = self.inner.lock().unwrap();
                let page = inner.pages.get(target)?;
                if inner.dialogs.contains_key(target) {
                    return Some(page.nav_epoch);
                }
                (page.nav_epoch, page.deadline)
            };
            let until = match deadline {
                Some(deadline) => end.min(deadline),
                None if interrupted_at == Some(epoch) => end,
                None => return Some(epoch),
            };
            if timeout_at(until, changed).await.is_err() {
                return self
                    .inner
                    .lock()
                    .unwrap()
                    .pages
                    .get(target)
                    .map(|p| p.nav_epoch);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::poll;
    use std::task::Poll;

    fn event(state: &BrowserState, session: Option<&str>, method: &str, params: Value) {
        state.event(&CdpEvent {
            session_id: session.map(str::to_owned),
            method: method.into(),
            params,
        })
    }

    fn page(state: &BrowserState, method: &str, params: Value) {
        event(state, Some("session"), method, params);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_current_top_document_unblocks_the_command() {
        let state = BrowserState::default();
        state.register("session", "main");
        state.register("other", "another-page");
        page(
            &state,
            "Page.frameStartedLoading",
            json!({"frameId":"child"}),
        );
        let start = Instant::now();
        assert_eq!(state.settled("main", None).await, Some(0));
        assert_eq!(Instant::now(), start);
        page(
            &state,
            "Page.frameStartedNavigating",
            json!({"frameId":"main"}),
        );
        let wait = state.settled("main", None);
        tokio::pin!(wait);
        assert_eq!(poll!(&mut wait), Poll::Pending);
        page(
            &state,
            "Page.frameNavigated",
            json!({"frame":{"id":"main","loaderId":"new"}}),
        );
        page(
            &state,
            "Page.frameNavigated",
            json!({"frame":{"id":"child","parentId":"main"}}),
        );
        event(
            &state,
            Some("other"),
            "Page.domContentEventFired",
            json!({}),
        );
        for (frame, loader) in [("child", "new"), ("main", "old")] {
            page(
                &state,
                "Page.lifecycleEvent",
                json!({"frameId":frame, "loaderId":loader,"name":"DOMContentLoaded"}),
            );
        }
        assert_eq!(poll!(&mut wait), Poll::Pending);
        page(
            &state,
            "Page.lifecycleEvent",
            json!({"frameId":"main","loaderId":"new","name":"DOMContentLoaded"}),
        );
        assert_eq!(wait.await, Some(1));
        assert_eq!(Instant::now(), start);
        page(
            &state,
            "Page.navigatedWithinDocument",
            json!({"frameId":"main"}),
        );
        assert_eq!(state.settled("main", None).await, Some(2));
        page(
            &state,
            "Page.frameNavigated",
            json!({"frame":{"id":"main","loaderId":"cached"},"type":"BackForwardCacheRestore"}),
        );
        assert_eq!(state.settled("main", None).await, Some(3));
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_world_requires_commit_evidence_and_has_one_deadline() {
        let state = BrowserState::default();
        state.register("session", "main");
        page(
            &state,
            "Runtime.executionContextCreated",
            json!({"context":{"id":3, "auxData":{"frameId":"main","isDefault":true}}}),
        );
        page(
            &state,
            "Runtime.executionContextDestroyed",
            json!({"executionContextId":8}),
        );
        let start = Instant::now();
        assert_eq!(state.settled("main", None).await, Some(0));
        assert_eq!(start, Instant::now());
        page(
            &state,
            "Runtime.executionContextDestroyed",
            json!({"executionContextId":3}),
        );
        let wait = state.settled("main", Some(0));
        tokio::pin!(wait);
        assert_eq!(poll!(&mut wait), Poll::Pending);
        page(
            &state,
            "Page.frameStoppedLoading",
            json!({"frameId":"main"}),
        );
        assert_eq!(poll!(&mut wait), Poll::Pending);
        page(
            &state,
            "Page.frameNavigated",
            json!({"frame":{"id":"main","loaderId":"live"}}),
        );
        assert_eq!(wait.await, Some(1));
        assert_eq!(start.elapsed(), SETTLE);
        assert_eq!(state.settled("main", None).await, Some(1));
        assert_eq!(start.elapsed(), SETTLE);
    }

    #[tokio::test(start_paused = true)]
    async fn destruction_detach_close_and_dialog_wake_waiters_without_replay() {
        for (method, params) in [
            ("Target.targetDestroyed", json!({"targetId":"main"})),
            ("Target.targetCrashed", json!({"targetId":"main"})),
            ("Target.detachedFromTarget", json!({"sessionId":"session"})),
            ("disconnect", Value::Null),
        ] {
            let state = BrowserState::default();
            let start = Instant::now();
            state.register("session", "main");
            let wait = state.settled("main", Some(0));
            tokio::pin!(wait);
            assert_eq!(poll!(&mut wait), Poll::Pending);
            event(
                &state,
                Some("wrong-session"),
                "Target.detachedFromTarget",
                json!({"sessionId":"session"}),
            );
            assert_eq!(poll!(&mut wait), Poll::Pending);
            if method == "disconnect" {
                state.close();
            } else {
                event(&state, None, method, params);
            }
            assert_eq!(wait.await, None);
            assert_eq!(start, Instant::now());
        }
        let state = BrowserState::default();
        state.register("session", "main");
        page(
            &state,
            "Page.frameStartedLoading",
            json!({"frameId":"main"}),
        );
        let dialog = state.dialog_opened("main");
        let wait = state.settled("main", None);
        tokio::pin!(dialog, wait);
        assert_eq!(poll!(&mut dialog), Poll::Pending);
        assert_eq!(poll!(&mut wait), Poll::Pending);
        page(
            &state,
            "Page.javascriptDialogOpening",
            json!({"type":"prompt"}),
        );
        assert_eq!(dialog.await.kind, "prompt");
        assert_eq!(wait.await, Some(0));
    }
}
