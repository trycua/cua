// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Starting a daemon for an MCP client and proxying to it.

use crate::serve::{default_socket_path, is_daemon_listening};
use cua_driver_core::ipc::lanes::LiveGrant as Grant;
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

/// Wait until a daemon answers on `socket_path`, or explain the timeout with
/// `message`.
fn wait_for_daemon(
    socket_path: &str,
    timeout_secs: u64,
    message: impl FnOnce() -> String,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if is_daemon_listening(socket_path) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(anyhow::Error::msg(message()))
}

/// Start the installed app through LaunchServices, so the daemon has the
/// app's own TCC identity, and wait for it to answer.
#[cfg(target_os = "macos")]
pub fn launch_daemon_and_wait(socket_path: &str, timeout_secs: u64) -> anyhow::Result<()> {
    let default_socket = socket_path == default_socket_path();
    // Starting the installed LaunchAgent keeps its `serve` flags; opening the
    // bundle would start a second daemon in the default mode.
    if default_socket && restart_managed_daemon_if_present()? {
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
        .args(daemon_launch_arguments(&app_path, socket_path))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| anyhow::anyhow!("failed to exec `/usr/bin/open`: {error}"))?;
    if !status.success() {
        let socket = if default_socket {
            String::new()
        } else {
            format!(" (socket {socket_path})")
        };
        anyhow::bail!(
            "launching `{app_path}` exited {:?}{socket}. Check that {app_name} is installed \
             at that path, then run `{cli_name} permissions grant`.",
            status.code(),
        );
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
pub fn launch_daemon_and_wait(socket_path: &str, timeout_secs: u64) -> anyhow::Result<()> {
    let executable = std::env::current_exe().map_err(|error| {
        anyhow::anyhow!("current Cua Driver executable is unavailable: {error}")
    })?;
    if socket_path != default_socket_path() || !restart_managed_daemon_if_present(&executable) {
        cua_driver_core::process::ManagedChild::builder()
            .detached()
            .spawn(&executable, daemon_process_arguments(socket_path))
            .map_err(|error| {
                anyhow::anyhow!("failed to launch {} serve: {error}", executable.display())
            })?;
    }
    wait_for_daemon(socket_path, timeout_secs, || {
        format!("daemon did not appear on {socket_path} within {timeout_secs}s")
    })
}

fn daemon_process_arguments(socket_path: &str) -> Vec<String> {
    let mut args = vec!["serve".to_owned()];
    if socket_path != default_socket_path() {
        args.extend(["--socket".to_owned(), socket_path.to_owned()]);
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
fn restart_managed_daemon_if_present() -> anyhow::Result<bool> {
    let agent = LaunchAgent::installed();
    let LaunchAgent { label, service } = &agent;
    if !agent.is_loaded() {
        if !agent.has_plist() {
            return Ok(false);
        }
        anyhow::bail!(
            "the {label} LaunchAgent is installed but not loaded; run \
                 `launchctl load \"$HOME/Library/LaunchAgents/{label}.plist\"` to start the daemon"
        );
    }
    // Without `-k`, a daemon that is still starting is left alone.
    if agent.launchctl("kickstart") {
        return Ok(true);
    }
    // Opening the app instead would start a second daemon beside the agent.
    anyhow::bail!(
        "`launchctl kickstart {service}` failed; run `launchctl print {service}` \
             to see why the {label} LaunchAgent cannot start"
    )
}

/// `open` arguments that start this CLI's own bundle: by path, because a name
/// may resolve to another registered copy with other TCC grants; as a new
/// instance, because a running one would drop the arguments; in the background.
#[cfg(target_os = "macos")]
fn daemon_launch_arguments(app: &str, socket_path: &str) -> Vec<String> {
    let mut args = ["-n", "-g", app, "--args"].map(str::to_owned).to_vec();
    args.extend(daemon_process_arguments(socket_path));
    args
}

/// Serve MCP stdio through a daemon, so on macOS TCC attribution and
/// ScreenCaptureKit stay inside the signed app.
pub fn run_mcp_proxy(socket: Option<String>, grant: Grant) -> anyhow::Result<()> {
    let socket = socket.unwrap_or_else(default_socket_path);
    let ready = ensure_mcp_daemon(&socket);
    crate::telemetry::capture_mcp_startup(ready.is_ok());
    ready?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(cua_driver_live::proxy(&socket, grant));
    // Tokio stdin can leave an uncancellable blocking read on shutdown.
    runtime.shutdown_background();
    result
}

/// Make sure a daemon serves `socket_path`, starting one on macOS.
fn ensure_mcp_daemon(socket_path: &str) -> anyhow::Result<()> {
    if is_daemon_listening(socket_path) {
        return Ok(());
    }
    // Never replace an embedded host's TCC identity by launching the
    // standalone app.
    if cua_driver_core::embedded_mode() {
        anyhow::bail!(
            "no Cua Driver daemon listening on {socket_path}. Start one with \
             `cua-driver serve --socket {socket_path}` and retry. Embedded hosts \
             must spawn `cua-driver serve --embedded` before starting the MCP proxy."
        );
    }
    if !cfg!(target_os = "macos") {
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
    launch_daemon_and_wait(socket_path, 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launched_daemon_serves_the_socket_asked_for() {
        assert_eq!(
            daemon_process_arguments("/tmp/driver-test.sock"),
            ["serve", "--socket", "/tmp/driver-test.sock"]
        );
        assert_eq!(daemon_process_arguments(&default_socket_path()), ["serve"]);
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
        );
        assert_eq!(
            launch,
            ["-n", "-g", "/Applications/CuaDriver.app", "--args", "serve"]
        );
        assert!(!launch.contains(&"-a".to_owned()));
        assert!(!launch.contains(&"CuaDriver".to_owned()));
    }
}
