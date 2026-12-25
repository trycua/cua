// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the ordered event stream says about each attached page: its document
//! generation, whether it is still loading, and any open JavaScript dialog.

use super::cdp_ws::CdpEvent;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::{timeout_at, Instant};

const SETTLE: Duration = Duration::from_secs(4);

/// An open dialog. Its message and URL are not kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    pub id: u64,
    pub kind: String,
}

#[derive(Default)]
pub(super) struct Pages {
    pages: Mutex<HashMap<String, Page>>,
    changed: Notify,
}

#[derive(Default)]
struct Page {
    session: String,
    frame: String,
    nav_epoch: u64,
    /// Set while the main document is loading. Redirects share one budget.
    loading: Option<Instant>,
    dialog: Option<Dialog>,
    dialogs: u64,
    commands: Arc<AsyncMutex<()>>,
}

impl Page {
    fn update(&mut self, method: &str, p: &Value) -> bool {
        let main = p["frameId"].as_str() == Some(&self.frame);
        let deadline = || Some(Instant::now() + SETTLE);
        match method {
            "Page.frameRequestedNavigation" if main && p["disposition"] == "currentTab" => {
                self.loading = self.loading.or_else(deadline);
            }
            "Page.frameStartedNavigating" | "Page.frameStartedLoading" if main => {
                self.loading = self.loading.or_else(deadline);
            }
            "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                self.frame = p["frame"]["id"].as_str().unwrap_or_default().to_owned();
                self.nav_epoch += 1;
                self.loading = if p["type"] == "BackForwardCacheRestore" {
                    None
                } else {
                    self.loading.or_else(deadline)
                };
            }
            "Page.navigatedWithinDocument" if main => {
                self.nav_epoch += 1;
                self.loading = None;
            }
            "Page.frameStoppedLoading" if main => self.loading = None,
            "Page.domContentEventFired" => self.loading = None,
            "Page.javascriptDialogOpening" => {
                self.dialogs += 1;
                self.dialog = Some(Dialog {
                    id: self.dialogs,
                    kind: p["type"].as_str().unwrap_or("other").to_owned(),
                });
            }
            "Page.javascriptDialogClosed" => self.dialog = None,
            _ => return false,
        }
        true
    }
}

impl Pages {
    fn with<T>(&self, target: &str, read: impl FnOnce(&mut Page) -> T) -> Option<T> {
        self.pages.lock().unwrap().get_mut(target).map(read)
    }

    pub fn register(&self, target: &str, session: &str) {
        let page = Page {
            session: session.to_owned(),
            // Chromium uses the top frame id as the page target id.
            frame: target.to_owned(),
            ..Default::default()
        };
        self.pages.lock().unwrap().insert(target.to_owned(), page);
    }

    pub fn session(&self, target: &str) -> Option<String> {
        self.with(target, |page| page.session.clone())
    }

    pub fn epoch(&self, target: &str) -> Option<u64> {
        self.with(target, |page| page.nav_epoch)
    }

    /// Serializes commands to one page, whichever caller sent them.
    pub fn commands(&self, target: &str) -> Arc<AsyncMutex<()>> {
        self.with(target, |page| page.commands.clone())
            .unwrap_or_default()
    }

    pub fn dialog(&self, target: &str) -> Option<Dialog> {
        self.with(target, |page| page.dialog.clone())?
    }

    /// A handled dialog closes before its event may arrive.
    pub fn dialog_handled(&self, target: &str, id: u64) {
        self.with(target, |page| {
            page.dialog.take_if(|open| open.id == id);
        });
    }

    pub fn clear(&self) {
        self.pages.lock().unwrap().clear();
        self.changed.notify_waiters();
    }

    pub fn event(&self, event: &CdpEvent) {
        let mut pages = self.pages.lock().unwrap();
        let changed = match (&event.session_id, event.method.as_str()) {
            (None, "Target.detachedFromTarget") => {
                let before = pages.len();
                pages.retain(|_, page| event.params["sessionId"] != page.session.as_str());
                pages.len() != before
            }
            (None, _) => false,
            (Some(session), method) => pages
                .values_mut()
                .find(|page| page.session == *session)
                .is_some_and(|page| page.update(method, &event.params)),
        };
        if changed {
            self.changed.notify_waiters();
        }
    }

    pub async fn dialog_opened(&self, target: &str) -> Dialog {
        loop {
            let changed = self.changed.notified();
            if let Some(dialog) = self.dialog(target) {
                return dialog;
            }
            changed.await;
        }
    }

    /// Wait while the main document is loading, then return its generation.
    /// After a command lost its document, `interrupted_at` is the generation
    /// it ran in and a new one is awaited.
    pub async fn settled(&self, target: &str, interrupted_at: Option<u64>) -> Option<u64> {
        let end = Instant::now() + SETTLE;
        loop {
            // Registered before the check, so no change between them is lost.
            let changed = self.changed.notified();
            let (epoch, loading, blocked) = self.with(target, |page| {
                (page.nav_epoch, page.loading, page.dialog.is_some())
            })?;
            let until = match loading {
                _ if blocked => return Some(epoch),
                Some(deadline) => end.min(deadline),
                None if interrupted_at == Some(epoch) => end,
                None => return Some(epoch),
            };
            if timeout_at(until, changed).await.is_err() {
                return self.epoch(target);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pages() -> Pages {
        let pages = Pages::default();
        pages.register("t", "s");
        pages
    }

    fn event(pages: &Pages, method: &str, params: Value) {
        pages.event(&CdpEvent {
            method: method.into(),
            session_id: Some("s".into()),
            params,
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_waits_for_the_main_document_but_not_for_a_frame() {
        let pages = pages();
        event(
            &pages,
            "Page.frameStartedLoading",
            json!({"frameId":"child"}),
        );
        assert_eq!(pages.settled("t", None).await, Some(0));
        let start = Instant::now();
        event(&pages, "Page.frameStartedLoading", json!({"frameId":"t"}));
        // A page that never finishes loading costs a bounded wait.
        assert_eq!(pages.settled("t", None).await, Some(0));
        assert_eq!(start.elapsed(), SETTLE);
        event(&pages, "Page.frameNavigated", json!({"frame":{"id":"t"}}));
        event(&pages, "Page.domContentEventFired", json!({}));
        assert_eq!(pages.settled("t", Some(0)).await, Some(1));
        assert_eq!(start.elapsed(), SETTLE);
    }

    #[tokio::test]
    async fn a_dialog_ends_every_wait_until_it_closes() {
        let pages = pages();
        event(&pages, "Page.frameStartedLoading", json!({"frameId":"t"}));
        event(
            &pages,
            "Page.javascriptDialogOpening",
            json!({"type":"alert"}),
        );
        assert_eq!(pages.settled("t", None).await, Some(0));
        let open = pages.dialog_opened("t").await;
        assert_eq!((open.id, open.kind.as_str()), (1, "alert"));
        event(&pages, "Page.javascriptDialogClosed", json!({}));
        event(
            &pages,
            "Page.javascriptDialogOpening",
            json!({"type":"prompt"}),
        );
        // Answering the first dialog must not hide the second.
        pages.dialog_handled("t", open.id);
        assert_eq!(pages.dialog("t").unwrap().kind, "prompt");
    }

    #[tokio::test]
    async fn a_detached_page_is_forgotten() {
        let pages = pages();
        pages.event(&CdpEvent {
            method: "Target.detachedFromTarget".into(),
            session_id: None,
            params: json!({"sessionId":"s"}),
        });
        assert_eq!(pages.session("t"), None);
        assert_eq!(pages.settled("t", Some(0)).await, None);
    }
}
