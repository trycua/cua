// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser tools over the DevTools protocol: connect to a browser or start an
//! isolated one, bind a native window to its tabs, and send tab commands.

pub mod access;
pub mod cdp_ws;
mod endpoint;
mod engine;
mod launch;
#[cfg(test)]
mod mock_cdp;
pub mod platform;
pub mod refusal;
mod state;
mod tools;
pub mod types;
#[cfg(test)]
mod v2_tests;
mod view;

pub use endpoint::{
    node_inspector_ws_url, probe_active_port, profile_directory, ActivePortStatus, ACTIVE_PORT,
};
pub use engine::BrowserEngine;
pub use launch::is_valid_isolated_profile_name;
pub use platform::BrowserPlatform;
pub use refusal::{BrowserRefusal, BrowserRefusalCode};
pub use tools::{is_valid_navigation_url, register_browser_tools};
pub use types::{
    is_electron_app_layout, BrowserClassification, BrowserEngineFamily, BrowserProcess,
    BrowserProduct, NativeWindow, ProcessFingerprint, Rect,
};
pub use view::{is_internal_view_params, view_params, MAX_VIEW_QUERY_CHARS};

pub(crate) fn session_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": format!(
            "{} Browser targets and tabs belong to the resolved lifecycle session.",
            cua_driver_contract::MULTI_CALL_SESSION_DESCRIPTION
        )
    })
}
