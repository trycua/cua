// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser tools over the DevTools protocol: connect to a browser or start an
//! isolated one, bind a native window to its tabs, and send tab commands.

pub mod cdp;
pub mod grants;
mod observe;
pub mod platform;
mod products;
pub use products::BrowserIdentity;
mod session;
pub mod tabs;
mod tools;
mod view;

pub use cdp::{node_inspector_ws_url, CdpConnection};
pub use platform::*;
pub use session::{
    is_valid_isolated_profile_name, probe_active_port, profile_directory, ActivePortStatus,
    BrowserEngine, BrowserRefusal, BrowserRefusalCode, ACTIVE_PORT,
};
pub use tools::is_valid_navigation_url;
pub(crate) use tools::{definitions, BrowserCommand, TabTarget};
pub use view::{is_internal_view_params, view_params, MAX_VIEW_QUERY_CHARS};

#[cfg(test)]
mod mock_cdp;
#[cfg(test)]
mod v2_tests;
