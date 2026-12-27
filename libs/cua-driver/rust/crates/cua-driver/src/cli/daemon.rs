// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Starting a daemon for an MCP client and proxying to it.

use crate::serve::{default_socket_path, is_daemon_listening};
use cua_driver_core::ipc::lanes::Surface;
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
pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> anyhow::Result<()> {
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
pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> anyhow::Result<()> {
    let executable = std::env::current_exe().map_err(|error| {
        anyhow::anyhow!("current Cua Driver executable is unavailable: {error}")
    })?;
    if socket_path != default_socket_path() || !restart_managed_daemon_if_present(&executable) {
        cua_driver_core::process::ManagedChild::builder()
            .detached()
            .spawn(&executable, daemon_process_arguments(socket_path, grants))
            .map_err(|error| {
                anyhow::anyhow!("failed to launch {} serve: {error}", executable.display())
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
fn restart_managed_daemon_if_present(grants: &[String]) -> anyhow::Result<bool> {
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
    // The agent's daemon takes its own `serve` arguments, so a grant passed
    // here would be silently dropped.
    if !grants.is_empty() {
        anyhow::bail!(
            "the {label} LaunchAgent starts the daemon with its own `serve` arguments, \
                 so `--grant {}` cannot apply; add it to the agent's ProgramArguments instead",
            grants.join(" --grant ")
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
fn daemon_launch_arguments(app: &str, socket_path: &str, grants: &[String]) -> Vec<String> {
    let mut args = ["-n", "-g", app, "--args"].map(str::to_owned).to_vec();
    args.extend(daemon_process_arguments(socket_path, grants));
    args
}

/// Serve MCP stdio through a daemon, so on macOS TCC attribution and
/// ScreenCaptureKit stay inside the signed app.
pub fn run_mcp_proxy(
    socket: Option<String>,
    grants: Vec<String>,
    surface: Surface,
) -> anyhow::Result<()> {
    let socket = socket.unwrap_or_else(default_socket_path);
    let path = socket.clone();
    let ensure = move || ensure_mcp_daemon(&path, &grants);
    ensure()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(cua_driver_live::proxy(&socket, surface, ensure));
    // Tokio stdin can leave an uncancellable blocking read on shutdown.
    runtime.shutdown_background();
    result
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
/// macOS. Start-up and recovery share these rules.
fn ensure_mcp_daemon(socket_path: &str, grants: &[String]) -> anyhow::Result<()> {
    for grant in grants {
        cua_driver_core::authorization::normalize_launch_grant(grant)
            .map_err(anyhow::Error::msg)?;
    }
    if is_daemon_listening(socket_path) {
        if grants.is_empty() {
            return Ok(());
        }
        return verify_running_daemon_grants(socket_path, grants, || {
            cua_driver_core::daemon::request_authorization_status(socket_path)
                .map(|status| cua_driver_core::authorization::launch_grants_from_status(&status))
        });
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
    launch_daemon_and_wait(socket_path, 10, grants)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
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
        let res = ensure_mcp_daemon(ok_sock.to_str().unwrap(), &args(&["existing-profile"]));
        stop_ok.store(true, Ordering::Relaxed);
        let _ = handle_ok.join();
        assert!(res.is_ok(), "{res:?}");

        let miss_sock = dir.path().join("miss.sock");
        let (stop_miss, handle_miss) =
            spawn_status_server(&miss_sock, serde_json::json!({"launch_grants": []}));
        assert!(crate::serve::is_daemon_listening(
            miss_sock.to_str().unwrap()
        ));
        let err = ensure_mcp_daemon(miss_sock.to_str().unwrap(), &args(&["existing-profile"]))
            .unwrap_err()
            .to_string();
        stop_miss.store(true, Ordering::Relaxed);
        let _ = handle_miss.join();
        assert!(err.contains("existing-profile"), "{err}");
    }

    #[test]
    fn ensure_mcp_daemon_rejects_unknown_grant_when_daemon_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.sock");
        let err = ensure_mcp_daemon(
            absent.to_str().unwrap(),
            &args(&["existing-profile", "bogus-grant"]),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown launch grant"), "{err}");
        assert!(err.contains("bogus-grant"), "{err}");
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
}
