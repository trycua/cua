// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![recursion_limit = "256"]

//! cua-driver-rs — cross-platform background computer-use automation daemon.
//!
//! Runs a daemon-backed MCP JSON-RPC 2.0 proxy over stdio. The platform
//! backend lives in the `serve` daemon selected at compile time.
//!
//! Every OS runs the same `main` and command dispatch; `platform_main` holds
//! the per-OS hooks. On macOS, `serve` keeps AppKit work on the main thread
//! while its socket loop runs in the background. MCP and CLI client processes
//! never initialize the platform tool registry.

mod autostart;
mod broken_pipe;
mod bundle;
mod check_update_tool;
mod cli;
mod connect;
mod doctor;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod duplicate_copies;
mod env_vars;
mod platform_main;
mod private_worker;
mod release_channel;
mod release_source;
mod responsibility;
mod serve;
mod skills;
mod stop;
mod telemetry;
#[cfg(test)]
mod test_support;
mod updater;
mod version_check;

use cua_driver_core::ipc::policy_host::Bridge;
use platform_main::{Platform, PlatformMainHooks};
use std::sync::Arc;
#[cfg(test)]
use test_support::{probe_sdk, test_runtime_lock};
use tracing_subscriber::EnvFilter;

fn init_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(log_filter(&std::env::var("CUA_LOG").unwrap_or_default()))
        .init();
    telemetry::register_observer();
}

fn log_filter(cua_log: &str) -> EnvFilter {
    EnvFilter::builder().parse_lossy(format!("warn,{cua_log}"))
}

#[cfg(test)]
mod log_filter_tests {
    use super::log_filter;

    #[test]
    fn cua_log_sets_the_level_and_warn_is_the_default() {
        assert_eq!(log_filter("").to_string(), "warn");
        assert_eq!(log_filter("info").to_string(), "info");
        assert_eq!(log_filter("debug").to_string(), "debug");
        assert_eq!(log_filter("cua_driver=loud").to_string(), "warn");
        let scoped = log_filter("cua_driver=info").to_string();
        assert!(
            scoped.contains("cua_driver=info") && scoped.contains("warn"),
            "{scoped}"
        );
    }
}

// ── Public SDK runtime host ──────────────────────────────────────────────

/// Refuse to start with a policy file that cannot be read, and with a setting
/// that used to limit the driver and no longer does.
fn check_host_policy() -> anyhow::Result<&'static cua_driver_core::HostPolicy> {
    cua_driver_core::HostPolicy::configured()
        .map_err(|error| anyhow::anyhow!("host policy: {error}"))
}

/// Construct the canonical SDK-owned runtime for the CLI or daemon host.
/// The private socket and MCP layers consume this object downstream.
fn build_driver(
    cursor: cursor_overlay::CursorConfig,
    host_owns_permission_ux: bool,
    policy_host: Option<Arc<Bridge>>,
) -> Result<Arc<cua_driver_sdk::CuaDriver>, cua_driver_sdk::DriverError> {
    cua_driver_sdk::CuaDriver::try_create_for_host(cua_driver_sdk::DriverHostOptions {
        cursor,
        host_owns_permission_ux,
        host_bundle_id: std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok(),
        prepare_desktop_environment: true,
        // A host app ships and updates the driver inside it.
        register_host_tools: (!cua_driver_core::embedded_mode())
            .then_some(check_update_tool::register_into),
        policy: cua_driver_core::HostPolicy::default(),
        policy_hook: policy_host.map(|bridge| bridge as Arc<dyn cua_driver_core::HostPolicyHook>),
        activity_observer: None,
    })
}

fn direct_driver(
    cursor: cursor_overlay::CursorConfig,
) -> anyhow::Result<Arc<cua_driver_sdk::CuaDriver>> {
    check_host_policy()?;
    // A plain stdio MCP process does not provide the required AppKit
    // main-thread host adapter. Explicit direct mode on macOS must therefore
    // expose facility_unavailable instead of initializing an overlay that can
    // report success without a usable UI owner. Private-worker and app-service
    // hosts keep the full facility.
    #[cfg(target_os = "macos")]
    let cursor = {
        let mut cursor = cursor;
        cursor.enabled = false;
        cursor
    };
    Ok(build_driver(cursor, true, None)?)
}

/// Serve MCP on stdio from a runtime this process owns.
fn run_direct(serve: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> i32 {
    let run = move || match serve() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cua-driver: {error}");
            1
        }
    };
    // A headless host has no AppKit overlay to pump `CFRunLoopGetMain()` and
    // `_dispatch_main_q`, which AX observers and ScreenCaptureKit need.
    // Returning the worker's exit code lets `main()` record it.
    #[cfg(target_os = "macos")]
    return Platform::run_with_main_runloop(run);
    #[cfg(not(target_os = "macos"))]
    run()
}

#[cfg(target_os = "windows")]
fn windows_session_0_has_daemon() -> bool {
    platform_windows::diagnostics::current_session_id() == Some(0)
        && serve::is_daemon_listening(&serve::default_socket_path())
}

#[cfg(not(target_os = "windows"))]
fn windows_session_0_has_daemon() -> bool {
    false
}

fn mcp_uses_direct_runtime(socket: Option<&str>, direct: bool) -> anyhow::Result<bool> {
    let proxy_session_0_daemon = !direct && socket.is_none() && windows_session_0_has_daemon();
    mcp_uses_direct_runtime_for(
        cua_driver_core::embedded_mode(),
        socket,
        cfg!(target_os = "macos"),
        direct,
        proxy_session_0_daemon,
    )
}

fn mcp_uses_direct_runtime_for(
    embedded: bool,
    socket: Option<&str>,
    macos: bool,
    direct: bool,
    proxy_session_0_daemon: bool,
) -> anyhow::Result<bool> {
    if direct && socket.is_some() {
        anyhow::bail!("--direct and --socket are mutually exclusive");
    }
    if direct {
        return Ok(true);
    }
    if embedded && socket.is_none() {
        anyhow::bail!("embedded hosts must provide their private service endpoint with --socket");
    }
    if macos || proxy_session_0_daemon {
        // Preserve LaunchServices/TCC attribution on macOS, and let a Windows
        // Session 0 (SSH) caller proxy to an already-running interactive
        // Session 1 daemon on the default named pipe.
        Ok(false)
    } else {
        Ok(socket.is_none())
    }
}

#[cfg(test)]
mod mcp_runtime_selection_tests {
    use super::mcp_uses_direct_runtime_for;

    /// macOS keeps its app service, embedded hosts name their own endpoint,
    /// and only `--direct` or a plain Linux or Windows start owns a runtime.
    #[test]
    fn the_runtime_owner_follows_the_host_and_the_options() {
        const SOCKET: Option<&str> = Some("service");
        for (embedded, socket, macos, direct, session_0, expected) in [
            (false, None, false, false, false, Ok(true)),
            (false, SOCKET, false, false, false, Ok(false)),
            (false, None, false, false, true, Ok(false)),
            (false, None, false, true, true, Ok(true)),
            (false, None, true, false, false, Ok(false)),
            (false, SOCKET, true, false, false, Ok(false)),
            (false, None, true, true, false, Ok(true)),
            (true, None, true, true, false, Ok(true)),
            (true, None, false, true, false, Ok(true)),
            (true, None, false, false, false, Err("--socket")),
            (true, None, true, false, false, Err("--socket")),
            (true, None, false, false, true, Err("--socket")),
            (false, SOCKET, true, true, false, Err("mutually exclusive")),
        ] {
            let owner = mcp_uses_direct_runtime_for(embedded, socket, macos, direct, session_0);
            let case = (embedded, socket, macos, direct, session_0);
            match (owner, expected) {
                (Ok(owner), Ok(expected)) => assert_eq!(owner, expected, "{case:?}"),
                (Err(error), Err(reason)) => {
                    assert!(error.to_string().contains(reason), "{case:?}: {error}")
                }
                (owner, _) => panic!("{case:?}: {owner:?}"),
            }
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────

fn main() -> std::process::ExitCode {
    cua_driver_core::build_info::init(env!("CUA_DRIVER_GIT_SHA"));
    // Helper launches of this executable do no other Driver work.
    if let Some(code) = Platform::early_exit() {
        return exit_code(code);
    }
    init_logging();
    let code = dispatch();
    cli::complete(code);
    // The one flush point: every command that returns here gives
    // already-enqueued telemetry a bounded chance to finish.
    telemetry::flush_pending();
    exit_code(code)
}

fn exit_code(code: i32) -> std::process::ExitCode {
    std::process::ExitCode::from(code as u8)
}

fn dispatch() -> i32 {
    if let Some(generation) = private_worker::requested_generation() {
        return run_private_worker(generation);
    }

    // Finite commands run on this thread inside `cli::run`, so they exit
    // without starting the overlay or NSApplication.
    let Some(command) = cli::run() else {
        return 0;
    };
    telemetry::register_first_run();
    match command {
        cli::Command::Serve(options) => run_serve(options),
        cli::Command::Mcp(options) => run_mcp(options).unwrap_or_else(|error| {
            eprintln!("cua-driver: {error}");
            1
        }),
    }
}

fn run_serve(options: cli::ServeOptions) -> i32 {
    let embedded = cua_driver_core::embedded_mode();
    // First of all: the host can only be told from a process that adopts this
    // one, or takes its pid, while it still runs.
    if embedded {
        if let Err(error) = cua_driver_core::host_process::pin_embedding_host() {
            eprintln!("cua-driver: {error}");
            return 1;
        }
    }
    let socket = options
        .socket
        .clone()
        .unwrap_or_else(serve::default_socket_path);
    // Claim the socket before building the desktop runtime, so from here on
    // `stop` and `status` see this launch as starting. A disclaimed relaunch
    // inherits the claim.
    let socket_lock = serve::claim_socket_for_launch(&socket);
    let policy = match check_host_policy() {
        Ok(policy) => policy,
        Err(error) => {
            eprintln!("cua-driver: {error}");
            return Platform::STARTUP_POLICY_EXIT;
        }
    };
    responsibility::reexec_disclaimed_if_needed(socket_lock.as_ref());
    responsibility::warn_if_unbundled();
    let gate = Platform::serve_preflight();
    telemetry::capture_serve_start();

    // The daemon performs clicks and AX presses, so it owns the agent-cursor
    // overlay; the MCP proxy never renders.
    let cursor = options.cursor.config();
    // Only the process that embeds this daemon can attach to it.
    let required = policy.require_hook || options.require_hook;
    let policy_host = (embedded || required).then(|| Bridge::new(required));
    let driver = match build_driver(cursor.clone(), embedded, policy_host.clone()) {
        Ok(driver) => driver,
        Err(error) => {
            eprintln!("cua-driver: cannot create desktop runtime: {error}");
            return 1;
        }
    };
    gate.hold(&driver);
    let serve_driver = driver.clone();
    let pid_file = serve::PidFile::from_arg(options.pid_file);
    // Serve binds its socket first, so the daemon is reachable within about a
    // second while the macOS permissions gate works toward the grant on the
    // main thread.
    Platform::run_long_lived(
        move || {
            serve::run_serve_cmd(serve_driver, policy_host, &socket, pid_file, socket_lock);
            0
        },
        move || {
            gate.settle(driver);
            cursor.enabled
        },
    )
}

fn run_private_worker(generation: String) -> i32 {
    let (initialized_tx, initialized_rx) = std::sync::mpsc::sync_channel(1);
    // This directly supervised child has no reusable endpoint, so protocol
    // completion owns the worker process lifetime. The macOS overlay starts
    // only once the worker's runtime is up.
    Platform::run_long_lived(
        move || match private_worker::run(generation, Some(initialized_tx)) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("cua-driver private worker: {error}");
                1
            }
        },
        move || initialized_rx.recv().unwrap_or(false),
    )
}

/// Returns the process exit status.
fn run_mcp(options: cli::McpOptions) -> anyhow::Result<i32> {
    let grant = options.grant();
    if !mcp_uses_direct_runtime(options.socket.as_deref(), options.owns_runtime())? {
        return cli::daemon::run_mcp_proxy(options.socket, grant).map(|()| 0);
    }
    telemetry::capture_mcp_startup(true);
    let cursor = options.cursor;
    Ok(run_direct(move || {
        cua_driver_live::serve_live(grant, move || direct_driver(cursor.config()))
    }))
}
