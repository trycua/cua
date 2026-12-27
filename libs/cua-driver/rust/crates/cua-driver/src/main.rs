// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![recursion_limit = "256"]

//! cua-driver-rs — cross-platform background computer-use automation daemon.
//!
//! Runs a daemon-backed MCP JSON-RPC 2.0 proxy over stdio. The platform
//! backend lives in the `serve` daemon selected at compile time.
//!
//! Extra CLI flags (consumed here, not by MCP):
//!   --cursor-reduced-motion <auto|on|off> `on` moves the cursor without gliding
//!   --no-overlay                          run without the cursor overlay
//!   --idle-hide-ms <f64>                  idle time before the cursor fades, 0 for never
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
mod driver_service_http;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod duplicate_copies;
mod env_vars;
mod grant;
mod live;
mod mcp_envelope;
mod mcp_http;
mod perception_cli;
mod perception_install;
mod platform_main;
mod private_worker;
mod proxy;
mod release_channel;
mod release_source;
mod responsibility;
mod sdk_adapter;
mod serve;
mod skills;
mod stop;
mod telemetry;
mod updater;
mod version_check;
mod vnc;
mod vnc_cli;

use platform_main::{Platform, PlatformMainHooks};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

fn init_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(log_filter(&std::env::var("CUA_LOG").unwrap_or_default()))
        .init();
    telemetry::register_stdio_observer();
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

/// Fix the daemon's authorization from its trusted `serve` options. The core
/// reads the environment, so the options are exported there first.
fn configure_serve_authorization(options: &cli::ServeOptions) -> anyhow::Result<()> {
    use cua_driver_core::{authorization, session_manifest};
    if let Some(mode) = &options.permission_mode {
        std::env::set_var(authorization::PERMISSION_MODE_ENV, mode);
    } else if options.dangerously_bypass_approvals
        && std::env::var_os(authorization::PERMISSION_MODE_ENV).is_none()
    {
        // The flag both selects unrestricted mode and acknowledges its risk.
        // Environment-driven launchers keep the two-part contract.
        std::env::set_var(authorization::PERMISSION_MODE_ENV, "unrestricted");
    }
    if options.dangerously_bypass_approvals {
        std::env::set_var(authorization::DANGEROUS_BYPASS_ENV, "1");
    }
    if let Some(path) = &options.capability_manifest {
        std::env::set_var(session_manifest::CAPABILITY_MANIFEST_FILE_ENV, path);
    }
    if options.approve_capability_manifest {
        std::env::set_var(session_manifest::CAPABILITY_MANIFEST_APPROVED_ENV, "1");
    }
    configure_launch_authorization(&options.grants)
}

/// Compile the process policy from the final environment and `grants`. Nothing
/// may read the mode or a policy earlier.
fn configure_launch_authorization(grants: &[String]) -> anyhow::Result<()> {
    use cua_driver_core::authorization::{self, PermissionMode};
    authorization::configure_launch_grants(grants).map_err(anyhow::Error::msg)?;
    let mode = authorization::configured_permission_mode().map_err(anyhow::Error::msg)?;
    if !grants.is_empty() && mode != PermissionMode::Standard {
        anyhow::bail!("--grant is valid only in standard permission mode");
    }
    authorization::validate_startup_authorization()?;
    if mode == PermissionMode::Unrestricted {
        eprintln!(
            "DANGER: Cua Driver is running in unrestricted mode. Runtime approval prompts are disabled; prompt injection or unintended input may act with every capability allowed by the built-in, managed, and user policy ceilings. Use only in a disposable or fully trusted environment."
        );
    }
    Ok(())
}

// ── Public SDK runtime host ──────────────────────────────────────────────

fn register_host_tools(registry: &mut cua_driver_core::tool::ToolRegistry) {
    check_update_tool::register_into(registry);
}

/// Construct the canonical SDK-owned runtime for the CLI or daemon host.
/// The private socket and MCP layers consume this object downstream.
fn build_driver(
    cursor: cursor_overlay::CursorConfig,
    host_owns_permission_ux: bool,
) -> Result<Arc<cua_driver_sdk::CuaDriver>, cua_driver_sdk::DriverError> {
    cua_driver_sdk::CuaDriver::try_create_service_for_host(cua_driver_sdk::DriverHostOptions {
        cursor,
        host_owns_permission_ux,
        host_bundle_id: std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok(),
        prepare_desktop_environment: true,
        register_host_tools: Some(register_host_tools),
        authorization_host: None,
        activity_observer: None,
    })
}

#[cfg(test)]
fn build_driver_without_cursor() -> Arc<cua_driver_sdk::CuaDriver> {
    build_driver(
        cursor_overlay::CursorConfig {
            enabled: false,
            ..cursor_overlay::CursorConfig::default()
        },
        false,
    )
    .expect("test host requires an available desktop runtime")
}

/// Load the canonical SDK inventory without constructing an action runtime.
///
/// Finite metadata commands remain usable from non-interactive Windows
/// sessions, while `serve`, MCP, and direct SDK creation still fail closed
/// before accepting desktop actions.
fn inspect_tools_without_runtime() -> serde_json::Value {
    cua_driver_sdk::CuaDriver::inspect_host_tools(cua_driver_sdk::DriverHostOptions {
        cursor: cursor_overlay::CursorConfig {
            enabled: false,
            ..cursor_overlay::CursorConfig::default()
        },
        host_owns_permission_ux: false,
        host_bundle_id: None,
        prepare_desktop_environment: false,
        register_host_tools: Some(register_host_tools),
        authorization_host: None,
        activity_observer: None,
    })
}

/// A cua-driver host whose `list_windows` is a counting probe, so a test
/// can prove whether a route reached tool execution. The name is one the
/// typed envelope route admits.
#[cfg(test)]
async fn probe_sdk() -> (
    Arc<cua_driver_sdk::CuaDriver>,
    Arc<sdk_adapter::SdkAdapter>,
    &'static std::sync::atomic::AtomicUsize,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    struct Probe(cua_driver_core::tool::ToolDef);
    #[async_trait::async_trait]
    impl cua_driver_core::tool::Tool for Probe {
        fn def(&self) -> &cua_driver_core::tool::ToolDef {
            &self.0
        }
        async fn invoke(&self, _: serde_json::Value) -> cua_driver_core::protocol::ToolResult {
            CALLS.fetch_add(1, Ordering::SeqCst);
            cua_driver_core::protocol::ToolResult::text("probe ran")
        }
    }
    fn register(registry: &mut cua_driver_core::tool::ToolRegistry) {
        registry.register(Box::new(Probe(cua_driver_core::tool::ToolDef {
            name: "list_windows".into(),
            description: "test probe".into(),
            input_schema: serde_json::json!({"type": "object"}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        })));
    }
    CALLS.store(0, Ordering::SeqCst);
    let driver =
        cua_driver_sdk::CuaDriver::try_create_service_for_host(cua_driver_sdk::DriverHostOptions {
            cursor: cursor_overlay::CursorConfig {
                enabled: false,
                ..cursor_overlay::CursorConfig::default()
            },
            host_owns_permission_ux: false,
            host_bundle_id: None,
            prepare_desktop_environment: false,
            register_host_tools: Some(register),
            authorization_host: None,
            activity_observer: None,
        })
        .expect("probe host runtime");
    let sdk = sdk_adapter::SdkAdapter::load(driver.clone())
        .await
        .expect("SDK adapter");
    (driver, sdk, &CALLS)
}

#[cfg(test)]
fn test_runtime_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn direct_driver() -> anyhow::Result<Arc<cua_driver_sdk::CuaDriver>> {
    // Validate immutable process policy before platform initialization. The
    // adapter repeats this check before reading stdin as defense in depth.
    cua_driver_core::authorization::validate_startup_authorization()?;
    cua_driver_core::policy::validate_configured_policy()?;
    let cursor = cursor_overlay::CursorConfig::from_args();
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
    Ok(build_driver(cursor, true)?)
}

fn run_mcp_direct(text_only: bool) -> anyhow::Result<i32> {
    let run = move || -> anyhow::Result<()> {
        let driver = direct_driver()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        runtime.block_on(proxy::run_direct(driver, text_only))
    };
    // Keep `CFRunLoopGetMain()` and `_dispatch_main_q` pumped for AX observers
    // and ScreenCaptureKit while the worker owns stdio EOF. Returning the
    // worker's exit code lets `main()` run `cli::complete` and
    // `telemetry::flush_pending`.
    #[cfg(target_os = "macos")]
    {
        Ok(Platform::run_with_main_runloop(move || match run() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("cua-driver-rs: {error}");
                1
            }
        }))
    }
    #[cfg(not(target_os = "macos"))]
    run().map(|()| 0)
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

    #[test]
    fn default_mcp_on_all_oses_serves_the_packed_surface_unless_opted_out() {
        use super::mcp_serves_packed_surface as packed;
        assert!(packed(false, false, false, false));
        assert!(!packed(true, false, false, false));
        assert!(!packed(false, true, false, false));
        assert!(!packed(false, false, true, false));
        assert!(!packed(false, false, false, true));
    }

    #[test]
    fn embedded_host_without_private_endpoint_fails_closed() {
        let error = mcp_uses_direct_runtime_for(true, None, false, false, false).unwrap_err();
        assert!(error.to_string().contains("--socket"));
        let error = mcp_uses_direct_runtime_for(true, None, true, false, false).unwrap_err();
        assert!(error.to_string().contains("--socket"));
        let error = mcp_uses_direct_runtime_for(true, None, false, false, true).unwrap_err();
        assert!(error.to_string().contains("--socket"));
    }

    #[test]
    fn normal_linux_and_windows_stdio_own_the_runtime() {
        assert!(mcp_uses_direct_runtime_for(false, None, false, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, Some("service"), false, false, false).unwrap());
    }

    #[test]
    fn windows_session_0_proxies_when_default_daemon_is_listening() {
        assert!(!mcp_uses_direct_runtime_for(false, None, false, false, true).unwrap());
        assert!(mcp_uses_direct_runtime_for(false, None, false, true, true).unwrap());
    }

    #[test]
    fn normal_macos_stdio_preserves_the_service_boundary() {
        assert!(!mcp_uses_direct_runtime_for(false, None, true, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, Some("service"), true, false, false).unwrap());
    }

    #[test]
    fn explicit_direct_owns_the_runtime_on_macos_and_in_embedded_hosts() {
        assert!(mcp_uses_direct_runtime_for(false, None, true, true, false).unwrap());
        assert!(mcp_uses_direct_runtime_for(true, None, true, true, false).unwrap());
        assert!(mcp_uses_direct_runtime_for(true, None, false, true, false).unwrap());
        let error =
            mcp_uses_direct_runtime_for(false, Some("service"), true, true, false).unwrap_err();
        assert!(error.to_string().contains("mutually exclusive"));
    }
}

// ── Entry point ───────────────────────────────────────────────────────────

fn main() -> std::process::ExitCode {
    cua_driver_core::build_info::init(env!("CUA_DRIVER_GIT_SHA"));
    // Helper launches of this executable do no other Driver work.
    if let Some(code) = Platform::early_exit() {
        return exit_code(code);
    }
    perception_install::register_client_resolver();
    init_logging();
    let code = dispatch();
    cli::complete(code);
    // The one flush point: every command that returns here gives
    // already-enqueued telemetry a bounded chance to finish.
    telemetry::flush_pending(std::time::Duration::from_millis(750));
    exit_code(code)
}

fn exit_code(code: i32) -> std::process::ExitCode {
    std::process::ExitCode::from(code as u8)
}

fn dispatch() -> i32 {
    if let Some(generation) = private_worker::requested_generation() {
        return run_private_worker(generation);
    }
    if telemetry::run_cli_completion_worker_if_requested()
        || telemetry::run_lifecycle_worker_if_requested()
        || telemetry::run_update_event_worker_if_requested()
    {
        return 0;
    }

    // Finite commands run on this thread inside `cli::run`, so they exit
    // without starting the overlay or NSApplication.
    let Some(command) = cli::run() else {
        return 0;
    };
    telemetry::spawn_first_run_registration_worker();
    match command {
        cli::Command::Serve(options) => run_serve(options),
        // A host-locked process never falls back to another surface.
        cli::Command::Mcp(cli::McpOptions {
            live: Some(grant @ live::Grant { pid: Some(_), .. }),
            ..
        }) => live::main(grant, Vec::new()),
        cli::Command::Mcp(options) => run_mcp(options).unwrap_or_else(|error| {
            eprintln!("cua-driver-rs: {error}");
            1
        }),
    }
}

fn run_serve(options: cli::ServeOptions) -> i32 {
    let socket = options
        .socket
        .clone()
        .unwrap_or_else(serve::default_socket_path);
    // Claim the socket before building the desktop runtime, so from here on
    // `stop` and `status` see this launch as starting. A disclaimed relaunch
    // inherits the claim.
    let socket_lock = serve::claim_socket_for_launch(&socket);
    if let Err(error) = configure_serve_authorization(&options) {
        eprintln!("cua-driver: authorization startup error: {error}");
        return Platform::STARTUP_AUTHORIZATION_EXIT;
    }
    responsibility::reexec_disclaimed_if_needed(socket_lock.as_ref());
    responsibility::warn_if_unbundled();
    let gate =
        Platform::serve_preflight(options.no_permissions_gate, options.no_automation_prompts);
    telemetry::capture_start(
        telemetry::event::SERVE_START_LEGACY,
        telemetry::Transport::Daemon,
    );
    // In the background, before any blocking work, so the banner lands early.
    version_check::maybe_announce_update();

    // The daemon performs clicks and AX presses, so it owns the agent-cursor
    // overlay; the MCP proxy never renders.
    let cursor = cursor_overlay::CursorConfig::from_args();
    let driver = match build_driver(cursor.clone(), cua_driver_core::embedded_mode()) {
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
            serve::run_serve_cmd(serve_driver, &socket, pid_file, socket_lock);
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

/// The packed `apps` and `computer` surface is the default on every OS. A
/// legacy, embedded, `--text-only` or envelope selector keeps the full tool
/// list.
fn mcp_serves_packed_surface(
    embedded: bool,
    legacy: bool,
    text_only: bool,
    envelopes: bool,
) -> bool {
    !embedded && !legacy && !text_only && !envelopes
}

/// Returns the process exit status.
fn run_mcp(options: cli::McpOptions) -> anyhow::Result<i32> {
    let started = std::time::Instant::now();
    let cli::McpOptions {
        socket,
        direct,
        grants,
        text_only,
        live,
        legacy,
    } = options;
    // Typed envelopes are answered or relayed outside the stdio loops that
    // enforce `--text-only`, so combining them could let an image through.
    let envelopes = mcp_envelope::configured()?;
    if text_only && envelopes {
        anyhow::bail!("--text-only cannot be combined with CUA_DRIVER_MCP_ENVELOPES=1");
    }
    version_check::maybe_announce_update();
    let direct = mcp_uses_direct_runtime(socket.as_deref(), direct)?;
    let embedded = cua_driver_core::embedded_mode();
    // `--live` and `--foreground` refuse every legacy selector at parse time,
    // so they always reach the packed surface.
    let packed =
        live.is_some() || mcp_serves_packed_surface(embedded, legacy, text_only, envelopes);
    let live = live.unwrap_or_default();
    if direct {
        if !packed {
            configure_launch_authorization(&grants)?;
        }
        telemetry::capture_mcp_startup_completed(
            "sdk_owned_runtime",
            "not_applicable",
            true,
            "none",
            started.elapsed(),
        );
        return if packed {
            Ok(live::main(live, grants))
        } else {
            run_mcp_direct(text_only)
        };
    }
    let on_startup = |daemon: cli::daemon::McpDaemonStartup, success, reason| {
        telemetry::capture_mcp_startup_completed(
            "daemon_proxy",
            daemon.telemetry_value(),
            success,
            reason,
            started.elapsed(),
        )
    };
    if packed {
        cli::daemon::run_packed_mcp_proxy(socket, &grants, live, on_startup)?;
    } else {
        cli::daemon::run_mcp_proxy(socket, &grants, text_only, on_startup)?;
    }
    Ok(0)
}
