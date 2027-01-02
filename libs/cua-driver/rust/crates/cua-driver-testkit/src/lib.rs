// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared test harness for cua-driver integration tests.
//!
//! Before this crate, every `tests/*.rs` re-implemented the same machinery:
//! `workspace_root()` / `driver_binary()` (×9), the tool client
//! (`send`/`call`/`init`, ×10), the Windows kill-on-close Job Object reaper
//! (×2), and the `result_text`/`is_error` response accessors. This crate is the
//! single home for all of it.
//!
//! ## Primitives and protocol
//! Behavior tests call the driver's typed primitives on a test-owned daemon
//! through [`DaemonDriver`], the way the SDK does. A scenario reads
//! `resp.text()` / `resp.structured()` / `resp.is_error()` from one
//! [`ToolResponse`]. MCP protocol tests speak raw JSON-RPC to `cua-driver mcp`
//! through [`RawDriver`].
//!
//! ## Child hygiene
//! [`ChildReaper`] kills every spawned child on drop. On Windows it also assigns
//! them to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` job, so the OS reaps the whole
//! tree even on panic / SIGKILL / Ctrl-C — no orphaned windows or held ports.
//!
//! ## Relocated runners
//!
//! The testkit normally discovers the driver and staged apps under the Cargo
//! workspace. CI runners that build those artifacts in an immutable or remote
//! workspace can override the paths with `CUA_TEST_DRIVER_BIN`,
//! `CUA_TEST_APPS_ROOT`, and `CUA_TEST_WORKSPACE_ROOT`. These variables affect
//! tests only; they are never read by the shipped driver.
//!
//! A missing driver binary normally makes spawn helpers return `None` so the
//! test skips. CI jobs set `CUA_TEST_REQUIRE_DRIVER_BIN=1` to turn that skip
//! into a panic, so a gate cannot pass without exercising the driver.

pub mod ax;
pub mod boundary_fuzz;
mod browser_fixture;
mod daemon;
mod daemon_driver;
mod driver;
pub mod e2e;
mod host_state;
mod journal;
pub mod observer;
mod paths;
mod raw;
mod reaper;
mod response;
pub mod sentinel;
pub mod vertex;
mod windows_setup;

pub use browser_fixture::BrowserFixtureServer;
pub use daemon_driver::DaemonDriver;
pub use driver::{BehaviorRecording, Driver};
pub use host_state::{IsolatedStateRoot, SHARE_HOST_STATE};
pub use journal::FixtureJournal;
pub use paths::{
    driver_binary, driver_binary_required, ensure_driver_binary, harness_app, workspace_root,
    REQUIRE_DRIVER_BIN_ENV,
};
pub use raw::RawDriver;
pub use reaper::{retry_executable_file_busy, spawn_in_job, ChildReaper};
pub use response::ToolResponse;

use std::time::Duration;

/// Hard ceiling on any single tool call: a hung driver becomes a fast, localized
/// failure instead of an indefinite wall-clock hang.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(25);

/// Test directory for Unix socket endpoints. sun_path holds 104 bytes on
/// macOS and a long TMPDIR can use most of it, so tests bind under /tmp.
pub fn socket_tempdir() -> std::io::Result<tempfile::TempDir> {
    if cfg!(unix) {
        tempfile::Builder::new().prefix("cua-").tempdir_in("/tmp")
    } else {
        tempfile::tempdir()
    }
}
