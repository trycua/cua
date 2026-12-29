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

pub use cua_driver_os_api::{
    app_names, blocking, cursor_hook, cursor_shape, drag_path, embedded_mode, host_owned_runtime,
    interactive_input, is_embedded_sentinel, parent_liveness_stdin_enabled, pointer_shape,
    pointer_shape_map, single_flight, timestamp, treat_as_host_owned, EMBEDDED_ENV,
    HOST_BUNDLE_ID_ENV, PARENT_LIVENESS_STDIN_ENV, RESPONSIBILITY_DISCLAIMED_ENV,
};

pub mod mcp_skills;
pub mod mcp_wire;

pub mod accessibility;
pub mod action_record;
pub mod action_target;
pub mod agent_cursor;
pub mod background_input;
pub mod batch_tools;
pub mod browser;
pub mod build_info;
pub(crate) mod capture_registry;
pub mod capture_runtime;
pub mod capture_warmup;
pub mod clipboard;
pub mod command;
pub mod driver;
pub use driver::{
    Command, Driver, Grant, KillApp, ListApps, Outcome, Refusal, Request, Session, SnapshotRing,
};
pub use restrictions::{Decision, DeliveryPolicy, Restrictions, Rule};
pub mod config_file;
pub mod config_tools;
pub mod coordinate_space;
pub mod cursor_events;
pub mod cursor_sampler;
pub mod daemon;
pub mod desktop_pointer;
pub mod desktop_state;
pub mod element_frame;
pub mod element_query;
pub mod element_token;
mod engine;
pub mod health_report;
pub mod image_defaults;
pub mod image_utils;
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
pub mod policy;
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
#[cfg(test)]
pub(crate) mod snapshot_test_support;
pub mod text_only;
pub mod text_sanitize;
pub mod tool_activity;
pub mod tool_args;
pub mod tool_schema;
pub mod typed_text;
pub mod ui_tree_revision;
pub mod user_activity;
pub mod walk_budget;
pub mod walk_defaults;
pub mod window_inspection;
pub mod window_observation;
pub mod window_state_view;
pub mod window_target;
pub mod wire;

pub use cua_driver_contract::TOOL_INVOCATION_FAILED_CODE;
pub use recording::{video, RecordingSession};
