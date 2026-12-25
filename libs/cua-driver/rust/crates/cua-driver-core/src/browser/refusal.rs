// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Refusals the calling agent branches on. They serialize into
//! `structuredContent` as `{"status":"refused","refusal":{code,...}}`.

use crate::protocol::ToolResult;
use serde::Serialize;
use serde_json::{json, Value};

/// The closed, stable set of browser refusal codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserRefusalCode {
    /// Not a browser, or one without CDP.
    BrowserRouteUnavailable,
    /// The browser supports CDP but has no endpoint open.
    BrowserRequiresSetup,
    /// Several browser windows match the native window.
    BrowserBindingAmbiguous,
    /// The browser closed, or the target id is not one of this session's.
    BrowserBindingStale,
    /// The window or process is not the requested browser.
    BrowserWrongTargetRefused,
    /// The tab is unknown or closed.
    BrowserTabNotFound,
    /// The endpoint belongs to another process.
    /// Attaching needs an approval it does not have.
    BrowserConsentRequired,
    /// A person declined the browser's own prompt.
    BrowserConsentRevoked,
    /// A dialog blocks the page.
    BrowserActionUnavailable,
    /// The page left the origins the capability manifest approves.
    BrowserOriginOutsideScope,
    /// The request would bring the browser in front of the user's work.
    BackgroundUnavailable,
}

impl BrowserRefusalCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BrowserRouteUnavailable => "browser_route_unavailable",
            Self::BrowserRequiresSetup => "browser_requires_setup",
            Self::BrowserBindingAmbiguous => "browser_binding_ambiguous",
            Self::BrowserBindingStale => "browser_binding_stale",
            Self::BrowserWrongTargetRefused => "browser_wrong_target_refused",
            Self::BrowserTabNotFound => "browser_tab_not_found",
            Self::BrowserConsentRequired => "browser_consent_required",
            Self::BrowserConsentRevoked => "browser_consent_revoked",
            Self::BrowserActionUnavailable => "browser_action_unavailable",
            Self::BrowserOriginOutsideScope => "browser_origin_outside_scope",
            Self::BackgroundUnavailable => "background_unavailable",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowserRefusal {
    pub code: BrowserRefusalCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl BrowserRefusal {
    pub fn new(code: BrowserRefusalCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn wrong_target(message: impl Into<String>) -> Self {
        Self::new(BrowserRefusalCode::BrowserWrongTargetRefused, message)
    }

    pub fn route_unavailable(message: impl Into<String>) -> Self {
        Self::new(BrowserRefusalCode::BrowserRouteUnavailable, message)
    }

    pub fn binding_stale(message: impl Into<String>) -> Self {
        Self::new(BrowserRefusalCode::BrowserBindingStale, message)
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    /// Not a protocol error: the call ran and its outcome is the refusal.
    pub fn to_tool_result(&self) -> ToolResult {
        ToolResult::text(format!(
            "refused ({}): {}",
            self.code.as_str(),
            self.message
        ))
        .with_structured(json!({"status":"refused", "refusal":self}))
    }
}
