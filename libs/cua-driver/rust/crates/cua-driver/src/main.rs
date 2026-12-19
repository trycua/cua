// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![recursion_limit = "256"]

//! cua-driver-rs — cross-platform background computer-use automation daemon.
//!
//! Runs a daemon-backed MCP JSON-RPC 2.0 proxy over stdio. The platform
//! backend lives in the `serve` daemon selected at compile time.
//!
//! Extra CLI flags (consumed here, not by MCP):
//!   --cursor-theme <installed-theme-id>   installed cursor theme
//!   --cursor-reduced-motion <auto|on|off> accessibility motion preference
//!   --no-overlay                          start with overlay disabled
//!   --glide-ms     <f64>                  glide duration override
//!   --dwell-ms     <f64>                  post-click dwell override
//!   --idle-hide-ms <f64>                  idle-hide timeout override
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
mod extension_manager;
mod history_runtime;
mod live;
mod mcp_envelope;
mod mcp_http;
mod perception_cli;
mod platform_main;
mod private_worker;
mod proxy;
mod release_channel;
mod release_source;
mod responsibility;
mod sdk_adapter;
mod selftest;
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

fn configure_startup_permission_mode(
    permission_mode: Option<&str>,
    dangerously_bypass_approvals: bool,
    capability_manifest: Option<&str>,
    approve_capability_manifest: bool,
    grants: &[String],
    session_idle_ttl_secs: Option<&str>,
) -> anyhow::Result<Option<u64>> {
    let cli_session_idle_ttl_secs = if let Some(raw_ttl) = session_idle_ttl_secs {
        let ttl = cua_driver_core::session::parse_session_idle_ttl_secs(raw_ttl)
            .map_err(anyhow::Error::msg)?;
        std::env::set_var(
            cua_driver_core::session::SESSION_IDLE_TTL_SECS_ENV,
            ttl.as_secs().to_string(),
        );
        Some(ttl.as_secs())
    } else {
        None
    };
    if let Some(mode) = permission_mode {
        std::env::set_var(cua_driver_core::authorization::PERMISSION_MODE_ENV, mode);
    } else if dangerously_bypass_approvals
        && std::env::var_os(cua_driver_core::authorization::PERMISSION_MODE_ENV).is_none()
    {
        // The alarming CLI flag is both the unrestricted-mode selector and
        // the user's explicit launch-time risk acknowledgement. Embedded and
        // environment-driven launchers retain the two-part mode + acceptance
        // contract because they do not pass through this CLI normalization.
        std::env::set_var(
            cua_driver_core::authorization::PERMISSION_MODE_ENV,
            "unrestricted",
        );
    }
    if dangerously_bypass_approvals {
        std::env::set_var(cua_driver_core::authorization::DANGEROUS_BYPASS_ENV, "1");
    }
    if let Some(path) = capability_manifest {
        std::env::set_var(
            cua_driver_core::session_manifest::CAPABILITY_MANIFEST_FILE_ENV,
            path,
        );
    }
    if approve_capability_manifest {
        std::env::set_var(
            cua_driver_core::session_manifest::CAPABILITY_MANIFEST_APPROVED_ENV,
            "1",
        );
    }
    let mode =
        cua_driver_core::authorization::configured_permission_mode().map_err(anyhow::Error::msg)?;
    if !grants.is_empty() && mode != cua_driver_core::authorization::PermissionMode::Standard {
        anyhow::bail!("--grant is valid only in standard permission mode");
    }
    cua_driver_core::authorization::configure_launch_grants(grants).map_err(anyhow::Error::msg)?;
    cua_driver_core::authorization::validate_startup_authorization()?;
    if cua_driver_core::authorization::configured_permission_mode()
        .is_ok_and(|mode| mode == cua_driver_core::authorization::PermissionMode::Unrestricted)
    {
        eprintln!(
            "DANGER: Cua Driver is running in unrestricted mode. Runtime approval prompts are disabled; prompt injection or unintended input may act with every capability allowed by the built-in, managed, and user policy ceilings. Use only in a disposable or fully trusted environment."
        );
    }
    Ok(cli_session_idle_ttl_secs)
}

/// Execute finite commands in a child so the parent can observe every exit,
/// including validation failures and legacy `process::exit` paths. Delivery is
/// delegated to a detached, no-output worker after the child exits, so network
/// latency is never added to the foreground command.
fn maybe_wrap_finite_command() {
    if telemetry::is_wrapped_cli_child() {
        return;
    }
    let Some(command_name) = cli::finite_command_name_from_argv() else {
        return;
    };
    let tool_name = cli::finite_tool_name_from_argv();
    let computer_action = cli::finite_computer_action_from_argv();
    let operation = cli::finite_operation_from_argv();
    let client_kind = cli::finite_client_kind_from_argv();
    telemetry::spawn_first_run_registration_worker();
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let started_at = std::time::Instant::now();
    let status = std::process::Command::new(executable)
        .args(std::env::args_os().skip(1))
        .env(telemetry::cli_wrapped_child_env(), "1")
        .status();
    let Ok(status) = status else {
        return;
    };
    let exit_code = broken_pipe::shell_exit_code(status);
    telemetry::spawn_cli_completion_worker(
        command_name,
        tool_name.as_deref(),
        computer_action,
        operation,
        client_kind,
        exit_code,
        started_at.elapsed(),
    );
    std::process::exit(exit_code);
}

fn run_telemetry_command(command: cli::TelemetryCommand) {
    match command {
        cli::TelemetryCommand::InstallEvent => telemetry::capture_install(),
        cli::TelemetryCommand::Enable => match telemetry::set_enabled(true) {
            Ok(()) => println!("Telemetry enabled. The retained installation ID will be reused."),
            Err(error) => {
                eprintln!("cua-driver: failed to enable telemetry: {error}");
                std::process::exit(1);
            }
        },
        cli::TelemetryCommand::Disable => match telemetry::set_enabled(false) {
            Ok(()) => println!("Telemetry disabled. The local installation ID was retained; run `cua-driver telemetry reset-id` to erase it."),
            Err(error) => {
                eprintln!("cua-driver: failed to disable telemetry: {error}");
                std::process::exit(1);
            }
        },
        cli::TelemetryCommand::Status { json } => {
            let status = telemetry::status();
            if json {
                println!("{}", serde_json::to_string_pretty(&status).expect("serialize telemetry status"));
            } else {
                println!("Telemetry: {} (source: {})", if status.enabled { "enabled" } else { "disabled" }, status.source);
                println!("Installation ID: {}", status.installation_id.as_deref().unwrap_or("not created"));
                println!("Registration recorded: {}", status.registration_recorded);
                println!("Current release recorded: {}", status.current_release_recorded);
            }
        }
        cli::TelemetryCommand::ResetId => match telemetry::reset_id() {
            Ok(()) => println!("Telemetry installation ID and event markers erased. The enable/disable preference was retained."),
            Err(error) => {
                eprintln!("cua-driver: failed to reset telemetry ID: {error}");
                std::process::exit(1);
            }
        },
        cli::TelemetryCommand::Inspect { event } => match telemetry::inspect_event(&event) {
            Ok(payload) => println!("{}", serde_json::to_string_pretty(&payload).expect("serialize telemetry payload")),
            Err(error) => {
                eprintln!("cua-driver: {error}");
                std::process::exit(64);
            }
        },
    }
}

fn run_cursor_theme_command(args: &[String]) -> ! {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("cua-driver: cannot locate cursor-theme compiler: {error}");
            std::process::exit(1);
        }
    };
    // On macOS, current_exe can retain the launch symlink. Find the compiler
    // beside the actual driver rather than beside its PATH entry.
    let executable = executable.canonicalize().unwrap_or(executable);
    let binary_name = if cfg!(target_os = "windows") {
        "cua-cursor-theme.exe"
    } else {
        "cua-cursor-theme"
    };
    let sidecar = executable
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(binary_name);
    let status = match std::process::Command::new(&sidecar).args(args).status() {
        Ok(status) => status,
        Err(error) => {
            eprintln!(
                "cua-driver: cursor-theme compiler is unavailable at {}: {error}",
                sidecar.display()
            );
            eprintln!("Reinstall Cua Driver so the matching authoring sidecar is present.");
            std::process::exit(1);
        }
    };
    std::process::exit(status.code().unwrap_or(1));
}

// ── Public SDK runtime host ──────────────────────────────────────────────

fn register_host_tools(registry: &mut cua_driver_core::tool::ToolRegistry) {
    history_runtime::register_host_tools(registry);
    extension_manager::register_host_tools(registry);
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
        claude_code_compatibility: false,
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
        claude_code_compatibility: false,
        prepare_desktop_environment: false,
        register_host_tools: Some(register_host_tools),
        authorization_host: None,
        activity_observer: None,
    })
}

/// A cua-driver host whose `get_screen_size` is a counting probe, so a test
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
            name: "get_screen_size".into(),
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
            claude_code_compatibility: false,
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

fn run_mcp_direct(text_only: bool) -> anyhow::Result<()> {
    let driver = direct_driver()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(proxy::run_direct(driver, text_only))
}

fn history_admission_requested(explicit: bool, persisted: bool) -> bool {
    explicit || persisted
}

fn mcp_uses_direct_runtime(socket: Option<&str>, direct: bool) -> anyhow::Result<bool> {
    mcp_uses_direct_runtime_for(
        cua_driver_core::embedded_mode(),
        socket,
        cfg!(target_os = "macos"),
        direct,
        history_runtime::preview_admitted_preference(),
    )
}

fn mcp_uses_direct_runtime_for(
    embedded: bool,
    socket: Option<&str>,
    macos: bool,
    direct: bool,
    history_preview_admitted: bool,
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
    if macos {
        // Preserve LaunchServices/TCC attribution for normal macOS clients.
        Ok(false)
    } else {
        Ok(socket.is_none() && !history_preview_admitted)
    }
}

#[cfg(test)]
mod mcp_runtime_selection_tests {
    use super::mcp_uses_direct_runtime_for;

    #[test]
    fn default_mcp_on_all_oses_serves_the_packed_surface_unless_opted_out() {
        use super::mcp_serves_packed_surface as packed;
        // Normal default `cua-driver mcp` (direct on Linux/Windows, CuaDriver.app daemon on macOS).
        assert!(packed(None, false, false, false, false, false));
        for (socket, embedded, legacy, text_only, envelopes, history) in [
            // Explicit --socket, embedded host, --legacy-mcp, --text-only, envelopes, history preview.
            (Some("service"), false, false, false, false, false),
            (None, true, false, false, false, false),
            (None, false, true, false, false, false),
            (None, false, false, true, false, false),
            (None, false, false, false, true, false),
            (None, false, false, false, false, true),
        ] {
            assert!(!packed(
                socket, embedded, legacy, text_only, envelopes, history
            ));
        }
    }

    #[test]
    fn embedded_host_without_private_endpoint_fails_closed() {
        let error = mcp_uses_direct_runtime_for(true, None, false, false, false).unwrap_err();
        assert!(error.to_string().contains("--socket"));
        let error = mcp_uses_direct_runtime_for(true, None, true, false, false).unwrap_err();
        assert!(error.to_string().contains("--socket"));
    }

    #[test]
    fn normal_linux_and_windows_stdio_own_the_runtime() {
        assert!(mcp_uses_direct_runtime_for(false, None, false, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, Some("service"), false, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, None, false, false, true).unwrap());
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
    cua_driver_sdk::configure_perception_client_resolver(
        extension_manager::perception_client_resolver(),
    );
    // The packaged uninstaller needs a truly offline, pre-telemetry purge
    // path while this exact signed executable still exists on disk.
    if let Some(code) = history_runtime::run_offline_purge_if_requested() {
        return exit_code(code);
    }
    init_logging();
    let code = dispatch();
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
    broken_pipe::install_for_finite_command_from_argv();
    maybe_wrap_finite_command();

    // Finite commands run on the main thread and never reach
    // `run_long_lived`, so `list-tools` / `describe` / `call` exit cleanly
    // without starting the overlay or NSApplication. They create their own
    // tokio runtimes, so none of this runs inside one.
    let command = cli::parse_command();
    if !telemetry::is_wrapped_cli_child() && !matches!(&command, cli::Command::Telemetry(_)) {
        telemetry::spawn_first_run_registration_worker();
    }
    match command {
        cli::Command::Telemetry(command) => {
            run_telemetry_command(command);
        }
        cli::Command::ListTools => {
            let tools = inspect_tools_without_runtime();
            cli::run_list_tools(&tools);
        }
        cli::Command::Describe(name) => {
            let tools = inspect_tools_without_runtime();
            cli::run_describe(&tools, &name);
        }
        cli::Command::McpConfig { client, no_skills } => {
            cli::run_mcp_config(client.as_deref(), no_skills);
        }
        cli::Command::Connect {
            clients,
            dry_run,
            replace,
            json,
        } => {
            connect::run_connect(
                &clients,
                &inspect_tools_without_runtime(),
                dry_run,
                replace,
                json,
            );
        }
        cli::Command::Manifest { pretty } => {
            // Surface 8: machine-readable CLI manifest. Read-only — no
            // registry build needed, no daemon contact.
            cli::run_manifest(pretty);
        }
        cli::Command::Call {
            tool,
            json_args,
            screenshot_out_file,
            text,
            socket,
        } => {
            cli::run_call(&tool, json_args, screenshot_out_file, text, socket);
        }
        cli::Command::Serve {
            socket,
            pid_file,
            permission_mode,
            dangerously_bypass_approvals,
            capability_manifest,
            approve_capability_manifest,
            no_permissions_gate,
            no_automation_prompts,
            grants,
            experimental_history,
            session_idle_ttl_secs,
        } => {
            // Claim the socket before building the desktop runtime, so from
            // here on `stop` and `status` see this launch as starting. A
            // disclaimed relaunch inherits the claim.
            let socket_lock = serve::claim_socket_for_launch(
                &socket.clone().unwrap_or_else(serve::default_socket_path),
            );
            let parsed_session_idle_ttl_secs = match configure_startup_permission_mode(
                permission_mode.as_deref(),
                dangerously_bypass_approvals,
                capability_manifest.as_deref(),
                approve_capability_manifest,
                &grants,
                session_idle_ttl_secs.as_deref(),
            ) {
                Ok(ttl_secs) => ttl_secs,
                Err(error) => {
                    eprintln!("cua-driver: authorization startup error: {error}");
                    return Platform::STARTUP_AUTHORIZATION_EXIT;
                }
            };
            responsibility::reexec_disclaimed_if_needed(socket_lock.as_ref());
            responsibility::warn_if_unbundled();
            if let Err(error) = history_runtime::configure_admission(history_admission_requested(
                experimental_history,
                history_runtime::preview_admitted_preference(),
            )) {
                eprintln!("cua-driver: Computer History admission error: {error}");
                return 1;
            }
            history_runtime::configure_daemon_launch_state(
                permission_mode.as_deref(),
                dangerously_bypass_approvals,
                capability_manifest.as_deref(),
                approve_capability_manifest,
                no_permissions_gate,
                no_automation_prompts,
                parsed_session_idle_ttl_secs,
                &grants,
            );
            let gate = Platform::serve_preflight(no_permissions_gate, no_automation_prompts);
            telemetry::capture_start(
                telemetry::event::SERVE_START_LEGACY,
                telemetry::Transport::Daemon,
            );
            // Long-running daemon — kick off the background update check
            // before any blocking work so the banner can land on stderr
            // early in the serve lifecycle.
            version_check::maybe_announce_update();

            // The daemon performs clicks and AX presses, so it owns the
            // agent-cursor overlay; the MCP proxy never renders.
            let cursor_cfg = cursor_overlay::CursorConfig::from_args();
            let driver = match build_driver(cursor_cfg.clone(), cua_driver_core::embedded_mode()) {
                Ok(driver) => driver,
                Err(error) => {
                    eprintln!("cua-driver: cannot create desktop runtime: {error}");
                    return 1;
                }
            };
            gate.hold(&driver);
            let serve_driver = driver.clone();
            let sp = socket.unwrap_or_else(serve::default_socket_path);
            let pid_file = serve::PidFile::from_arg(pid_file);
            // Serve binds its socket first, so the daemon is reachable within
            // about a second while the macOS permissions gate works toward
            // the grant on the main thread (#1761).
            return Platform::run_long_lived(
                move || {
                    serve::run_serve_cmd(serve_driver, &sp, pid_file, socket_lock);
                    0
                },
                move || {
                    gate.settle(driver);
                    cursor_cfg.enabled
                },
            );
        }
        cli::Command::Stop {
            socket,
            expected_pid,
        } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path);
            match expected_pid {
                Some(pid) => stop::run_pid_bound_stop_cmd(&sp, pid),
                None => serve::run_stop_cmd(&sp),
            }
        }
        cli::Command::Revoke {
            socket,
            session,
            all,
        } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path);
            serve::run_revoke_cmd(&sp, session.as_deref(), all);
        }
        cli::Command::Status { socket, pid_file } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path);
            serve::run_status_cmd(&sp, pid_file.as_deref());
        }
        cli::Command::Sessions { json, socket } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path);
            serve::run_sessions_list_cmd(&sp, json);
        }
        cli::Command::Recording {
            subcommand,
            args,
            socket,
        } => {
            cli::run_recording_cmd(&subcommand, &args, socket.as_deref());
        }
        cli::Command::History {
            subcommand,
            args,
            socket,
            json,
            confirmed,
        } => {
            cli::run_history_cmd(&subcommand, &args, socket.as_deref(), json, confirmed);
        }
        cli::Command::DumpDocs { pretty, doc_type } => {
            let tools = inspect_tools_without_runtime();
            cli::run_dump_docs_with_type(&tools, pretty, &doc_type);
        }
        cli::Command::Update { apply, json } => {
            cli::run_update_cmd(apply, json);
        }
        cli::Command::CheckUpdate { json, no_cache } => {
            cli::run_check_update_cmd(json, no_cache);
        }
        cli::Command::Channel {
            subcommand,
            value,
            json,
        } => {
            cli::run_channel_cmd(&subcommand, value.as_deref(), json);
        }
        cli::Command::Doctor { json, fix } => {
            // Long-running interactive entry point — kick off the
            // background "new version available?" check so the banner
            // can land on stderr if the user is on an outdated install.
            // Skip the banner in --json mode so output stays parseable.
            if !json {
                version_check::maybe_announce_update();
            }
            cli::run_doctor_cmd(json, fix);
        }
        cli::Command::Diagnose => {
            cli::run_diagnose_cmd();
        }
        cli::Command::Test { json } => {
            return selftest::run_cmd(json);
        }
        cli::Command::Permissions { subcommand, json } => {
            cli::run_permissions_cmd(&subcommand, json);
        }
        cli::Command::PermissionsVnc { args } => {
            vnc_cli::run(&args);
        }
        cli::Command::Autostart { subcommand } => {
            autostart::run_autostart_cmd(&subcommand);
        }
        cli::Command::KwinCapture {
            subcommand,
            override_portal_deny,
        } => {
            cli::run_kwin_capture_cmd(&subcommand, override_portal_deny);
        }
        cli::Command::Skills { subcommand, flags } => {
            skills::run(&subcommand, &flags);
        }
        cli::Command::Extension { args } => {
            extension_manager::run(&args);
        }
        cli::Command::Perception { args } => {
            perception_cli::run(&args);
        }
        cli::Command::CursorTheme { args } => {
            run_cursor_theme_command(&args);
        }
        cli::Command::Config {
            subcommand,
            key,
            value,
            socket,
        } => {
            cli::run_config_cmd(
                subcommand.as_deref(),
                key.as_deref(),
                value.as_deref(),
                socket.as_deref(),
            );
        }
        cli::Command::Mcp {
            socket,
            direct,
            grants,
            text_only,
            live,
            legacy,
            session_idle_ttl_secs,
        } => {
            // A host-locked process never falls back to another surface.
            if let Some(grant) = live.filter(|grant| grant.pid.is_some()) {
                return live::main(grant, Vec::new(), session_idle_ttl_secs);
            }
            return match run_mcp(
                socket,
                direct,
                grants,
                text_only,
                live,
                legacy,
                session_idle_ttl_secs,
            ) {
                Ok(status) => status,
                Err(e) => {
                    eprintln!("cua-driver-rs: {e}");
                    1
                }
            };
        }
    }
    0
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

/// The packed `apps` and `computer` surface is the default MCP surface across
/// all three OSes: direct runtime on Linux/Windows, and stream-upgraded inside
/// signed `CuaDriver.app` on macOS so TCC attribution and ScreenCaptureKit
/// stay attached to the app bundle without re-prompting. Explicit legacy,
/// embedded, `--socket`, `--text-only`, envelope, or history-preview selectors
/// keep the full legacy tool list.
fn mcp_serves_packed_surface(
    socket: Option<&str>,
    embedded: bool,
    legacy: bool,
    text_only: bool,
    envelopes: bool,
    history_preview: bool,
) -> bool {
    socket.is_none() && !embedded && !legacy && !text_only && !envelopes && !history_preview
}

/// Returns the process exit status.
fn run_mcp(
    socket: Option<String>,
    direct: bool,
    grants: Vec<String>,
    text_only: bool,
    live: Option<live::Grant>,
    legacy: bool,
    session_idle_ttl_secs: Option<String>,
) -> anyhow::Result<i32> {
    let startup_started = std::time::Instant::now();
    // Typed envelopes are answered or relayed outside the stdio loops that
    // enforce `--text-only`, so combining them could let an image through.
    if text_only && crate::mcp_envelope::configured()? {
        anyhow::bail!("--text-only cannot be combined with CUA_DRIVER_MCP_ENVELOPES=1");
    }
    // Long-running MCP proxy — kick off the background update check
    // before connecting to or launching the daemon.
    version_check::maybe_announce_update();
    let direct_runtime = mcp_uses_direct_runtime(socket.as_deref(), direct)?;
    let packed = mcp_serves_packed_surface(
        socket.as_deref(),
        cua_driver_core::embedded_mode(),
        legacy,
        text_only,
        crate::mcp_envelope::configured()?,
        history_runtime::preview_admitted_preference(),
    );
    if direct_runtime {
        if !packed && live.is_none() {
            configure_startup_permission_mode(
                None,
                false,
                None,
                false,
                &grants,
                session_idle_ttl_secs.as_deref(),
            )?;
        }
        telemetry::capture_mcp_startup_completed(
            "sdk_owned_runtime",
            "not_applicable",
            true,
            "none",
            startup_started.elapsed(),
        );
        if packed || live.is_some() {
            // `--live` and `--foreground` refuse every legacy selector at
            // parse time, so they always reach this surface.
            let grant = live.unwrap_or_default();
            return Ok(live::main(grant, grants, session_idle_ttl_secs));
        }
        run_mcp_direct(text_only).map(|()| 0)
    } else {
        if let Some(raw_ttl) = session_idle_ttl_secs.as_deref() {
            cua_driver_core::session::parse_session_idle_ttl_secs(raw_ttl)
                .map_err(anyhow::Error::msg)?;
            anyhow::bail!(
                "--session-idle-ttl-secs configures the runtime and is supported on `cua-driver serve` and direct `cua-driver mcp --direct`; start `cua-driver serve --session-idle-ttl-secs <seconds>` and connect with `cua-driver mcp --socket <path>`"
            );
        }
        if packed || live.is_some() {
            let grant = live.unwrap_or_default();
            cli::run_packed_mcp_via_daemon_proxy(
                socket,
                &grants,
                grant,
                |daemon, success, reason| {
                    telemetry::capture_mcp_startup_completed(
                        "daemon_proxy",
                        daemon.telemetry_value(),
                        success,
                        reason,
                        startup_started.elapsed(),
                    )
                },
            )
            .map(|()| 0)
        } else {
            cli::run_mcp_via_daemon_proxy(socket, &grants, text_only, |daemon, success, reason| {
                telemetry::capture_mcp_startup_completed(
                    "daemon_proxy",
                    daemon.telemetry_value(),
                    success,
                    reason,
                    startup_started.elapsed(),
                )
            })
            .map(|()| 0)
        }
    }
}
