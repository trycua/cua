// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Platform-independent Driver core and dual-era MCP dispatch.
//!
//! Stdio supports legacy initialization and modern per-request negotiation.
//! Protocol metadata does not grant Driver permissions or session ownership.

// `ToolResult` is the tool reply itself: fallible helpers return
// `Result<_, ToolResult>` so an early exit is already the finished response,
// built once per call and handed straight to the caller. clippy's
// result_large_err assumes an error that propagates through hot paths; boxing
// here would churn every adapter's call sites for no runtime gain.
#![allow(clippy::result_large_err)]

use std::sync::atomic::{AtomicBool, Ordering};

pub mod mcp_skills;
pub mod mcp_wire;

pub const RESPONSIBILITY_DISCLAIMED_ENV: &str = "CUA_DRIVER_RS_RESPONSIBILITY_DISCLAIMED";

/// Embedded mode (`CUA_DRIVER_EMBEDDED=1` / `--embedded`): the daemon runs as
/// a direct child of a host app and stays in its TCC responsibility chain —
/// no disclaim re-exec, standalone-app relaunch, or permission prompts.
/// See `Skills/cua-driver/EMBEDDING.md`.
///
/// Caller-controlled, which is safe only because embedded mode strictly
/// REMOVES capability claims; it must never feed into the `driver-daemon`
/// attribution decision (`permission_source` in platform-macos).
pub const EMBEDDED_ENV: &str = "CUA_DRIVER_EMBEDDED";

/// Advisory label for the embedding host's bundle id, echoed in
/// `check_permissions` output. NOT a trust signal — trust comes from the
/// OS responsibility chain.
pub const HOST_BUNDLE_ID_ENV: &str = "CUA_DRIVER_HOST_BUNDLE_ID";

/// Internal embedded-host contract: when set to the exact value `1`, the
/// daemon treats EOF on stdin as proof that its owning host has exited. The
/// Rust SDK sets this only on the directly-spawned `serve` child; MCP proxies
/// continue to use stdin for JSON-RPC and never set it.
pub const PARENT_LIVENESS_STDIN_ENV: &str = "CUA_DRIVER_PARENT_LIVENESS_STDIN";

/// Only the exact value `1` counts — fail-safe for anything else.
pub fn embedded_mode() -> bool {
    is_embedded_sentinel(std::env::var_os(EMBEDDED_ENV).as_deref())
}

/// The [`EMBEDDED_ENV`] rule on an already-read value.
pub fn is_embedded_sentinel(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

static HOST_OWNED_RUNTIME: AtomicBool = AtomicBool::new(false);

/// Say that a host app owns this process without [`embedded_mode`]: the SDK's
/// private worker, whose cleared environment has no marker.
pub fn treat_as_host_owned() {
    HOST_OWNED_RUNTIME.store(true, Ordering::Relaxed);
}

/// Whether what this process does lands under the identity of a host app.
pub fn host_owned_runtime() -> bool {
    embedded_mode() || HOST_OWNED_RUNTIME.load(Ordering::Relaxed)
}

/// Parent-EOF shutdown is valid only for a directly embedded daemon. Requiring
/// both sentinels prevents an ambient variable from changing ordinary
/// standalone or MCP stdin behavior.
pub fn parent_liveness_stdin_enabled() -> bool {
    embedded_mode() && std::env::var_os(PARENT_LIVENESS_STDIN_ENV).is_some_and(|value| value == "1")
}

pub mod accessibility;
pub mod active_context;
pub mod default_apps;
pub use cua_driver_contract::{
    ActiveContext, ActiveContextInput, BrowserEngineFamily, BrowserPage, BrowserTab,
    BrowserTabSelection, BrowserTabsStatus, BrowserWindowTabs, BrowserWindowTabsInput, DefaultApps,
    PreferredApp, PreferredAppSource, ScreenLockInput, ScreenLockState, ScreenLockStatus,
    SelectBrowserTabInput,
};
pub mod action_record;
pub mod action_target;
pub mod agent_cursor;
pub mod app_names;
pub mod background_input;
pub mod batch_tools;
pub mod blocking;
pub mod browser;
pub mod build_info;
pub mod capture_filter;
pub use capture_filter::CaptureFilter;
pub(crate) mod capture_registry;
pub mod capture_runtime;
pub mod capture_warmup;
pub mod clipboard;
pub mod command;
pub mod driver;
pub use driver::{
    Command, Driver, Grant, KillApp, ListApps, Outcome, Refusal, Request, Session, SnapshotRing,
};
pub use restrictions::{Decision, DeliveryPolicy, ExcludedAppsPolicy, Restrictions, Rule};
pub mod config_file;
pub mod config_tools;
pub mod coordinate_space;
pub mod cursor_events;
pub mod cursor_hook;
pub mod cursor_sampler;
pub mod cursor_shape;
pub mod daemon;
pub mod desktop_pointer;
pub mod desktop_state;
pub mod display_frame_info;
pub mod drag_path;
pub mod element_frame;
pub mod element_query;
pub mod element_token;
mod engine;
pub mod health_report;
pub mod image_defaults;
pub mod image_utils;
pub mod interactive_input;
#[cfg(any(unix, windows))]
pub mod ipc;
pub mod lanes;
pub mod launch_guard;
pub mod mcp_result;
pub mod observations;
pub mod os;
pub mod pacing;
pub mod paths;
pub mod perception_client;
pub mod perception_tools;
pub mod pointer_shape;
pub mod pointer_shape_map;
pub mod policy;
pub mod post_action_verify;
pub mod post_action_wait;
pub mod process;
pub mod protocol;
pub mod recording;
mod region;
pub mod restrictions;
pub mod screen_lock;
pub mod security_prompt;
pub mod server;
pub mod session;
pub mod session_resources;
pub mod single_flight;
#[cfg(test)]
pub(crate) mod snapshot_test_support;
pub mod text_only;
pub mod text_sanitize;
pub mod timestamp;
pub mod tool_activity;
pub mod tool_args;
pub mod tool_schema;
pub mod typed_text;
pub mod ui_tree_revision;
pub mod user_activity;
pub mod walk_budget;
pub mod walk_defaults;
pub mod window_frame_info;
pub mod window_inspection;
pub mod window_observation;
pub mod window_state_view;
pub mod window_target;
pub mod wire;

pub use cua_driver_contract::TOOL_INVOCATION_FAILED_CODE;
pub use recording::{video, RecordingSession};
