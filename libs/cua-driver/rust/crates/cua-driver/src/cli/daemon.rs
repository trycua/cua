// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Starting a daemon for an MCP client, proxying to it, and replacing an idle
//! one that is older than this CLI.

use crate::serve::{default_socket_path, is_daemon_listening};
use cua_driver_core::daemon::{
    probe_presence, send_request_with_timeout, DaemonPresence, DaemonRequest, DaemonResponse,
};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Run `program` silently; true when it exits successfully.
fn succeeds(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Closed, content-free reason a daemon launch failed or timed out. It is
/// the only extra detail MCP start-up telemetry carries; no paths, errors or
/// other text ever cross into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Some reasons are platform-specific.
pub enum LaunchDaemonReason {
    /// `/usr/bin/open` could not be started.
    ExecFailed,
    /// The app bundle is not at the expected path.
    AppBundleMissing,
    /// `open` ran but exited with an error (LaunchServices refused).
    OpenExitedNonzero,
    /// The daemon never created its socket in time.
    SocketNeverAppeared,
    /// The socket exists but nothing answered in time.
    SocketNotAnswering,
    /// The driver's own executable path could not be found.
    ExecutableUnavailable,
    /// Starting the daemon process failed.
    SpawnFailed,
    /// The macOS LaunchAgent is installed but not loaded.
    LaunchAgentNotLoaded,
    /// A launch grant was requested, but the LaunchAgent starts the daemon.
    LaunchAgentIgnoresGrants,
}

impl LaunchDaemonReason {
    pub const fn telemetry_value(self) -> &'static str {
        match self {
            Self::ExecFailed => "exec_failed",
            Self::AppBundleMissing => "app_bundle_missing",
            Self::OpenExitedNonzero => "open_exited_nonzero",
            Self::SocketNeverAppeared => "socket_never_appeared",
            Self::SocketNotAnswering => "socket_not_answering",
            Self::ExecutableUnavailable => "executable_unavailable",
            Self::SpawnFailed => "spawn_failed",
            Self::LaunchAgentNotLoaded => "launch_agent_not_loaded",
            Self::LaunchAgentIgnoresGrants => "launch_agent_ignores_grants",
        }
    }
}

/// A daemon that could not be started.
#[derive(Debug)]
pub struct LaunchDaemonError {
    timed_out: bool,
    reason: LaunchDaemonReason,
    message: String,
}

impl LaunchDaemonError {
    fn failed(reason: LaunchDaemonReason, message: String) -> Self {
        Self {
            timed_out: false,
            reason,
            message,
        }
    }
}

impl std::fmt::Display for LaunchDaemonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LaunchDaemonError {}

/// Wait until a daemon answers on `socket_path`, or explain the timeout with
/// `message`.
fn wait_for_daemon(
    socket_path: &str,
    timeout_secs: u64,
    message: impl FnOnce() -> String,
) -> Result<(), LaunchDaemonError> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if is_daemon_listening(socket_path) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(LaunchDaemonError {
        timed_out: true,
        reason: if std::path::Path::new(socket_path).exists() {
            LaunchDaemonReason::SocketNotAnswering
        } else {
            LaunchDaemonReason::SocketNeverAppeared
        },
        message: message(),
    })
}

/// Start the installed app through LaunchServices, so the daemon has the
/// app's own TCC identity, and wait for it to answer.
#[cfg(target_os = "macos")]
pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> Result<(), LaunchDaemonError> {
    let default_socket = socket_path == default_socket_path();
    // Starting the installed LaunchAgent keeps its `serve` flags; opening the
    // bundle would start a second daemon in the default mode.
    if default_socket && restart_managed_daemon_if_present(grants)? {
        return wait_for_daemon(socket_path, timeout_secs, || {
            format!(
                "started the {} LaunchAgent, but the daemon did not appear on {socket_path} \
                 within {timeout_secs}s",
                LaunchAgent::installed().label
            )
        });
    }

    let app_name = crate::bundle::app_name();
    let cli_name = crate::bundle::cli_name();
    let app_path = crate::bundle::app_bundle_path();
    let status = Command::new("/usr/bin/open")
        .args(daemon_launch_arguments(&app_path, socket_path, grants))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            LaunchDaemonError::failed(
                LaunchDaemonReason::ExecFailed,
                format!("failed to exec `/usr/bin/open`: {error}"),
            )
        })?;
    if !status.success() {
        let socket = if default_socket {
            String::new()
        } else {
            format!(" (socket {socket_path})")
        };
        return Err(LaunchDaemonError::failed(
            if std::path::Path::new(&app_path).exists() {
                LaunchDaemonReason::OpenExitedNonzero
            } else {
                LaunchDaemonReason::AppBundleMissing
            },
            format!(
                "launching `{app_path}` exited {:?}{socket}. Check that {app_name} is installed \
             at that path, then run `{cli_name} permissions grant`.",
                status.code(),
            ),
        ));
    }
    wait_for_daemon(socket_path, timeout_secs, || {
        format!(
            "daemon did not appear on {socket_path} within {timeout_secs}s. If this \
         is the first launch, grant Accessibility + Screen Recording to \
         {app_name}.app in System Settings and retry."
        )
    })
}

/// Start a daemon, through its installed autostart entry when it has one, and
/// wait for it to answer.
#[cfg(not(target_os = "macos"))]
pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> Result<(), LaunchDaemonError> {
    let executable = std::env::current_exe().map_err(|error| {
        LaunchDaemonError::failed(
            LaunchDaemonReason::ExecutableUnavailable,
            format!("current Cua Driver executable is unavailable: {error}"),
        )
    })?;
    if socket_path != default_socket_path() || !restart_managed_daemon_if_present(&executable) {
        cua_driver_core::process::ManagedChild::builder()
            .detached()
            .spawn(&executable, &daemon_process_arguments(socket_path, grants))
            .map_err(|error| {
                LaunchDaemonError::failed(
                    LaunchDaemonReason::SpawnFailed,
                    format!("failed to launch {} serve: {error}", executable.display()),
                )
            })?;
    }
    wait_for_daemon(socket_path, timeout_secs, || {
        format!("daemon did not appear on {socket_path} within {timeout_secs}s")
    })
}

fn daemon_process_arguments(socket_path: &str, grants: &[String]) -> Vec<String> {
    let mut args = vec!["serve".to_owned()];
    if socket_path != default_socket_path() {
        args.extend(["--socket".to_owned(), socket_path.to_owned()]);
    }
    for grant in grants {
        args.extend(["--grant".to_owned(), grant.clone()]);
    }
    args
}

#[cfg(target_os = "windows")]
fn restart_managed_daemon_if_present(executable: &std::path::Path) -> bool {
    let task = crate::bundle::autostart_task_name();
    succeeds("schtasks.exe", &["/Query", "/TN", task])
        && succeeds(executable, &["autostart", "kick"])
}

#[cfg(target_os = "linux")]
fn restart_managed_daemon_if_present(_executable: &std::path::Path) -> bool {
    let unit = if crate::bundle::is_local_installation() {
        "cua-driver-local.service"
    } else {
        "cua-driver.service"
    };
    succeeds("systemctl", &["--user", "is-enabled", unit])
        && succeeds("systemctl", &["--user", "restart", unit])
}

/// The LaunchAgent from the operate guide or `install-local.sh --autostart`.
#[cfg(target_os = "macos")]
struct LaunchAgent {
    label: &'static str,
    service: String,
}

#[cfg(target_os = "macos")]
impl LaunchAgent {
    fn installed() -> Self {
        let label = if crate::bundle::is_local_installation() {
            "com.trycua.cua-driver-local"
        } else {
            "com.trycua.cua-driver"
        };
        let uid = rustix::process::getuid().as_raw();
        Self {
            label,
            service: format!("gui/{uid}/{label}"),
        }
    }

    fn launchctl(&self, verb: &str) -> bool {
        succeeds("/bin/launchctl", &[verb, &self.service])
    }

    fn is_loaded(&self) -> bool {
        self.launchctl("print")
    }

    fn has_plist(&self) -> bool {
        std::env::var_os("HOME").is_some_and(|home| {
            std::path::Path::new(&home)
                .join("Library/LaunchAgents")
                .join(format!("{}.plist", self.label))
                .is_file()
        })
    }
}

/// `Ok(false)` only when no agent is installed. An agent that is installed but
/// not loaded is refused rather than loaded, so `launchctl unload` keeps the
/// daemon off.
#[cfg(target_os = "macos")]
fn restart_managed_daemon_if_present(grants: &[String]) -> Result<bool, LaunchDaemonError> {
    let agent = LaunchAgent::installed();
    let LaunchAgent { label, service } = &agent;
    if !agent.is_loaded() {
        if !agent.has_plist() {
            return Ok(false);
        }
        return Err(LaunchDaemonError::failed(
            LaunchDaemonReason::LaunchAgentNotLoaded,
            format!(
                "the {label} LaunchAgent is installed but not loaded; run \
                 `launchctl load \"$HOME/Library/LaunchAgents/{label}.plist\"` to start the daemon"
            ),
        ));
    }
    // The agent's daemon takes its own `serve` arguments, so a grant passed
    // here would be silently dropped.
    if !grants.is_empty() {
        return Err(LaunchDaemonError::failed(
            LaunchDaemonReason::LaunchAgentIgnoresGrants,
            format!(
                "the {label} LaunchAgent starts the daemon with its own `serve` arguments, \
                 so `--grant {}` cannot apply; add it to the agent's ProgramArguments instead",
                grants.join(" --grant ")
            ),
        ));
    }
    // Without `-k`, a daemon that is still starting is left alone.
    if agent.launchctl("kickstart") {
        return Ok(true);
    }
    // Opening the app instead would start a second daemon beside the agent.
    Err(LaunchDaemonError::failed(
        LaunchDaemonReason::SpawnFailed,
        format!(
            "`launchctl kickstart {service}` failed; run `launchctl print {service}` \
             to see why the {label} LaunchAgent cannot start"
        ),
    ))
}

/// `open` arguments that start this CLI's own bundle: by path, because a name
/// may resolve to another registered copy with other TCC grants; as a new
/// instance, because a running one would drop the arguments; in the background.
#[cfg(target_os = "macos")]
fn daemon_launch_arguments(app: &str, socket_path: &str, grants: &[String]) -> Vec<String> {
    let mut args = ["-n", "-g", app, "--args"].map(str::to_owned).to_vec();
    args.extend(daemon_process_arguments(socket_path, grants));
    args
}

/// How the daemon for an MCP client came up, for start-up telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Some outcomes are platform-specific.
pub enum McpDaemonStartup {
    AlreadyRunning,
    Launched,
    LaunchFailed,
    LaunchTimeout,
    Unreachable,
    UnsupportedRelaunch,
}

impl McpDaemonStartup {
    pub const fn telemetry_value(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "already_running",
            Self::Launched => "launched",
            Self::LaunchFailed => "launch_failed",
            Self::LaunchTimeout => "launch_timeout",
            Self::Unreachable => "unreachable",
            Self::UnsupportedRelaunch => "unsupported_relaunch",
        }
    }
}

/// Serve MCP stdio through a daemon with the full tool registry.
pub fn run_mcp_proxy(
    socket: Option<String>,
    grants: &[String],
    text_only: bool,
    on_startup: impl FnOnce(McpDaemonStartup, bool, &'static str),
) -> anyhow::Result<()> {
    let socket_path = socket.unwrap_or_else(default_socket_path);
    ensure_mcp_daemon(&socket_path, grants, on_startup)?;
    run_mcp_runtime(crate::proxy::run_proxy(socket_path, text_only, grants))
}

/// Deadline for each question to a possibly stale daemon, so MCP start-up
/// never hangs behind a wedged one.
const STALE_DAEMON_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an idle stale daemon has to release its socket, or be replaced by
/// a launchd-managed instance, after accepting a shutdown request.
const STALE_DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(5);

struct StaleDaemonInfo {
    driver_version: String,
    pid: u32,
    embedded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleDaemonStop {
    Stopped,
    AlreadyReplaced,
}

#[derive(Debug)]
enum StaleDaemonRestart {
    Restarted {
        previous_version: String,
    },
    Skipped {
        reason: String,
    },
    RestartStartFailed {
        previous_version: String,
        error: anyhow::Error,
    },
}

/// Ask a daemon one question with a short deadline.
fn ask(socket_path: &str, request: DaemonRequest) -> anyhow::Result<DaemonResponse> {
    send_request_with_timeout(socket_path, &request, STALE_DAEMON_PROBE_TIMEOUT)
}

fn active_session_count(result: &serde_json::Value) -> anyhow::Result<usize> {
    let sessions = result["sessions"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("sessions_list response omitted sessions array"))?;
    let reported = usize::try_from(result["count"].as_u64().unwrap_or(0))
        .map_err(|_| anyhow::anyhow!("sessions_list count overflow"))?;
    Ok(reported.max(sessions.len()))
}

fn read_active_session_count(socket_path: &str) -> anyhow::Result<usize> {
    let response = ask(socket_path, DaemonRequest::direct("sessions_list", None))?;
    if !response.ok {
        let error = response.error;
        anyhow::bail!(error.unwrap_or_else(|| "sessions_list request failed".to_owned()));
    }
    let result = response
        .result
        .ok_or_else(|| anyhow::anyhow!("sessions_list response omitted result"))?;
    active_session_count(&result)
}

/// `Ok((version, pid))` of a daemon that may be replaced without disturbing
/// anyone, or `Err` with why it must be left alone.
fn stale_daemon_to_restart(
    explicit_socket: bool,
    embedded: bool,
    can_auto_restart: bool,
    cli_version: &str,
    read_metadata: impl FnOnce() -> anyhow::Result<StaleDaemonInfo>,
    read_active_sessions: impl FnOnce() -> anyhow::Result<usize>,
    preflight_blocker: impl FnOnce() -> Option<String>,
) -> Result<(String, u32), String> {
    if explicit_socket {
        return Err("explicit --socket was provided; leaving the running daemon untouched".into());
    }
    if embedded {
        return Err("embedded mode does not auto-restart the host daemon".into());
    }
    if !can_auto_restart {
        return Err(
            "automatic daemon restart is only supported on macOS; restart the daemon manually"
                .into(),
        );
    }
    let StaleDaemonInfo {
        driver_version: version,
        pid,
        embedded,
    } = read_metadata().map_err(|error| format!("could not inspect daemon metadata ({error})"))?;
    if embedded {
        return Err("running daemon is in embedded mode; leaving it untouched".into());
    }
    if pid <= 1 {
        return Err(format!(
            "running daemon reported an invalid pid ({pid}); leaving it untouched"
        ));
    }
    if !crate::version_check::is_newer(cli_version, &version) {
        return Err(format!(
            "running daemon version {version} is not older than CLI version {cli_version}"
        ));
    }
    let active_sessions = read_active_sessions().map_err(|error| {
        format!("could not verify active sessions on daemon {version} ({error})")
    })?;
    if active_sessions > 0 {
        return Err(format!(
            "daemon version {version} has {active_sessions} active session(s); leaving it untouched"
        ));
    }
    if let Some(blocker) = preflight_blocker() {
        return Err(format!(
            "cannot auto-restart daemon version {version}: {blocker}"
        ));
    }
    Ok((version, pid))
}

/// Why a stopped daemon could not be started again, checked before stopping it.
#[cfg(target_os = "macos")]
fn restart_preflight_blocker(grants: &[String]) -> Option<String> {
    let agent = LaunchAgent::installed();
    let label = agent.label;
    if agent.is_loaded() {
        return (!grants.is_empty()).then(|| format!(
            "the {label} LaunchAgent starts the daemon with its own arguments and cannot preserve `--grant` on auto-restart"
        ));
    }
    if agent.has_plist() {
        return Some(format!(
            "the {label} LaunchAgent is installed but not loaded"
        ));
    }
    let app_path = crate::bundle::app_bundle_path();
    (!std::path::Path::new(&app_path).exists()).then(|| {
        format!(
            "{}.app is not installed at {app_path}",
            crate::bundle::app_name()
        )
    })
}

#[cfg(not(target_os = "macos"))]
fn restart_preflight_blocker(_grants: &[String]) -> Option<String> {
    Some("automatic daemon restart is only supported on macOS".to_owned())
}

/// How the daemon with `expected_pid` left its endpoint, or `None` while it
/// has not.
fn daemon_endpoint_released(socket_path: &str, expected_pid: u32) -> Option<StaleDaemonStop> {
    match probe_presence(socket_path) {
        DaemonPresence::Serving { pid, .. } if pid == expected_pid => None,
        DaemonPresence::Serving { .. } => Some(StaleDaemonStop::AlreadyReplaced),
        DaemonPresence::Starting { .. } => None,
        DaemonPresence::Absent | DaemonPresence::Stale { .. } => {
            #[cfg(unix)]
            let released =
                cua_driver_core::ipc::try_connect_unix(socket_path).is_err_and(|error| {
                    use std::io::ErrorKind;
                    matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    )
                });
            #[cfg(not(unix))]
            let released = !is_daemon_listening(socket_path);
            released.then_some(StaleDaemonStop::Stopped)
        }
    }
}

fn wait_for_daemon_stopped_or_replaced(
    socket_path: &str,
    expected_pid: u32,
    timeout: Duration,
) -> anyhow::Result<StaleDaemonStop> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(outcome) = daemon_endpoint_released(socket_path, expected_pid) {
            return Ok(outcome);
        }
        if Instant::now() >= deadline {
            anyhow::bail!("daemon (pid {expected_pid}) did not release socket within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stop_stale_daemon(
    socket_path: &str,
    expected_pid: u32,
    timeout: Duration,
) -> anyhow::Result<StaleDaemonStop> {
    anyhow::ensure!(
        expected_pid > 1,
        "refusing to stop invalid daemon pid {expected_pid}"
    );
    let error_of = |response: DaemonResponse| {
        response
            .error
            .unwrap_or_else(|| "daemon shutdown request failed".to_owned())
    };
    let response = match ask(socket_path, crate::stop::shutdown_if_pid(expected_pid)) {
        Ok(response) => response,
        Err(error) => {
            return daemon_endpoint_released(socket_path, expected_pid).ok_or(error);
        }
    };
    if !response.ok {
        let message = error_of(response);
        if message.contains("daemon pid mismatch") {
            return Ok(StaleDaemonStop::AlreadyReplaced);
        }
        if !message.contains("Unknown method") {
            anyhow::bail!(message);
        }
        // An older daemon without `shutdown_if_pid`: check that the same pid
        // still serves before the unconditional shutdown.
        if let DaemonPresence::Serving { pid, .. } = probe_presence(socket_path) {
            if pid != expected_pid {
                return Ok(StaleDaemonStop::AlreadyReplaced);
            }
            let response = ask(socket_path, DaemonRequest::new("shutdown"))?;
            if !response.ok {
                anyhow::bail!(error_of(response));
            }
        }
    }
    wait_for_daemon_stopped_or_replaced(socket_path, expected_pid, timeout)
}

fn try_restart_stale_daemon(
    socket_path: &str,
    explicit_socket: bool,
    embedded: bool,
    grants: &[String],
) -> StaleDaemonRestart {
    let stale = stale_daemon_to_restart(
        explicit_socket,
        embedded,
        cfg!(target_os = "macos"),
        env!("CARGO_PKG_VERSION"),
        || {
            let metadata = ask(socket_path, DaemonRequest::metadata())?.into_metadata()?;
            Ok(StaleDaemonInfo {
                driver_version: metadata.driver_version,
                pid: metadata.pid,
                embedded: metadata.embedded,
            })
        },
        || read_active_session_count(socket_path),
        || restart_preflight_blocker(grants),
    );
    let (previous_version, pid) = match stale {
        Ok(stale) => stale,
        Err(reason) => return StaleDaemonRestart::Skipped { reason },
    };
    if let Err(error) = stop_stale_daemon(socket_path, pid, STALE_DAEMON_STOP_TIMEOUT) {
        return StaleDaemonRestart::Skipped {
            reason: format!(
                "could not cleanly stop stale daemon version {previous_version} ({error})"
            ),
        };
    }
    match ensure_mcp_daemon(socket_path, grants, |_, _, _| {}) {
        Ok(()) => StaleDaemonRestart::Restarted { previous_version },
        Err(error) => StaleDaemonRestart::RestartStartFailed {
            previous_version,
            error,
        },
    }
}

async fn resolve_packed_mcp_proxy<ProxyFut, RestartFut, LegacyFut>(
    grant: crate::live::Grant,
    cli_name: &str,
    cli_version: &str,
    mut proxy_once: impl FnMut(crate::live::Grant) -> ProxyFut,
    probe_and_restart: impl FnOnce() -> RestartFut,
    run_legacy: impl FnOnce() -> LegacyFut,
) -> anyhow::Result<()>
where
    ProxyFut: std::future::Future<Output = anyhow::Result<crate::live::ProxyOutcome>>,
    RestartFut: std::future::Future<Output = anyhow::Result<StaleDaemonRestart>>,
    LegacyFut: std::future::Future<Output = anyhow::Result<()>>,
{
    match proxy_once(grant).await? {
        crate::live::ProxyOutcome::Completed => return Ok(()),
        crate::live::ProxyOutcome::Unsupported => {}
    }

    let fallback_reason = match probe_and_restart().await? {
        StaleDaemonRestart::Restarted { previous_version } => {
            eprintln!(
                "{cli_name}: restarted idle stale daemon ({previous_version} < {cli_version}); retrying packed MCP mode."
            );
            match proxy_once(grant).await? {
                crate::live::ProxyOutcome::Completed => return Ok(()),
                crate::live::ProxyOutcome::Unsupported => format!(
                    "restarted daemon (was {previous_version}) still lacks packed MCP support; ensure the installed daemon matches CLI version {cli_version}"
                ),
            }
        }
        StaleDaemonRestart::Skipped { reason } => reason,
        StaleDaemonRestart::RestartStartFailed {
            previous_version,
            error,
        } => {
            return Err(error.context(format!(
                "stopped stale daemon ({previous_version}) to enable packed MCP, but failed to start replacement daemon"
            )));
        }
    };

    anyhow::ensure!(
        grant == crate::live::Grant::default(),
        "cannot preserve the live grant on this daemon, please restart it"
    );
    eprintln!(
        "{cli_name}: running daemon does not support packed MCP ({fallback_reason}); falling back to legacy MCP proxy."
    );
    run_legacy().await
}

/// Serve MCP stdio through a daemon with the packed surface, so TCC
/// attribution and ScreenCaptureKit stay inside the signed macOS app. When the
/// default daemon is idle and too old for it, restart it once before falling
/// back to the full registry.
pub fn run_packed_mcp_proxy(
    socket: Option<String>,
    grants: &[String],
    grant: crate::live::Grant,
    on_startup: impl FnOnce(McpDaemonStartup, bool, &'static str),
) -> anyhow::Result<()> {
    let explicit_socket = socket.is_some();
    let socket_path = socket.unwrap_or_else(default_socket_path);
    ensure_mcp_daemon(&socket_path, grants, on_startup)?;
    let (socket, embedded) = (&socket_path, cua_driver_core::embedded_mode());
    run_mcp_runtime(resolve_packed_mcp_proxy(
        grant,
        crate::bundle::cli_name(),
        env!("CARGO_PKG_VERSION"),
        |grant| crate::live::proxy(socket, grant),
        || {
            let (socket, grants) = (socket.clone(), grants.to_vec());
            async move {
                Ok(tokio::task::spawn_blocking(move || {
                    try_restart_stale_daemon(&socket, explicit_socket, embedded, &grants)
                })
                .await?)
            }
        },
        || crate::proxy::run_proxy(socket.clone(), false, grants),
    ))
}

/// Check that every `--grant` requested by the caller is already active on a
/// running daemon. Fails closed when the daemon is unreachable, omits
/// `launch_grants` (older daemon), or lacks any requested grant.
fn verify_running_daemon_grants(
    socket_path: &str,
    requested: &[String],
    read_active: impl FnOnce() -> anyhow::Result<Option<std::collections::BTreeSet<String>>>,
) -> anyhow::Result<()> {
    use cua_driver_core::authorization::{launch_grant_cli_name, normalize_launch_grant};

    let mut needed = std::collections::BTreeSet::new();
    for grant in requested {
        let canonical = normalize_launch_grant(grant).map_err(anyhow::Error::msg)?;
        needed.insert(canonical);
    }
    let active = match read_active() {
        Ok(Some(active)) => active,
        Ok(None) => anyhow::bail!(
            "--grant configures a newly launched runtime and the daemon already listening on \
             {socket_path} did not report active launch_grants; run `cua-driver stop` and restart \
             it with the same --grant option"
        ),
        Err(error) => anyhow::bail!(
            "--grant configures a newly launched runtime and could not verify active grants on \
             the daemon already listening on {socket_path} ({error}); run `cua-driver stop` and \
             restart it with the same --grant option"
        ),
    };
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|grant| !active.contains(*grant))
        .map(launch_grant_cli_name)
        .collect();
    if !missing.is_empty() {
        let flags = missing
            .iter()
            .map(|grant| format!("--grant {grant}"))
            .collect::<Vec<_>>()
            .join(" ");
        anyhow::bail!(
            "daemon already listening on {socket_path} is missing requested grant(s): {}; \
             --grant configures a newly launched runtime and cannot modify it. Run \
             `cua-driver stop` and restart it with `{flags}`",
            missing.join(", ")
        );
    }
    Ok(())
}

/// Make sure a daemon with `grants` serves `socket_path`, starting one on
/// macOS. Start-up and recovery share these rules. `on_startup` hears the
/// outcome once: how the daemon came up, whether it did, and the failure's
/// telemetry label.
pub(crate) fn ensure_mcp_daemon(
    socket_path: &str,
    grants: &[String],
    on_startup: impl FnOnce(McpDaemonStartup, bool, &'static str),
) -> anyhow::Result<()> {
    use McpDaemonStartup as Startup;
    for grant in grants {
        cua_driver_core::authorization::normalize_launch_grant(grant)
            .map_err(anyhow::Error::msg)?;
    }
    if is_daemon_listening(socket_path) {
        let verified = if grants.is_empty() {
            Ok(())
        } else {
            verify_running_daemon_grants(socket_path, grants, || {
                cua_driver_core::daemon::request_authorization_status(socket_path).map(|status| {
                    cua_driver_core::authorization::launch_grants_from_status(&status)
                })
            })
        };
        on_startup(Startup::AlreadyRunning, verified.is_ok(), "none");
        return verified;
    }
    // Never replace an embedded host's TCC identity by launching the
    // standalone app.
    if cua_driver_core::embedded_mode() {
        on_startup(Startup::Unreachable, false, "none");
        anyhow::bail!(
            "no Cua Driver daemon listening on {socket_path}. Start one with \
             `cua-driver serve --socket {socket_path}` and retry. Embedded hosts \
             must spawn `cua-driver serve --embedded` before starting the MCP proxy."
        );
    }
    if !cfg!(target_os = "macos") {
        on_startup(Startup::UnsupportedRelaunch, false, "none");
        anyhow::bail!(
            "no Cua Driver daemon listening on {socket_path}. Start one in \
                 your interactive session — on Windows run \
                 `cua-driver autostart enable && cua-driver autostart kick`; \
                 on Linux run `cua-driver serve &` in the user's session. \
                 Then re-run `cua-driver mcp`."
        );
    }
    #[cfg(target_os = "macos")]
    let app_name = crate::bundle::app_name();
    #[cfg(target_os = "macos")]
    eprintln!(
        "{}: mcp launched without {app_name}.app's TCC grants; \
         auto-launching the installed {app_name}.app daemon \
         and proxying MCP requests through it.",
        crate::bundle::cli_name()
    );
    let launched = launch_daemon_and_wait(socket_path, 10, grants);
    let (startup, reason) = match &launched {
        Ok(()) => (Startup::Launched, "none"),
        Err(error) if error.timed_out => (Startup::LaunchTimeout, error.reason.telemetry_value()),
        Err(error) => (Startup::LaunchFailed, error.reason.telemetry_value()),
    };
    on_startup(startup, launched.is_ok(), reason);
    Ok(launched?)
}

pub(crate) fn run_mcp_runtime<T>(future: impl std::future::Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let result = rt.block_on(future);
    // Tokio stdin can leave an uncancellable blocking read on shutdown.
    rt.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_launch_timeout_says_whether_a_socket_appeared() {
        let timeout = |socket: &std::path::Path| {
            let socket = socket.to_str().unwrap();
            let error = wait_for_daemon(socket, 0, || "late".into()).unwrap_err();
            assert!(error.timed_out && error.to_string() == "late");
            error.reason.telemetry_value()
        };
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            timeout(&directory.path().join("missing.sock")),
            "socket_never_appeared"
        );
        assert_eq!(timeout(directory.path()), "socket_not_answering");
    }

    #[test]
    fn verify_running_daemon_grants_is_idempotent_and_fails_closed() {
        use std::collections::BTreeSet;
        let with_grant = || Ok(Some(BTreeSet::from([String::from("existing_profile")])));
        let empty = || Ok(Some(BTreeSet::new()));

        assert!(
            verify_running_daemon_grants("/s", &args(&["existing-profile"]), with_grant).is_ok()
        );
        assert!(verify_running_daemon_grants(
            "/s",
            &args(&["existing_profile", "existing-profile"]),
            with_grant,
        )
        .is_ok());

        let missing = verify_running_daemon_grants("/s", &args(&["existing-profile"]), empty)
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("missing requested grant(s): existing-profile"),
            "{missing}"
        );
        assert!(missing.contains("cua-driver stop"), "{missing}");
        assert!(missing.contains("--grant existing-profile"), "{missing}");

        let omitted = verify_running_daemon_grants("/s", &args(&["existing-profile"]), || Ok(None))
            .unwrap_err()
            .to_string();
        assert!(omitted.contains("launch_grants"), "{omitted}");

        let unreachable = verify_running_daemon_grants("/s", &args(&["existing-profile"]), || {
            Err(anyhow::anyhow!("timeout"))
        })
        .unwrap_err()
        .to_string();
        assert!(unreachable.contains("could not verify"), "{unreachable}");

        let unknown = verify_running_daemon_grants("/s", &args(&["bogus"]), || {
            panic!("unknown grant should fail before querying daemon")
        })
        .unwrap_err()
        .to_string();
        assert!(unknown.contains("unknown launch grant"), "{unknown}");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_mcp_daemon_accepts_running_daemon_with_matching_grant_and_rejects_missing() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        fn spawn_status_server(
            socket_path: &std::path::Path,
            payload: serde_json::Value,
        ) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
            let listener = UnixListener::bind(socket_path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                            let mut line = String::new();
                            let read = BufReader::new(&stream).read_line(&mut line);
                            if read.is_ok_and(|n| n > 0) {
                                let reply = if line.contains("\"list\"") {
                                    serde_json::json!({"ok": true, "result": []})
                                } else if line.contains("\"authorization_status\"") {
                                    serde_json::json!({"ok": true, "result": payload})
                                } else {
                                    continue;
                                };
                                let _ = writeln!(stream, "{reply}");
                                let _ = stream.flush();
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            (stop, handle)
        }

        let dir = tempfile::tempdir().unwrap();
        let ok_sock = dir.path().join("ok.sock");
        let (stop_ok, handle_ok) = spawn_status_server(
            &ok_sock,
            serde_json::json!({"launch_grants": ["existing_profile"]}),
        );
        assert!(crate::serve::is_daemon_listening(ok_sock.to_str().unwrap()));
        let mut recorded = None;
        let res = ensure_mcp_daemon(
            ok_sock.to_str().unwrap(),
            &args(&["existing-profile"]),
            |startup, success, _| recorded = Some((startup, success)),
        );
        stop_ok.store(true, Ordering::Relaxed);
        let _ = handle_ok.join();
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(recorded, Some((McpDaemonStartup::AlreadyRunning, true)));

        let miss_sock = dir.path().join("miss.sock");
        let (stop_miss, handle_miss) =
            spawn_status_server(&miss_sock, serde_json::json!({"launch_grants": []}));
        assert!(crate::serve::is_daemon_listening(
            miss_sock.to_str().unwrap()
        ));
        let mut recorded = None;
        let err = ensure_mcp_daemon(
            miss_sock.to_str().unwrap(),
            &args(&["existing-profile"]),
            |startup, success, _| recorded = Some((startup, success)),
        )
        .unwrap_err()
        .to_string();
        stop_miss.store(true, Ordering::Relaxed);
        let _ = handle_miss.join();
        assert!(err.contains("existing-profile"), "{err}");
        assert_eq!(recorded, Some((McpDaemonStartup::AlreadyRunning, false)));
    }

    #[test]
    fn ensure_mcp_daemon_rejects_unknown_grant_when_daemon_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.sock");
        let mut called = false;
        let err = ensure_mcp_daemon(
            absent.to_str().unwrap(),
            &args(&["existing-profile", "bogus-grant"]),
            |_, _, _| called = true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown launch grant"), "{err}");
        assert!(err.contains("bogus-grant"), "{err}");
        assert!(!called, "invalid grant must fail before daemon startup");
        assert!(!absent.exists());
    }

    #[test]
    fn daemon_launch_preserves_every_grant_and_custom_socket() {
        let grants = args(&["capability:a", "capability:b"]);
        let launch = daemon_process_arguments("/tmp/driver-test.sock", &grants);
        assert!(launch
            .windows(2)
            .any(|pair| pair == ["--grant", "capability:a"]));
        assert!(launch
            .windows(2)
            .any(|pair| pair == ["--grant", "capability:b"]));
        assert!(launch
            .windows(2)
            .any(|pair| pair == ["--socket", "/tmp/driver-test.sock"]));
    }

    /// The daemon must be launched from the exact installed bundle path. `open -a
    /// CuaDriver` lets LaunchServices pick any registered copy named CuaDriver
    /// (an old version in the Trash or a benchmark folder), which then owns the
    /// permission prompts and the System Settings entry.
    #[cfg(target_os = "macos")]
    #[test]
    fn daemon_launch_targets_the_exact_bundle_path_not_the_app_name() {
        let launch = daemon_launch_arguments(
            "/Applications/CuaDriver.app",
            &crate::serve::default_socket_path(),
            &[],
        );
        assert_eq!(
            launch,
            ["-n", "-g", "/Applications/CuaDriver.app", "--args", "serve"]
        );
        assert!(!launch.contains(&"-a".to_owned()));
        assert!(!launch.contains(&"CuaDriver".to_owned()));
    }

    #[test]
    fn active_session_count_fails_closed_on_malformed_or_nonzero_payloads() {
        assert_eq!(
            active_session_count(&serde_json::json!({"sessions": [], "count": 0})).unwrap(),
            0
        );
        assert_eq!(
            active_session_count(&serde_json::json!({"sessions": []})).unwrap(),
            0
        );
        assert_eq!(
            active_session_count(&serde_json::json!({"sessions": [], "count": 2})).unwrap(),
            2
        );
        assert_eq!(
            active_session_count(&serde_json::json!({
                "sessions": [{"state": "ending"}],
                "count": 0
            }))
            .unwrap(),
            1
        );
        assert!(active_session_count(&serde_json::json!({"count": 0})).is_err());
        assert!(active_session_count(&serde_json::json!({"sessions": null})).is_err());
    }

    #[test]
    fn a_launch_that_may_not_restart_probes_nothing() {
        for (explicit_socket, embedded, can_auto_restart, reason) in [
            (true, false, true, "explicit --socket"),
            (false, true, true, "embedded mode"),
            (false, false, false, "only supported on macOS"),
        ] {
            let skipped = stale_daemon_to_restart(
                explicit_socket,
                embedded,
                can_auto_restart,
                "0.86.0",
                || panic!("must not probe metadata"),
                || panic!("must not probe sessions"),
                || panic!("must not run restart preflight"),
            );
            assert!(skipped.unwrap_err().contains(reason));
        }
    }

    #[test]
    fn only_an_idle_older_standalone_daemon_is_restarted() {
        let daemon = |version: &str, pid, embedded| {
            Ok(StaleDaemonInfo {
                driver_version: version.to_owned(),
                pid,
                embedded,
            })
        };
        let decide = |metadata, sessions: Option<anyhow::Result<usize>>, blocker: Option<&str>| {
            stale_daemon_to_restart(
                false,
                false,
                true,
                "0.86.0",
                || metadata,
                || sessions.expect("must not query sessions"),
                || blocker.map(str::to_owned),
            )
        };
        let old = || daemon("0.79.0", 4242, false);
        assert_eq!(
            decide(old(), Some(Ok(0)), None),
            Ok(("0.79.0".to_owned(), 4242))
        );
        for (metadata, reason) in [
            (daemon("0.86.0", 4242, false), "is not older"),
            (daemon("0.87.0", 4242, false), "is not older"),
            (daemon("0.79.0", 4242, true), "embedded mode"),
            (daemon("0.79.0", 0, false), "invalid pid"),
            (daemon("0.79.0", 1, false), "invalid pid"),
            (Err(anyhow::anyhow!("timeout")), "timeout"),
        ] {
            let skipped = decide(metadata, None, None).unwrap_err();
            assert!(skipped.contains(reason), "{skipped}");
        }
        for (sessions, blocker, reason) in [
            (Ok(1), None, "1 active session"),
            (
                Err(anyhow::anyhow!("Unknown method")),
                None,
                "Unknown method",
            ),
            (Ok(0), Some("agent not loaded"), "agent not loaded"),
        ] {
            let skipped = decide(old(), Some(sessions), blocker).unwrap_err();
            assert!(skipped.contains(reason), "{skipped}");
        }
    }

    #[test]
    fn resolve_packed_mcp_proxy_retries_once_after_restart_and_falls_back_safely() {
        use crate::live::{Grant, ProxyOutcome};
        use std::cell::Cell;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        // 1. Immediate packed success: never restarts or falls back.
        let attempts = Cell::new(0);
        rt.block_on(resolve_packed_mcp_proxy(
            Grant::default(),
            "cua-driver",
            "0.86.0",
            |_| {
                attempts.set(attempts.get() + 1);
                async { Ok(ProxyOutcome::Completed) }
            },
            || async { panic!("must not restart when packed proxy succeeds") },
            || async { panic!("must not fall back when packed proxy succeeds") },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 1);

        // 2. Unsupported -> restarted -> retry succeeds (even with non-default live grant).
        let attempts = Cell::new(0);
        let grant = Grant {
            allow_foreground: true,
            ..Default::default()
        };
        rt.block_on(resolve_packed_mcp_proxy(
            grant,
            "cua-driver",
            "0.86.0",
            |g| {
                assert_eq!(g, grant);
                let n = attempts.get();
                attempts.set(n + 1);
                async move {
                    if n == 0 {
                        Ok(ProxyOutcome::Unsupported)
                    } else {
                        Ok(ProxyOutcome::Completed)
                    }
                }
            },
            || async {
                Ok(StaleDaemonRestart::Restarted {
                    previous_version: "0.79.0".to_owned(),
                })
            },
            || async { panic!("must not fall back when retry succeeds") },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 2);

        // 3. Unsupported -> restarted -> still unsupported: retries once, then falls back.
        let attempts = Cell::new(0);
        let legacy_called = Cell::new(false);
        rt.block_on(resolve_packed_mcp_proxy(
            Grant::default(),
            "cua-driver",
            "0.86.0",
            |_| {
                attempts.set(attempts.get() + 1);
                async { Ok(ProxyOutcome::Unsupported) }
            },
            || async {
                Ok(StaleDaemonRestart::Restarted {
                    previous_version: "0.79.0".to_owned(),
                })
            },
            || {
                legacy_called.set(true);
                async { Ok(()) }
            },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 2);
        assert!(legacy_called.get());

        // 4. Non-default live grant refuses silent legacy fallback when restart is skipped.
        let err = rt
            .block_on(resolve_packed_mcp_proxy(
                grant,
                "cua-driver",
                "0.86.0",
                |_| async { Ok(ProxyOutcome::Unsupported) },
                || async {
                    Ok(StaleDaemonRestart::Skipped {
                        reason: "explicit --socket was provided".to_owned(),
                    })
                },
                || async { panic!("must not fall back with non-default live grant") },
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot preserve the live grant"), "{err}");

        // 5. Skipped restart with default grant falls back cleanly without a second packed attempt.
        let attempts = Cell::new(0);
        let legacy_called = Cell::new(false);
        rt.block_on(resolve_packed_mcp_proxy(
            Grant::default(),
            "cua-driver",
            "0.86.0",
            |_| {
                attempts.set(attempts.get() + 1);
                async { Ok(ProxyOutcome::Unsupported) }
            },
            || async {
                Ok(StaleDaemonRestart::Skipped {
                    reason: "1 active session".to_owned(),
                })
            },
            || {
                legacy_called.set(true);
                async { Ok(()) }
            },
        ))
        .unwrap();
        assert_eq!(attempts.get(), 1);
        assert!(legacy_called.get());

        // 6. Restart stopped old daemon, replacement start failed: surfaces error without legacy fallback.
        let err = rt
            .block_on(resolve_packed_mcp_proxy(
                Grant::default(),
                "cua-driver",
                "0.86.0",
                |_| async { Ok(ProxyOutcome::Unsupported) },
                || async {
                    Ok(StaleDaemonRestart::RestartStartFailed {
                        previous_version: "0.79.0".to_owned(),
                        error: anyhow::anyhow!("app bundle missing"),
                    })
                },
                || async { panic!("must not fall back when replacement failed to start") },
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to start replacement daemon"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn explicit_socket_skips_stale_daemon_restart_without_touching_socket() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("explicit.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let req_count = requests.clone();
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut line = String::new();
                        if BufReader::new(&stream).read_line(&mut line).is_ok() {
                            req_count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let outcome = try_restart_stale_daemon(sock.to_str().unwrap(), true, false, &[]);
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        match outcome {
            StaleDaemonRestart::Skipped { reason } => {
                assert!(reason.contains("explicit --socket"), "{reason}");
            }
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_stale_daemon_uses_pid_bound_shutdown_and_handles_mismatch_and_legacy_fallback() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        fn spawn_mock(
            socket_path: &std::path::Path,
            handler: impl Fn(&str) -> (serde_json::Value, bool) + Send + 'static,
        ) -> (Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
            let listener = UnixListener::bind(socket_path).unwrap();
            let path = socket_path.to_path_buf();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_ref = seen.clone();
            let handle = std::thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                    let mut line = String::new();
                    if BufReader::new(&stream)
                        .read_line(&mut line)
                        .is_ok_and(|n| n > 0)
                    {
                        seen_ref.lock().unwrap().push(line.trim().to_owned());
                        let (reply, exit_now) = handler(&line);
                        let _ = writeln!(stream, "{reply}");
                        let _ = stream.flush();
                        if exit_now {
                            drop(stream);
                            drop(listener);
                            let _ = std::fs::remove_file(&path);
                            return;
                        }
                    }
                }
            });
            (seen, handle)
        }

        let dir = tempfile::tempdir().unwrap();

        // Invalid PIDs fail closed before touching any socket.
        assert!(
            stop_stale_daemon("/nonexistent", 0, std::time::Duration::from_millis(50)).is_err()
        );
        assert!(
            stop_stale_daemon("/nonexistent", 1, std::time::Duration::from_millis(50)).is_err()
        );

        // Matching shutdown_if_pid stops the mock daemon cleanly.
        let ok_sock = dir.path().join("ok-stop.sock");
        let (seen, handle) = spawn_mock(&ok_sock, |line| {
            if line.contains("\"shutdown_if_pid\"") && line.contains("4242") {
                (
                    serde_json::json!({"ok": true, "result": {"shutdown": true}}),
                    true,
                )
            } else {
                (
                    serde_json::json!({"ok": false, "error": "unexpected"}),
                    false,
                )
            }
        });
        let outcome = stop_stale_daemon(
            ok_sock.to_str().unwrap(),
            4242,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, StaleDaemonStop::Stopped);
        assert_eq!(seen.lock().unwrap().len(), 1);

        // PID mismatch means another process already replaced the daemon.
        let mismatch_sock = dir.path().join("mismatch.sock");
        let (_seen, handle) = spawn_mock(&mismatch_sock, |_| {
            (
                serde_json::json!({
                    "ok": false,
                    "error": "daemon pid mismatch (expected 4242, found 9999)",
                    "exit_code": 1
                }),
                true,
            )
        });
        let outcome = stop_stale_daemon(
            mismatch_sock.to_str().unwrap(),
            4242,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, StaleDaemonStop::AlreadyReplaced);

        // Pre-shutdown_if_pid daemon: re-verifies metadata pid and falls back to `shutdown`.
        let legacy_sock = dir.path().join("legacy-stop.sock");
        let (seen, handle) = spawn_mock(&legacy_sock, |line| {
            if line.contains("\"shutdown_if_pid\"") {
                (
                    serde_json::json!({
                        "ok": false,
                        "error": "Unknown method: shutdown_if_pid",
                        "exit_code": 65
                    }),
                    false,
                )
            } else if line.contains("\"metadata\"") {
                (
                    serde_json::json!({
                        "ok": true,
                        "result": {
                            "driver_version": "0.10.0",
                            "contract_version": "1",
                            "tools_list_schema_version": "1",
                            "capability_version": "1",
                            "mcp_protocol_version": "2025-06-18",
                            "pid": 4242,
                            "embedded": false
                        }
                    }),
                    false,
                )
            } else if line.contains("\"shutdown\"") {
                (
                    serde_json::json!({"ok": true, "result": {"shutdown": true}}),
                    true,
                )
            } else {
                (
                    serde_json::json!({"ok": false, "error": "unexpected"}),
                    false,
                )
            }
        });
        let outcome = stop_stale_daemon(
            legacy_sock.to_str().unwrap(),
            4242,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, StaleDaemonStop::Stopped);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].contains("shutdown_if_pid"));
        assert!(calls[1].contains("metadata"));
        assert!(calls[2].contains("\"shutdown\""));
    }
}
