// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native browser chrome, independent of the DevTools session and grants.
//! A native handle never leaves its walk. A later selection resolves the
//! opaque reference against a new, complete walk of the same window.

mod privacy;
pub use privacy::address_field;

use super::{BrowserEngineFamily, BrowserIdentity};
use crate::{
    os::{Os, Refusal, RefusalCode},
    screen_lock::{self, LockScope},
    security_prompt::PromptInput,
    walk_budget::WalkBudget,
    Session,
};
use cua_driver_contract::{
    BrowserTab, BrowserTabSelection, BrowserTabsStatus, BrowserWindowTabs, BrowserWindowTabsInput,
    SelectBrowserTabInput, ToolInput,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{hash_map::DefaultHasher, HashSet},
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Chrome is much smaller than a document. Do not descend into web content
/// to find more tabs. Incomplete walks cannot establish window privacy.
pub const MAX_ELEMENTS: usize = 512;
pub const MAX_DEPTH: usize = 20;
const TIMEOUT: Duration = Duration::from_millis(crate::tool_schema::TIMEOUT_MS_DEFAULT);

pub struct BrowserQuery<'a> {
    pub pid: u32,
    pub window_id: u64,
    pub deadline: Instant,
    scope: Sha256,
    start_time: u64,
    dispatched: &'a AtomicBool,
    browser: BrowserIdentity,
    requested: Option<&'a str>,
    check: &'a dyn Fn() -> Result<(), Refusal>,
}

/// Native observations with the platform's own local handle for each tab.
/// Only a completed scan may be passed to BrowserQuery::resolve.
pub struct TabStrip<T> {
    private: bool,
    qualified_window: bool,
    tabs: Vec<(BrowserTab, T)>,
    address: Option<String>,
    document: Option<String>,
    ambiguous: bool,
}

pub enum TabDecision<T> {
    Report(BrowserReport),
    Select(T),
}

pub enum BrowserReport {
    Window(BrowserWindowTabs),
    Selected(BrowserTabSelection),
}

impl<T> TabStrip<T> {
    /// A missing window label cannot rule out private mode.
    pub fn new(window_label: &str) -> Option<Self> {
        if window_label.trim().is_empty() {
            return None;
        }
        Some(Self {
            private: privacy::private_marker(window_label),
            qualified_window: privacy::qualified_window(window_label),
            tabs: Vec::new(),
            address: None,
            document: None,
            ambiguous: false,
        })
    }

    pub fn note(&mut self, label: &str) {
        self.private |= privacy::private_marker(label);
    }

    pub fn mark_private(&mut self) {
        self.private = true;
    }

    pub fn is_private(&self) -> bool {
        self.private
    }

    /// An address field must be part of the browser's own UI and not an
    /// editable page field or an in-progress address/search draft.
    pub fn address(&mut self, value: String) {
        self.ambiguous |= self.address.replace(value).is_some();
    }

    pub fn document(&mut self, value: String) {
        self.ambiguous |= self.document.replace(value).is_some();
    }

    pub fn tab(
        &mut self,
        query: &BrowserQuery<'_>,
        identity: &impl Hash,
        raw_title: Option<&str>,
        active: Option<bool>,
        element: T,
    ) {
        if let Some(label) = raw_title {
            self.note(label);
        }
        let mut key = DefaultHasher::new();
        identity.hash(&mut key);
        let digest = query
            .scope
            .clone()
            .chain_update(key.finish().to_le_bytes())
            .finalize();
        let tab = BrowserTab {
            tab_ref: format!("tab_{digest:x}"),
            title: raw_title.and_then(privacy::title),
            active,
        };
        self.tabs.push((tab, element));
    }
}

fn unconfirmed() -> Refusal {
    Refusal::uncertain(
        "The browser did not confirm tab selection. Read the strip again before retrying.",
    )
    .reason("browser_tab_selection_unconfirmed")
}

fn unavailable() -> Refusal {
    Refusal::new(
        RefusalCode::FacilityUnavailable,
        "The native browser tab strip could not be verified.",
    )
    .reason("browser_tabs_unavailable")
}

fn empty(
    pid: u32,
    window_id: u64,
    browser: Option<BrowserIdentity>,
    private: bool,
) -> BrowserWindowTabs {
    let status = match (browser, private) {
        (None, _) => BrowserTabsStatus::NotBrowser,
        (_, true) => BrowserTabsStatus::Private,
        _ => BrowserTabsStatus::Unknown,
    };
    BrowserWindowTabs {
        pid,
        window_id,
        is_browser: browser.is_some(),
        product: browser.map(|b| b.product.into()),
        family: browser.map_or(BrowserEngineFamily::Unknown, |b| b.family),
        status,
        is_private: private.then_some(true),
        tabs: Vec::new(),
        active_tab_ref: None,
        page: None,
    }
}

impl BrowserQuery<'_> {
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub fn budget(&self) -> WalkBudget {
        WalkBudget::new(self.remaining().as_millis() as u64, MAX_ELEMENTS)
    }

    pub fn unknown(&self) -> Result<BrowserReport, Refusal> {
        if self.dispatched.load(Ordering::Acquire) {
            return Err(unconfirmed());
        }
        if self.requested.is_some() {
            return Err(unavailable());
        }
        Ok(BrowserReport::Window(empty(
            self.pid,
            self.window_id,
            Some(self.browser),
            false,
        )))
    }

    pub fn resolve<T>(&self, strip: TabStrip<T>) -> Result<TabDecision<T>, Refusal> {
        if strip.private {
            if self.requested.is_some() {
                return Err(Refusal::new(
                    RefusalCode::PermissionDenied,
                    "Cannot select tabs in a private window.",
                )
                .reason("private_browser_window"));
            }
            return Ok(TabDecision::Report(BrowserReport::Window(empty(
                self.pid,
                self.window_id,
                Some(self.browser),
                true,
            ))));
        }
        let mut refs = HashSet::new();
        if strip.qualified_window
            || self.remaining().is_zero()
            || strip.tabs.is_empty()
            || strip.tabs.iter().any(|(t, _)| !refs.insert(&t.tab_ref))
            || strip
                .tabs
                .iter()
                .filter(|(t, _)| t.active == Some(true))
                .count()
                > 1
        {
            return self.unknown().map(TabDecision::Report);
        }
        if let Some(requested) = self.requested {
            let (_, handle) = strip
                .tabs
                .into_iter()
                .find(|(t, _)| t.tab_ref == requested)
                .ok_or_else(|| {
                    Refusal::new(
                        RefusalCode::StaleElementToken,
                        "The tab is no longer present in this window.",
                    )
                    .reason("stale_browser_tab")
                })?;
            return Ok(TabDecision::Select(handle));
        }
        let mut out = empty(self.pid, self.window_id, Some(self.browser), false);
        out.status = BrowserTabsStatus::Available;
        out.is_private = Some(false);
        out.tabs = strip.tabs.into_iter().map(|(tab, _)| tab).collect();
        if let Some(active) = out.tabs.iter().find(|t| t.active == Some(true)) {
            out.active_tab_ref = Some(active.tab_ref.clone());
            let raw = if strip.ambiguous {
                None
            } else {
                strip.document.or(strip.address)
            };
            out.page = privacy::page(active.title.clone(), raw.as_deref());
        }
        Ok(TabDecision::Report(BrowserReport::Window(out)))
    }

    /// Recheck exclusions, window ownership and cancellation immediately
    /// before handing an action to the provider.
    pub fn admit_selection(&self, started: impl FnOnce(u32) -> Option<u64>) -> Result<(), Refusal> {
        (self.check)()?;
        crate::desktop_state::Dispatch::current().admit()?;
        if self.requested.is_none()
            || started(self.pid) != Some(self.start_time)
            || self.remaining().is_zero()
        {
            return Err(unavailable());
        }
        self.dispatched.store(true, Ordering::Release);
        Ok(())
    }

    /// A successful action acknowledgement alone is not proof of selection.
    pub fn confirmed(&self, selected: bool) -> Result<BrowserReport, Refusal> {
        let tab_ref = self
            .requested
            .filter(|_| selected && self.dispatched.load(Ordering::Acquire))
            .ok_or_else(unconfirmed)?;
        Ok(BrowserReport::Selected(BrowserTabSelection {
            pid: self.pid,
            window_id: self.window_id,
            tab_ref: tab_ref.into(),
        }))
    }
}

pub(crate) enum Command {
    Read(BrowserWindowTabsInput),
    Select(SelectBrowserTabInput),
}

impl Command {
    pub(crate) async fn run<B: Os>(
        self,
        session: &Session<B>,
    ) -> Result<crate::protocol::ToolResult, Refusal> {
        let invalid = |e| Refusal::new(RefusalCode::InvalidArguments, e);
        let (pid, window_id, requested) = match self {
            Self::Read(input) => {
                input.validate().map_err(invalid)?;
                (input.pid, input.window_id, None)
            }
            Self::Select(input) => {
                input.validate().map_err(invalid)?;
                (input.pid, input.window_id, Some(input.tab_ref))
            }
        };
        let os = session.os.clone();
        let policy = session.exclusions.clone();
        let generation = session.life.generation.clone();
        let prompt = PromptInput::allowed(session.policy.security_prompts);
        let process = os.processes(pid.into()).await;
        let stamp = process.as_ref().and_then(|p| p.start_time);
        let executable = process.as_ref().and_then(|p| p.executable.clone());
        let dispatched = Arc::new(AtomicBool::new(false));
        let sent = dispatched.clone();
        // A dropped/expired future may leave a blocking OS read in progress.
        // Do not let that late read dispatch a press.
        let alive = Arc::new(());
        let current = Arc::downgrade(&alive);
        let work = crate::desktop_state::spawn_blocking(move || {
            let check = || {
                if let Some(policy) = &policy {
                    policy.verify()?;
                    policy.admit_recipient(&os, Some(pid), Some(window_id))?;
                } else if os.window_owner(window_id) != Some(pid) {
                    return Err(Refusal::new(
                        RefusalCode::WindowPidMismatch,
                        "The process does not own this window.",
                    )
                    .target(pid, window_id));
                }
                os.admit_pid(pid, prompt)?;
                screen_lock::admit(LockScope::TargetBoundInput, &os.lock_state(), None)?;
                if current.upgrade().is_none() {
                    return Err(unavailable());
                }
                Ok(())
            };
            check()?;
            let names = os.app_identifiers(pid, Some(window_id));
            let browser = super::products::native(&names, executable.as_deref());
            let Some(browser) = browser else {
                if requested.is_some() {
                    return Err(unavailable());
                }
                return Ok(BrowserReport::Window(empty(pid, window_id, None, false)));
            };
            let Some(stamp) = stamp else {
                if requested.is_some() {
                    return Err(unavailable());
                }
                return Ok(BrowserReport::Window(empty(
                    pid,
                    window_id,
                    Some(browser),
                    false,
                )));
            };
            let query = BrowserQuery {
                pid,
                window_id,
                browser,
                dispatched: &sent,
                start_time: stamp,
                requested: requested.as_deref(),
                check: &check,
                deadline: Instant::now() + TIMEOUT,
                scope: Sha256::new()
                    .chain_update(generation)
                    .chain_update(pid.to_le_bytes())
                    .chain_update(stamp.to_le_bytes())
                    .chain_update(window_id.to_le_bytes())
                    .chain_update(browser.product),
            };
            let report = os.browser_tabs(&query)?;
            check()?;
            Ok(report)
        });
        let report = tokio::time::timeout(TIMEOUT + Duration::from_millis(500), work)
            .await
            .map_err(|_| {
                if dispatched.load(Ordering::Acquire) {
                    unconfirmed()
                } else {
                    unavailable()
                }
            })?
            .map_err(Refusal::task)??;
        if let Some(process) = process {
            if !session
                .os
                .processes(pid.into())
                .await
                .is_some_and(|p| process.matches(&p))
            {
                return Err(unavailable());
            }
        }
        if let Some(policy) = &session.exclusions {
            policy.verify()?;
        }
        Ok(match report {
            BrowserReport::Window(out) => crate::wire::ambient(out),
            BrowserReport::Selected(out) => crate::wire::ambient(out),
        })
    }
}

impl<B: Os> Session<B> {
    pub async fn browser_window_tabs(
        &self,
        pid: u32,
        window_id: u64,
    ) -> Result<BrowserWindowTabs, crate::Refusal> {
        self.run(BrowserWindowTabsInput { pid, window_id }).await
    }
    pub async fn select_browser_tab(
        &self,
        pid: u32,
        window_id: u64,
        tab_ref: String,
    ) -> Result<BrowserTabSelection, crate::Refusal> {
        self.run(SelectBrowserTabInput {
            pid,
            window_id,
            tab_ref,
        })
        .await
    }
}
