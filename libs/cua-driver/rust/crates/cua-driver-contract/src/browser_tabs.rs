// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser chrome exposed through the native accessibility API of one window.

use crate::{ToolInput, ToolOutput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct BrowserWindowTabsInput {
    /// Process ID of the application that owns this window.
    #[schemars(range(min = 1, max = 4294967295_u64))]
    pub pid: u32,
    /// Native window ID from list_windows for this process.
    #[schemars(range(min = 1))]
    pub window_id: u64,
}

impl ToolInput for BrowserWindowTabsInput {
    const TOOL_NAME: &'static str = "browser_window_tabs";

    fn validate(&self) -> Result<(), String> {
        if self.pid == 0 || self.window_id == 0 {
            return Err("browser tabs require positive process and window IDs".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct SelectBrowserTabInput {
    /// Process ID of the application that owns this window.
    #[schemars(range(min = 1, max = 4294967295_u64))]
    pub pid: u32,
    /// Native window ID from list_windows for this process.
    #[schemars(range(min = 1))]
    pub window_id: u64,
    /// Opaque native tab reference from browser_window_tabs in this session and window.
    #[schemars(length(min = 1, max = 128))]
    pub tab_ref: String,
}

impl ToolInput for SelectBrowserTabInput {
    const TOOL_NAME: &'static str = "select_browser_tab";

    fn validate(&self) -> Result<(), String> {
        BrowserWindowTabsInput {
            pid: self.pid,
            window_id: self.window_id,
        }
        .validate()?;
        if self.tab_ref.trim().is_empty() || self.tab_ref.len() > 128 {
            return Err("select_browser_tab requires a native tab reference".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum BrowserEngineFamily {
    Chromium,
    Gecko,
    Webkit,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum BrowserTabsStatus {
    Available,
    NotBrowser,
    Private,
    /// Accessibility could not establish the tab strip and window privacy.
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct BrowserTab {
    pub tab_ref: String,
    pub title: Option<String>,
    /// Null when the native provider does not expose selection.
    pub active: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct BrowserPage {
    pub title: Option<String>,
    pub host: Option<String>,
    /// Sanitized HTTP(S) origin. Never contains credentials, path, query or fragment.
    pub url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct BrowserWindowTabs {
    pub pid: u32,
    pub window_id: u64,
    pub is_browser: bool,
    /// Stable product name, independent of release channel or operating system.
    pub product: Option<String>,
    pub family: BrowserEngineFamily,
    pub status: BrowserTabsStatus,
    /// Null for non-browsers and when privacy could not be established.
    pub is_private: Option<bool>,
    pub tabs: Vec<BrowserTab>,
    pub active_tab_ref: Option<String>,
    pub page: Option<BrowserPage>,
}

impl ToolOutput for BrowserWindowTabs {
    fn validate(&self) -> Result<(), String> {
        use BrowserTabsStatus::*;
        BrowserWindowTabsInput {
            pid: self.pid,
            window_id: self.window_id,
        }
        .validate()?;
        let expected_privacy = match self.status {
            Available => Some(false),
            Private => Some(true),
            Unknown | NotBrowser => None,
        };
        if self.is_private != expected_privacy
            || self.is_browser != (self.status != NotBrowser)
            || self.is_browser != self.product.is_some()
            || self.is_browser != (self.family != BrowserEngineFamily::Unknown)
        {
            return Err("inconsistent browser window classification".into());
        }
        if self.status != Available
            && (!self.tabs.is_empty() || self.active_tab_ref.is_some() || self.page.is_some())
        {
            return Err("unavailable browser window contains tab or page metadata".into());
        }
        let mut refs = std::collections::HashSet::new();
        if self.status == Available && self.tabs.is_empty()
            || self.page.is_some() && self.active_tab_ref.is_none()
            || self.tabs.iter().any(|t| {
                t.tab_ref.trim().is_empty() || t.tab_ref.len() > 128 || !refs.insert(&t.tab_ref)
            })
        {
            return Err("inconsistent browser tab strip".into());
        }
        let mut active = self.tabs.iter().filter(|tab| tab.active == Some(true));
        if active.next().map(|tab| &tab.tab_ref) != self.active_tab_ref.as_ref()
            || active.next().is_some()
        {
            return Err("inconsistent native tab selection".into());
        }
        Ok(())
    }
}

/// Returned only after native selection state confirms the requested tab.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct BrowserTabSelection {
    pub pid: u32,
    pub window_id: u64,
    pub tab_ref: String,
}

impl ToolOutput for BrowserTabSelection {
    fn validate(&self) -> Result<(), String> {
        SelectBrowserTabInput {
            pid: self.pid,
            window_id: self.window_id,
            tab_ref: self.tab_ref.clone(),
        }
        .validate()
    }
}
