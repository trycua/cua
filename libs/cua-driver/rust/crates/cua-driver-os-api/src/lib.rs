// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared OS primitives for Driver platform adapters and embedders.
//!
//! Keep this crate independent of the driver, its protocol and the platform
//! implementations. Adapters supply native behavior through hooks and traits.

use std::sync::atomic::{AtomicBool, Ordering};

pub mod app_names;
pub mod blocking;
pub mod cursor_hook;
pub mod cursor_shape;
pub mod drag_path;
pub mod interactive_input;
pub mod pointer_shape;
pub mod pointer_shape_map;
pub mod single_flight;
pub mod timestamp;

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
