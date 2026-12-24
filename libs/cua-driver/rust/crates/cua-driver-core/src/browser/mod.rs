// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session-scoped browser preparation, native window binding and tab CDP.
//!
//! A bind proves native ownership and correlates the window with a browser
//! endpoint. Only an exact binding can send commands, and every dispatch
//! revalidates the proof. The WebSocket projects ordered events into
//! [`state::BrowserState`] without granting access to new targets.

pub mod access;
mod adapter_support;
pub mod binding;
pub mod cdp_ws;
pub mod consent;
pub mod engine;
mod grant;
mod keyed_gates;
pub mod listeners;
pub mod managed_policy;
#[cfg(test)]
pub(crate) mod mock_cdp;
pub mod platform;
mod prepare;
pub mod profile;
mod reconnect;
pub mod refusal;
pub mod setup;
mod setup_descriptor;
mod state;
pub mod store;
pub mod tools;
pub mod types;
#[cfg(test)]
mod v2_tests;

pub use adapter_support::{
    absolute_profile, fetch_json_version_ws_url, has_process_type, is_electron_app_layout,
    is_firefox, loopback_websocket_port, node_inspector_ws_url, parse_devtools_active_port,
    unique_profile, user_data_dir_arguments,
};
pub use engine::BrowserEngine;
pub use platform::{
    BrowserConsentOutcome, BrowserConsentRequest, BrowserForegroundWatch, BrowserPlatform,
    ExistingProfileSetupOutcome, ExistingProfileSetupRequest, IsolatedBrowserProcess,
    IsolatedLaunchForeground, PrepareAction, PrepareAttachment, PrepareAttachmentKind,
    PrepareOutcome, PrepareProfile, PrepareProfileMode, PrepareRequest, PrepareSideEffects,
    PrepareStrategy,
};
pub use refusal::{BrowserRefusal, BrowserRefusalCode};
pub use setup_descriptor::{
    existing_profile_setup_descriptor, BrowserSetupDescriptor, EXISTING_PROFILE_SETUP_READY_TIMEOUT,
};
pub use tools::register_browser_tools;
pub use types::{
    BindingQuality, BrowserClassification, BrowserEngineFamily, BrowserProduct,
    EndpointOwnershipMethod, EndpointOwnershipProof, NativeOwnershipMethod, NativeOwnershipProof,
    NativeTitleShape, NativeWindowInfo, OwnedEndpoint, ProcessFingerprint, Rect,
};

pub(crate) fn session_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": format!(
            "{} Browser targets and tabs belong to the resolved lifecycle session.",
            cua_driver_contract::MULTI_CALL_SESSION_DESCRIPTION
        )
    })
}
