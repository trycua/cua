// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};

use super::impl_::{
    attach_focus_guard, chromium_family_program, exec_basename, window_record_json,
};

// ── launch_app ───────────────────────────────────────────────────────────────

pub struct LaunchAppTool;
static LAUNCH_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Split a launcher command line into argv: whitespace separates arguments,
/// single quotes are literal, double quotes honor the XDG `Exec=` escapes
/// (`\"`, `` \` ``, `\$`, `\\`), and a bare backslash escapes the next
/// character. Nothing is expanded and `#` is an ordinary character, since the
/// result is executed directly rather than by a shell. `None` for an
/// unterminated quote or a trailing backslash.
fn split_command_line(cmd: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut in_arg = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                in_arg = true;
                match chars.next()? {
                    '\'' => break,
                    c => arg.push(c),
                }
            },
            '"' => loop {
                in_arg = true;
                match chars.next()? {
                    '"' => break,
                    '\\' => match chars.next()? {
                        c @ ('"' | '`' | '$' | '\\') => arg.push(c),
                        c => {
                            arg.push('\\');
                            arg.push(c);
                        }
                    },
                    c => arg.push(c),
                }
            },
            '\\' => {
                in_arg = true;
                arg.push(chars.next()?);
            }
            c if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut arg));
                    in_arg = false;
                }
            }
            c => {
                in_arg = true;
                arg.push(c);
            }
        }
    }
    if in_arg {
        args.push(arg);
    }
    Some(args)
}

/// Spawn a launcher command line (an executable plus arguments, e.g. an XDG
/// `Exec=` value with field codes stripped) in the background and return the
/// child pid.
///
/// Splitting on bare whitespace broke every quoted argument: `sh -c 'kill -9
/// 42'` reached `sh` as `-c`, `'kill`, `-9`, `42'` (#2661).
///
/// The remote-debugging guard runs here on the split argv, so it covers a
/// caller's command and a resolved desktop entry alike: quotes can join
/// fragments into a switch no raw string spells out, such as
/// `--remote-debugging-"port"=0`. A refusal is `PermissionDenied`.
fn spawn_launch_command(cmd: &str, additional_arguments: &[String]) -> std::io::Result<u32> {
    let mut parts = split_command_line(cmd)
        .filter(|parts| !parts.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("launch command `{cmd}` is empty or has an unterminated quote or escape"),
            )
        })?
        .into_iter();
    let prog = parts.next().unwrap_or_default();
    let mut rest: Vec<String> = parts.collect();
    rest.extend(additional_arguments.iter().cloned());
    if std::iter::once(&prog)
        .chain(&rest)
        .any(|arg| cua_driver_core::launch_guard::contains_remote_debugging_flag(arg))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            cua_driver_core::launch_guard::REMOTE_DEBUGGING_LAUNCH_REFUSAL,
        ));
    }
    let mut launch = std::process::Command::new(&prog);
    launch
        .args(&rest)
        // The child must not inherit the driver's stdio: in private-worker mode
        // stdout is the JSON-RPC stream to the SDK, and a chatty app (Chromium's
        // zygote logs, GTK warnings) writing there corrupts a response and shuts
        // the worker down.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // Enable accessibility for this child without toggling GNOME's global
        // ScreenReaderEnabled setting (which can launch Orca). Native
        // toolkits ignore these when they do not need them.
        .env("ACCESSIBILITY_ENABLED", "1")
        .env("NO_AT_BRIDGE", "0");
    if chromium_family_program(&prog)
        && !rest
            .iter()
            .any(|arg| arg == "--force-renderer-accessibility")
    {
        launch.arg("--force-renderer-accessibility");
    }
    let child = launch.spawn()?;
    let pid = child.id();
    reap_in_background(child);
    Ok(pid)
}

/// Collect a launched child's exit status in the background.
///
/// `std::process::Child` does not reap on drop and the driver never waits on
/// an app it launches, so every launched app used to linger as a zombie for
/// the daemon's lifetime: it held a pid slot, and — because the pid stays
/// present — made "does this pid exist" liveness checks report a terminated
/// app as still running.
///
/// Reaping is scoped to one thread per child rather than setting
/// `SIGCHLD` to `SIG_IGN`, which is process-global and would break every
/// caller that needs an exit status, including the `xdg-open` check below
/// and any `Command::status()`/`output()` elsewhere in the daemon. The
/// thread blocks in `wait` until the app exits, so it costs nothing while
/// the app runs and never delays the launch itself.
fn reap_in_background(mut child: std::process::Child) {
    let pid = child.id();
    let reaper = std::thread::Builder::new()
        .name(format!("cua-reap-{pid}"))
        .stack_size(64 * 1024)
        .spawn(move || {
            if let Err(e) = child.wait() {
                tracing::debug!(pid, "launched app could not be reaped: {e}");
            }
        });
    if let Err(e) = reaper {
        tracing::debug!(pid, "could not start reaper thread for launched app: {e}");
    }
}

/// Match a launch_app `name` that failed direct exec against installed XDG
/// .desktop applications: exact display name, desktop-file id, or `Exec=`
/// basename first, then a display-name substring when it is unambiguous.
fn match_installed_app<'a>(
    apps: &'a [crate::installed_apps::InstalledApp],
    query: &str,
) -> Option<&'a crate::installed_apps::InstalledApp> {
    let q = query.to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    apps.iter()
        .find(|a| {
            a.name.to_ascii_lowercase() == q
                || a.bundle_id.to_ascii_lowercase() == q
                || exec_basename(&a.launch_path) == q
        })
        .or_else(|| {
            let mut matches = apps
                .iter()
                .filter(|a| a.name.to_ascii_lowercase().contains(&q));
            match (matches.next(), matches.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        })
}

/// Watch a just-spawned `xdg-open` long enough to catch a fast failure.
/// xdg-open's generic fallback can `exec` the target app and stay alive for
/// its whole lifetime, so a child still running after the grace period counts
/// as success; a quick non-zero exit (2 = file not found, 3 = no handler
/// tool, 4 = action failed) is the only reliable failure signal.
fn xdg_open_failure(mut child: std::process::Child) -> Option<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    loop {
        // A branch that observes an exit status has already reaped the child;
        // one that gives up on it still owes that, so hand it to the reaper
        // instead of dropping it and leaving a zombie behind.
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return None,
            Ok(Some(status)) => return Some(format!("xdg-open failed ({status})")),
            Ok(None) if std::time::Instant::now() >= deadline => {
                reap_in_background(child);
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => {
                reap_in_background(child);
                return Some(format!("could not observe xdg-open: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod launch_app_tests {
    use super::*;
    use crate::installed_apps::InstalledApp;

    fn app(name: &str, bundle_id: &str, launch_path: &str) -> InstalledApp {
        InstalledApp {
            name: name.to_owned(),
            bundle_id: bundle_id.to_owned(),
            launch_path: launch_path.to_owned(),
            last_used: None,
            startup_wm_class: None,
        }
    }

    fn fixture() -> Vec<InstalledApp> {
        vec![
            app("Galculator", "galculator", "galculator"),
            app(
                "Google Chrome",
                "google-chrome",
                "/usr/bin/google-chrome-stable",
            ),
            app("File Manager", "thunar", "thunar"),
            app(
                "File Manager Settings",
                "thunar-settings",
                "thunar-settings",
            ),
        ]
    }

    /// Process state letter from `/proc/<pid>/stat`, or `None` once the entry
    /// is gone. `comm` may itself contain spaces and parentheses, so the state
    /// is read after the final `)` rather than by splitting from the left.
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = stat.rsplit_once(')')?.1;
        after_comm.split_whitespace().next()?.chars().next()
    }

    #[test]
    fn launched_children_are_reaped_instead_of_lingering_as_zombies() {
        // A launched app that exits must not stay in the process table. The
        // driver never waits on what it launches, so without an explicit
        // reaper every launch leaked a pid slot for the daemon's lifetime and
        // left "does this pid exist" liveness checks reporting a terminated
        // app as still running.
        // `/bin/sh` rather than a richer coreutils binary: it is the one
        // executable POSIX and the Nix build sandbox both guarantee, and the
        // sandbox has no `/bin/true`.
        let pid = spawn_launch_command("/bin/sh -c exit", &[]).expect("/bin/sh should spawn");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match proc_state(pid) {
                None => break,                    // reaped, entry gone
                Some(state) if state != 'Z' => {} // still running or exiting
                Some(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "pid {pid} was still a zombie after the reaper deadline"
                    );
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "pid {pid} was never reaped"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[test]
    fn launch_command_keeps_quoted_arguments_whole() {
        // `sh -c '<body>'` must reach sh as one `-c` body. Splitting on bare
        // whitespace handed sh `'echo` as its script, a syntax error, so the
        // body never ran (#2661).
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let cmd = format!(
            "/bin/sh -c 'echo quoted body > \"$0\"' {}",
            marker.display()
        );
        spawn_launch_command(&cmd, &[]).expect("/bin/sh should spawn");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let body = std::fs::read_to_string(&marker).unwrap_or_default();
            if body == "quoted body\n" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the quoted -c body never ran (marker holds {body:?})"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[test]
    fn command_line_splits_quotes_and_escapes_without_shell_syntax() {
        let split = |cmd| split_command_line(cmd).expect("well-formed");
        assert_eq!(split("sh -c 'kill -9 42'"), ["sh", "-c", "kill -9 42"]);
        assert_eq!(
            split(r#""/opt/My App/app" --name="a \"b\" \$c" x\ y"#),
            ["/opt/My App/app", "--name=a \"b\" $c", "x y"]
        );
        // Executed directly, so `#` starts no comment and `''` is an argument.
        assert_eq!(split("app #notes a#b ''"), ["app", "#notes", "a#b", ""]);
        assert_eq!(split("  app\t--flag  "), ["app", "--flag"]);
        assert_eq!(split_command_line("app 'open"), None);
        assert_eq!(split_command_line("app \"open"), None);
        assert_eq!(split_command_line("app \\"), None);
    }

    #[test]
    fn launch_command_with_unbalanced_quotes_is_refused() {
        let err = spawn_launch_command("/bin/sh -c 'exit", &[]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err = spawn_launch_command("   ", &[]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn spawn_refuses_a_quote_joined_remote_debugging_switch() {
        // Both a caller's command and a resolved desktop entry spawn through
        // here, and the raw-string check in `invoke` cannot see this switch.
        let err = spawn_launch_command("/bin/sh --remote-debugging-'port'=0", &[]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            err.to_string(),
            cua_driver_core::launch_guard::REMOTE_DEBUGGING_LAUNCH_REFUSAL
        );
    }

    #[test]
    fn matches_exact_display_name_case_insensitively() {
        let apps = fixture();
        let hit = match_installed_app(&apps, "google chrome").expect("should match");
        assert_eq!(hit.bundle_id, "google-chrome");
    }

    #[test]
    fn matches_desktop_file_id_and_exec_basename() {
        let apps = fixture();
        assert_eq!(
            match_installed_app(&apps, "galculator").unwrap().name,
            "Galculator"
        );
        assert_eq!(
            match_installed_app(&apps, "google-chrome-stable")
                .unwrap()
                .name,
            "Google Chrome"
        );
    }

    #[test]
    fn matches_unambiguous_display_name_substring() {
        let apps = fixture();
        assert_eq!(
            match_installed_app(&apps, "chrome").unwrap().name,
            "Google Chrome"
        );
    }

    #[test]
    fn refuses_ambiguous_substring_and_unknown_names() {
        let apps = fixture();
        // "file manager" is a substring of two entries — refuse to guess.
        // ("File Manager" itself still resolves via the exact-name rung.)
        assert!(match_installed_app(&apps, "file man").is_none());
        assert_eq!(
            match_installed_app(&apps, "file manager")
                .unwrap()
                .bundle_id,
            "thunar"
        );
        assert!(match_installed_app(&apps, "gnome-calculator").is_none());
        assert!(match_installed_app(&apps, "").is_none());
    }
}

#[async_trait]
impl Tool for LaunchAppTool {
    fn def(&self) -> &ToolDef {
        LAUNCH_DEF.get_or_init(|| ToolDef {
            name: "launch_app".into(),
            description: "Launch a Linux app in the background. Provide launch_path (preferred — \
                round-trip the value from list_apps), name (tried as a direct command, then \
                matched against installed .desktop applications, then handed to xdg-open if it \
                is a URL or existing file path), bundle_id (ignored on Linux), or urls (list of \
                URLs to open). Resolution precedence: launch_path > name > bundle_id. Errors \
                when the name resolves to nothing launchable.".into(),
            input_schema: json!({"type":"object","properties":{
                "launch_path":{"type":"string","description":"Round-trip the `launch_path` returned by `list_apps` — the Exec= command from the .desktop file with XDG field codes already stripped. Highest precedence on Linux; split on whitespace with shell-style quotes and escapes (no expansion or comments) and run directly, not through a shell."},
                "name":{"type":"string","description":"App name or command to launch. Tried as a direct command first, then matched against installed .desktop applications (exact display name, desktop-file id, or Exec basename; else an unambiguous display-name substring)."},
                "bundle_id":{"type":"string","description":"Ignored on Linux (macOS/Windows concept)."},
                "urls":{"type":"array","items":{"type":"string"},"description":"URLs to open via xdg-open."},
                "additional_arguments":{"type":"array","items":{"type":"string"},"description":"Extra command-line arguments passed to the launched process."}
            },"additionalProperties":false}),
            read_only: false, destructive: false, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let launch_path_opt = args.opt_str("launch_path");
        let name_opt = args.opt_str("name");
        let urls: Vec<String> = args.str_array("urls");
        let additional_arguments: Vec<String> = args.str_array("additional_arguments");
        if launch_path_opt
            .as_deref()
            .into_iter()
            .chain(name_opt.as_deref())
            .chain(additional_arguments.iter().map(String::as_str))
            .any(cua_driver_core::launch_guard::contains_remote_debugging_flag)
        {
            return ToolResult::error(
                cua_driver_core::launch_guard::REMOTE_DEBUGGING_LAUNCH_REFUSAL,
            );
        }

        if launch_path_opt.is_none() && name_opt.is_none() && urls.is_empty() {
            return ToolResult::error("Provide at least one of: launch_path, name, or urls.");
        }

        // X11 window managers activate a newly mapped window, which takes the
        // user's focus. Record it before spawning so it can be put back, as the
        // other background tools do.
        let focus = if crate::wayland::is_wayland() {
            None
        } else {
            tokio::task::spawn_blocking(crate::input::focus_guard::FocusSnapshot::capture)
                .await
                .ok()
                .flatten()
        };
        // Snapshot the top-levels before spawning so a window created by an
        // already-running service (D-Bus activation) can be told apart.
        let windows_before: std::collections::HashSet<u64> =
            tokio::task::spawn_blocking(|| crate::wayland::list_windows_dispatch(None))
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|w| w.xid)
                .collect();
        let spawned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawned_flag = std::sync::Arc::clone(&spawned);
        let result = tokio::task::spawn_blocking(
            move || -> anyhow::Result<(String, Option<u32>, String)> {
                // Open URLs via xdg-open.
                if !urls.is_empty() {
                    let mut children = Vec::new();
                    for url in &urls {
                        let child = std::process::Command::new("xdg-open").arg(url).spawn()?;
                        spawned_flag.store(true, std::sync::atomic::Ordering::Release);
                        children.push((url.clone(), child));
                    }
                    for (url, child) in children {
                        if let Some(reason) = xdg_open_failure(child) {
                            anyhow::bail!("could not open '{url}': {reason}");
                        }
                    }
                    return Ok((
                        format!("Opened {} URL(s) via xdg-open.", urls.len()),
                        None,
                        "xdg-open".to_owned(),
                    ));
                }
                // launch_path > name. Both go through the same direct-exec path
                // (so XDG `Exec=` commands round-trip), but launch_path is the
                // canonical form preferred by list_apps callers.
                let command = launch_path_opt.as_deref().or(name_opt.as_deref());
                if let Some(cmd) = command {
                    match spawn_launch_command(cmd, &additional_arguments) {
                        Ok(pid) => {
                            spawned_flag.store(true, std::sync::atomic::Ordering::Release);
                            return Ok((
                                format!("✅ Launched {cmd} (pid {pid}) in background."),
                                Some(pid),
                                cmd.to_owned(),
                            ));
                        }
                        // The guard's refusal carries a payload; an OS EACCES
                        // from exec does not, and still falls through below.
                        Err(e)
                            if e.kind() == std::io::ErrorKind::PermissionDenied
                                && e.get_ref().is_some() =>
                        {
                            return Err(e.into());
                        }
                        Err(_) => {
                            // Not an executable on PATH. Resolve the name against
                            // installed XDG .desktop applications — the same
                            // source list_apps reads — and run the match's Exec=.
                            let installed = crate::installed_apps::list_installed_apps();
                            if let Some(app) = match_installed_app(&installed, cmd) {
                                let pid =
                                    spawn_launch_command(&app.launch_path, &additional_arguments)
                                        .map_err(|e| {
                                        anyhow::anyhow!(
                                            "'{cmd}' matched installed app '{}' but its launcher \
                                         `{}` failed to start: {e}",
                                            app.name,
                                            app.launch_path
                                        )
                                    })?;
                                spawned_flag.store(true, std::sync::atomic::Ordering::Release);
                                return Ok((
                                    format!(
                                        "✅ Launched {} (`{}`, pid {pid}) in background — \
                                         resolved '{cmd}' via its desktop entry.",
                                        app.name, app.launch_path
                                    ),
                                    Some(pid),
                                    format!("{}\u{0}{cmd}\u{0}{}", app.name, app.launch_path),
                                ));
                            }
                            // xdg-open handles URLs and file paths, not app
                            // names — only fall through for something it can
                            // plausibly open, and surface its fast non-zero
                            // exit instead of reporting a launch that never
                            // happened.
                            if !cmd.contains("://") && !std::path::Path::new(cmd).exists() {
                                anyhow::bail!(
                                    "'{cmd}' is not an executable on PATH and matches no \
                                     installed .desktop application. Call list_apps and \
                                     round-trip its launch_path."
                                );
                            }
                            let child = std::process::Command::new("xdg-open").arg(cmd).spawn()?;
                            spawned_flag.store(true, std::sync::atomic::Ordering::Release);
                            if let Some(reason) = xdg_open_failure(child) {
                                anyhow::bail!("could not open '{cmd}': {reason}");
                            }
                            // xdg-open may spawn a helper and exit, so do not
                            // claim its pid is the app pid.
                            return Ok((
                                format!("Opened '{cmd}' via xdg-open."),
                                None,
                                cmd.to_owned(),
                            ));
                        }
                    }
                }
                unreachable!()
            },
        )
        .await;

        let child_spawned = spawned.load(std::sync::atomic::Ordering::Acquire);
        let (outcome, focus_wait) = match result {
            Ok(Ok((message, Some(launcher_pid), name))) => {
                // `name` may carry NUL-separated match keys (display name,
                // query, Exec=) for a desktop-entry launch.
                let query = name.clone();
                let name = name.split('\u{0}').next().unwrap_or("").to_owned();
                let resolved = tokio::task::spawn_blocking(move || {
                    resolve_launched_windows(launcher_pid, &query, &windows_before)
                })
                .await
                .unwrap_or_else(|_| LaunchedWindows::default());
                let has_windows = !resolved.windows.is_empty();
                let windows: Vec<Value> = resolved.windows.iter().map(window_record_json).collect();
                let mut text = message;
                let mut structured = json!({
                    "pid": resolved.pid,
                    "bundle_id": Value::Null,
                    "name": name,
                    "running": resolved.pid.is_some(),
                    "active": false,
                    "windows": windows,
                    "launcher_pid": launcher_pid,
                });
                let outcome = if resolved.handed_off {
                    match resolved.pid {
                        Some(pid) => {
                            structured["handoff"] = json!("dbus_activation");
                            text.push_str(&format!(
                                " The launcher handed the request to another process \
                                 (a wrapper or D-Bus activation); the window belongs to pid {pid}."
                            ));
                            ToolResult::text(text).with_structured(structured)
                        }
                        None => {
                            // The launcher exited (D-Bus activation or a failed
                            // start) and the hand-off budget in
                            // `resolve_launched_windows` passed with no new
                            // window ever appearing. This is not a success: we
                            // have no pid, no window, and no way to know the app
                            // actually started. Report a typed refusal instead
                            // of a `pid: null` shape that reads as success.
                            launch_handoff_timeout_result(
                                &name,
                                launcher_pid,
                                LAUNCH_HANDOFF_BUDGET.as_secs(),
                            )
                        }
                    }
                } else {
                    ToolResult::text(text).with_structured(structured)
                };
                let wait = launch_focus_wait(true, outcome.is_error == Some(true), has_windows);
                (outcome, wait)
            }
            Ok(Ok((message, None, name))) => (
                ToolResult::text(message).with_structured(json!({
                    "pid": Value::Null,
                    "bundle_id": Value::Null,
                    "name": name,
                    "running": Value::Null,
                    "active": false,
                    "windows": [],
                })),
                launch_focus_wait(true, false, false),
            ),
            Ok(Err(e)) => (
                ToolResult::error(format!("Failed to launch: {e}")),
                launch_focus_wait(child_spawned, true, false),
            ),
            Err(e) => (
                ToolResult::error(format!("Task error: {e}")),
                launch_focus_wait(child_spawned, true, false),
            ),
        };
        let Some(focus_wait) = focus_wait else {
            return outcome;
        };
        let focus_guard = restore_launch_focus(focus, focus_wait).await;
        attach_launch_focus_guard(outcome, focus_guard.as_ref())
    }
}

/// How long to wait for a newly mapped window or focus shift after an async
/// `xdg-open` helper (`exo-open`, `gio open`, `kde-open`) exits 0 without a
/// trackable pid, or after a slow direct launch whose first window has not
/// mapped yet. The wait exits early as soon as focus moves, a new managed
/// client maps, or the prior window closes.
const XDG_OPEN_FOCUS_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Decide whether to restore focus and how long to wait for late window/focus
/// activity before restoring. Returns `None` when no child process ever ran so
/// immediate spawn failures skip opening a second X11 connection and never
/// mutate their error payload.
fn launch_focus_wait(
    spawned: bool,
    is_error: bool,
    has_windows: bool,
) -> Option<std::time::Duration> {
    if !spawned {
        return None;
    }
    if !is_error && !has_windows {
        Some(XDG_OPEN_FOCUS_WAIT)
    } else {
        Some(std::time::Duration::ZERO)
    }
}

async fn restore_launch_focus(
    focus: Option<crate::input::FocusSnapshot>,
    wait: std::time::Duration,
) -> Option<crate::input::FocusGuardReport> {
    let snapshot = focus?;
    // `operation_deadline` reads task-local `Dispatch` and thread-local `Action`
    // state, so resolve the wait deadline and capture both bindings before
    // crossing into `spawn_blocking` (also keeping `MAPPING_GUARD` bounded).
    let wait_until = (!wait.is_zero()).then(|| crate::interaction::operation_deadline(wait));
    let action = crate::input::action::current();
    // Pass `None` as `target_pid` on every launch: `launch_app` is always a
    // background operation, so even a second window of an already-focused
    // single-instance app (same pid) must not be treated as `SameAppDialog`
    // (which skips the `MAPPING_GUARD` settle wait and leaves focus on the new
    // window). For a different pid, `Some(pid)` would also populate
    // `same_app_window` with `focused: true` before `reassert()` runs, causing
    // `FocusGuardReport::outcome()` to report `same_app_dialog` instead of
    // `restored`. `user_switched`, `PriorClosed`, and `ModalOfPrior` do not
    // depend on `target_pid`.
    cua_driver_core::desktop_state::spawn_blocking(move || {
        let _bound = action.map(crate::input::action::bind);
        snapshot.restore_if_changed_until(None, wait_until)
    })
    .await
    .ok()
}

fn attach_launch_focus_guard(
    result: ToolResult,
    report: Option<&crate::input::FocusGuardReport>,
) -> ToolResult {
    // On errors and hand-off timeouts, attach the report only when focus moved
    // or a popup grab appeared so ordinary launch failures keep their existing
    // payload shape (including `structured_content: None`).
    let report = if result.is_error == Some(true) {
        report.filter(|guard| guard.changed || guard.grab_held_by.is_some())
    } else {
        report
    };
    attach_focus_guard(result, report)
}

/// The `launch_app` D-Bus-activation hand-off timed out: the launcher exited
/// (handing the request to a running service) but no new window of the app
/// ever appeared within the deadline. This has no pid and no confirmed
/// window, so it is a refusal (`code: "launch_handoff_timeout"`), never a
/// `pid: null` shape that a caller could mistake for success.
fn launch_handoff_timeout_result(name: &str, launcher_pid: u32, waited_secs: u64) -> ToolResult {
    ToolResult::error(format!(
        "'{name}' was handed off for D-Bus activation but no new window appeared within \
         {waited_secs}s; the launch could not be confirmed. Call list_windows to check \
         whether it started anyway, or retry."
    ))
    .with_structured(json!({
        "code": "launch_handoff_timeout",
        "effect": "refused",
        "handoff": "dbus_activation",
        "name": name,
        "launcher_pid": launcher_pid,
        "pid": Value::Null,
        "running": Value::Null,
        "waited_secs": waited_secs,
    }))
}

/// What `launch_app` could attribute to the launch after the spawn.
#[derive(Default)]
struct LaunchedWindows {
    /// The process that owns the app's window: the launcher itself, or the
    /// wrapper target / running service it handed off to.
    pid: Option<u32>,
    windows: Vec<crate::x11::WindowInfo>,
    /// The window belongs to another process than the launcher, or the
    /// launcher exited without one.
    handed_off: bool,
}

/// Whether the launched process is gone or a zombie (already reaped or being
/// reaped by the launch thread).
fn process_exited(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X"),
        Err(_) => true,
    }
}

/// Whether `pid` descends from `ancestor`, as `soffice.bin` does from the
/// `oosplash` launcher that stays alive while it draws the window.
fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut current = pid;
    for _ in 0..32 {
        let Some(parent) = std::fs::read_to_string(format!("/proc/{current}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                    .and_then(|ppid| ppid.parse::<u32>().ok())
            })
        else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        if parent <= 1 {
            return false;
        }
        current = parent;
    }
    false
}

/// Case-insensitive identity match between a launch query
/// (`nautilus`, `org.gnome.Nautilus`, `gnome-control-center`, a display
/// name) and a window's WM_CLASS / app id.
fn window_matches_launch(window: &crate::x11::WindowInfo, query: &str) -> bool {
    query
        .split('\u{0}')
        .filter(|key| !key.trim().is_empty())
        .any(|key| window_matches_launch_key(window, key))
}

fn window_matches_launch_key(window: &crate::x11::WindowInfo, query: &str) -> bool {
    let class = window.app_name.to_ascii_lowercase();
    if class.is_empty() {
        return false;
    }
    let query = query.to_ascii_lowercase();
    let program = launch_program(&query);
    let stem = program
        .rsplit('/')
        .next()
        .unwrap_or(program)
        .trim_end_matches(".desktop");
    let last = stem.rsplit('.').next().unwrap_or(stem);
    let class_last = class.rsplit('.').next().unwrap_or(&class);
    class == stem || class_last == last || class.contains(last) || last.contains(class_last)
}

/// The word of a command line that names the app: the program, past an
/// `env NAME=value` prefix (snap's `Exec=` lines), or the app id of a
/// `flatpak run` line.
fn launch_program(command: &str) -> &str {
    let mut words = command
        .split_whitespace()
        .skip_while(|word| *word == "env" || word.contains('='));
    let program = words.next().unwrap_or_default();
    if program.rsplit('/').next() == Some("flatpak") && words.next() == Some("run") {
        if let Some(app_id) = words.find(|word| !word.starts_with('-')) {
            return app_id;
        }
    }
    program
}

/// How long a launch may take to show a window while the launcher process is
/// still alive (the app is starting; LibreOffice on a small VM needs well over
/// ten seconds), and once it has exited (a wrapper or D-Bus activation has
/// taken over, so the window is either imminent or never coming).
const LAUNCH_STARTING_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
const LAUNCH_HANDOFF_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

/// Resolve the window(s) of a launch. Prefers the launcher's own window,
/// then one of a process it forked; otherwise adopts a newly mapped top-level
/// whose WM_CLASS matches the launch, whoever owns it: a wrapper script that
/// exec'd the real binary (`libreoffice` → `soffice.bin`), or the running
/// D-Bus service GNOME apps hand their request to.
fn resolve_launched_windows(
    launcher_pid: u32,
    query: &str,
    before: &std::collections::HashSet<u64>,
) -> LaunchedWindows {
    let started = std::time::Instant::now();
    let watch = (!crate::wayland::is_wayland())
        .then(crate::x11::ClientListWatch::open)
        .flatten();
    loop {
        // A popup of a running app is new and carries the app's class, but
        // no launch opened it.
        let all = crate::wayland::kwin_capture::without_popups(
            crate::wayland::list_windows_dispatch(None),
        );
        if let Some(launched) = settle_launch(
            &all,
            launcher_pid,
            query,
            before,
            |w| crate::x11::window_is_splash(w.xid),
            |pid| descends_from(pid, launcher_pid),
        ) {
            return launched;
        }
        let launcher_exited = process_exited(launcher_pid);
        let budget = if launcher_exited {
            LAUNCH_HANDOFF_BUDGET
        } else {
            LAUNCH_STARTING_BUDGET
        };
        if started.elapsed() >= budget {
            return LaunchedWindows {
                pid: (!launcher_exited).then_some(launcher_pid),
                windows: Vec::new(),
                handed_off: launcher_exited,
            };
        }
        // the timeout catches a change that sends no X event, such as a launcher exit
        let tick = std::time::Duration::from_millis(100);
        match &watch {
            Some(watch) => watch.wait(tick),
            None => std::thread::sleep(tick),
        }
    }
}

fn settle_launch(
    all: &[crate::x11::WindowInfo],
    launcher_pid: u32,
    query: &str,
    before: &std::collections::HashSet<u64>,
    is_splash: impl Fn(&crate::x11::WindowInfo) -> bool,
    descends: impl Fn(u32) -> bool,
) -> Option<LaunchedWindows> {
    let own: Vec<_> = all
        .iter()
        .filter(|w| w.pid == Some(launcher_pid) && !is_splash(w))
        .cloned()
        .collect();
    if !own.is_empty() {
        return Some(LaunchedWindows {
            pid: Some(launcher_pid),
            windows: own,
            handed_off: false,
        });
    }
    let new = |w: &&crate::x11::WindowInfo| !before.contains(&w.xid) && !is_splash(w);
    if let Some(pid) = all
        .iter()
        .filter(new)
        .find_map(|w| w.pid.filter(|&pid| descends(pid)))
    {
        return Some(LaunchedWindows {
            pid: Some(pid),
            windows: all
                .iter()
                .filter(new)
                .filter(|w| w.pid == Some(pid))
                .cloned()
                .collect(),
            handed_off: true,
        });
    }
    let fresh: Vec<_> = all
        .iter()
        .filter(new)
        .filter(|w| w.pid.is_some() && window_matches_launch(w, query))
        .cloned()
        .collect();
    let pid = fresh.first()?.pid?;
    Some(LaunchedWindows {
        pid: Some(pid),
        windows: fresh.into_iter().filter(|w| w.pid == Some(pid)).collect(),
        handed_off: true,
    })
}

#[cfg(test)]
mod launch_resolution_tests {
    use super::*;

    fn window(class: &str) -> crate::x11::WindowInfo {
        crate::x11::WindowInfo {
            xid: 1,
            pid: Some(7),
            app_name: class.into(),
            title: "t".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }
    }

    #[test]
    fn launch_queries_match_window_classes() {
        assert!(window_matches_launch(
            &window("org.gnome.Nautilus"),
            "nautilus"
        ));
        assert!(window_matches_launch(
            &window("org.gnome.Nautilus"),
            "org.gnome.Nautilus"
        ));
        assert!(window_matches_launch(
            &window("Gnome-terminal"),
            "gnome-terminal"
        ));
        assert!(window_matches_launch(
            &window("Gnome-control-center"),
            "gnome-control-center"
        ));
        assert!(window_matches_launch(
            &window("Org.gnome.Nautilus"),
            "org.gnome.Nautilus.desktop"
        ));
        assert!(window_matches_launch(
            &window("Org.gnome.Nautilus"),
            "Files\u{0}org.gnome.Nautilus\u{0}nautilus --new-window"
        ));
        assert!(window_matches_launch(
            &window("Gnome-control-center"),
            "Settings\u{0}Settings\u{0}gnome-control-center"
        ));
        assert!(window_matches_launch(
            &window("libreoffice-calc"),
            "libreoffice --calc /tmp/x.ods"
        ));
        assert!(window_matches_launch(
            &window("Evince"),
            "evince /tmp/a.pdf"
        ));
        assert!(window_matches_launch(
            &window("Gedit"),
            "/usr/bin/gedit --new-window"
        ));
        assert!(window_matches_launch(
            &window("firefox"),
            "env BAMF_DESKTOP_FILE_HINT=/var/lib/snapd/desktop/applications/firefox_firefox.desktop /snap/bin/firefox"
        ));
        assert!(window_matches_launch(
            &window("gimp"),
            "/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=gimp-2.10 org.gimp.GIMP"
        ));
        assert!(!window_matches_launch(&window("Gedit"), "nautilus"));
        assert!(!window_matches_launch(
            &window("Gedit"),
            "evince /tmp/gedit"
        ));
        assert!(!window_matches_launch(&window(""), "nautilus"));
    }

    fn owned(xid: u64, pid: u32, class: &str) -> crate::x11::WindowInfo {
        crate::x11::WindowInfo {
            xid,
            pid: Some(pid),
            ..window(class)
        }
    }

    #[test]
    fn a_launcher_splash_waits_for_the_app_window() {
        let splash = owned(10, 377, "libreoffice");
        let calc = owned(20, 398, "libreoffice-calc");
        let none = std::collections::HashSet::new();
        let is_splash = |w: &crate::x11::WindowInfo| w.xid == 10;

        let splash_only = std::slice::from_ref(&splash);
        assert!(
            settle_launch(splash_only, 377, "libreoffice", &none, is_splash, |_| false).is_none()
        );

        let launched = settle_launch(
            &[splash, calc],
            377,
            "libreoffice",
            &none,
            is_splash,
            |_| false,
        )
        .unwrap();
        assert_eq!(launched.pid, Some(398));
        assert_eq!(
            launched.windows.iter().map(|w| w.xid).collect::<Vec<_>>(),
            [20]
        );

        let gimp = owned(30, 377, "gimp");
        let launched = settle_launch(&[gimp], 377, "gimp", &none, is_splash, |_| false).unwrap();
        assert_eq!((launched.pid, launched.handed_off), (Some(377), false));
    }

    #[test]
    fn a_window_of_a_process_the_launcher_forked_is_the_launch() {
        let splash = owned(10, 377, "libreoffice");
        let calc = owned(20, 398, "libreoffice-calc");
        let other = owned(30, 512, "localc");
        let none = std::collections::HashSet::new();
        let is_splash = |w: &crate::x11::WindowInfo| w.xid == 10;
        let all = [other, splash, calc];

        assert_eq!(
            settle_launch(&all, 377, "localc", &none, is_splash, |_| false)
                .unwrap()
                .pid,
            Some(512)
        );
        let launched =
            settle_launch(&all, 377, "localc", &none, is_splash, |pid| pid == 398).unwrap();
        assert_eq!((launched.pid, launched.handed_off), (Some(398), true));
        assert_eq!(
            launched.windows.iter().map(|w| w.xid).collect::<Vec<_>>(),
            [20]
        );
    }

    #[test]
    fn a_child_process_descends_from_this_one_and_not_the_reverse() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert!(descends_from(child.id(), std::process::id()));
        assert!(!descends_from(std::process::id(), child.id()));
        assert!(!descends_from(u32::MAX - 1, std::process::id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_missing_process_counts_as_exited() {
        assert!(process_exited(u32::MAX - 1));
        assert!(!process_exited(std::process::id()));
    }

    #[test]
    fn a_handoff_timeout_is_a_refusal_not_a_null_pid_success() {
        let result = launch_handoff_timeout_result("Nautilus", 4242, 8);
        assert_eq!(
            result.is_error,
            Some(true),
            "a hand-off timeout must be reported as an error, not success"
        );
        let s = result.structured_content.unwrap();
        assert_eq!(s["code"], "launch_handoff_timeout");
        assert_eq!(s["effect"], "refused");
        assert_eq!(s["pid"], Value::Null);
        assert_eq!(s["running"], Value::Null);
        assert_eq!(s["launcher_pid"], 4242);
        assert_eq!(s["waited_secs"], 8);
    }
}

#[cfg(test)]
mod launch_focus_tests {
    use super::*;
    use crate::input::FocusGuardReport;
    use cua_driver_core::protocol::Content;

    fn text_blocks(result: &ToolResult) -> Vec<&str> {
        result
            .content
            .iter()
            .filter_map(|item| match item {
                Content::Text { text, .. } => Some(text.as_str()),
                Content::Image { .. } => None,
            })
            .collect()
    }

    fn direct_success() -> ToolResult {
        ToolResult::text("Launched mousepad (pid 1234) in background.").with_structured(json!({
            "pid": 1234,
            "bundle_id": Value::Null,
            "name": "mousepad",
            "running": true,
            "active": false,
            "windows": [],
            "launcher_pid": 1234,
        }))
    }

    fn xdg_open_success() -> ToolResult {
        ToolResult::text("Opened 1 URL(s) via xdg-open.").with_structured(json!({
            "pid": Value::Null,
            "bundle_id": Value::Null,
            "name": "xdg-open",
            "running": Value::Null,
            "active": false,
            "windows": [],
        }))
    }

    #[tokio::test]
    async fn restore_launch_focus_without_snapshot_returns_none() {
        assert!(restore_launch_focus(None, std::time::Duration::ZERO)
            .await
            .is_none());
        let started = std::time::Instant::now();
        assert!(restore_launch_focus(None, XDG_OPEN_FOCUS_WAIT)
            .await
            .is_none());
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn launch_focus_wait_matches_spawn_error_timeout_direct_and_untracked_cases() {
        // No child process ever ran: skip focus restore completely.
        assert_eq!(launch_focus_wait(false, true, false), None);
        assert_eq!(launch_focus_wait(false, false, false), None);
        assert_eq!(launch_focus_wait(false, true, true), None);

        // Child ran, but launch failed (e.g. hand-off timeout or post-spawn xdg-open error).
        assert_eq!(
            launch_focus_wait(true, true, false),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            launch_focus_wait(true, true, true),
            Some(std::time::Duration::ZERO)
        );

        // Child ran and succeeded with an observed window (direct or D-Bus hand-off).
        assert_eq!(
            launch_focus_wait(true, false, true),
            Some(std::time::Duration::ZERO)
        );

        // Child ran and succeeded without an observed window yet (slow direct launch
        // or untracked xdg-open / urls).
        assert_eq!(
            launch_focus_wait(true, false, false),
            Some(XDG_OPEN_FOCUS_WAIT)
        );
    }

    #[tokio::test]
    async fn immediate_spawn_error_leaves_structured_content_none() {
        let result = LaunchAppTool
            .invoke(json!({ "name": "cua-driver-nonexistent-binary-9950" }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(result.structured_content.is_none());
    }

    #[test]
    fn success_results_attach_focus_guard_report_for_direct_and_xdg_open_launches() {
        type MakeResult = fn() -> ToolResult;
        let cases: [(MakeResult, &str); 2] = [
            (
                direct_success,
                "Launched mousepad (pid 1234) in background.",
            ),
            (xdg_open_success, "Opened 1 URL(s) via xdg-open."),
        ];
        for (make, headline) in cases {
            let untouched = attach_launch_focus_guard(make(), None);
            let s = untouched.structured_content.as_ref().unwrap();
            assert!(s.get("focus_changed").is_none());
            assert!(s.get("focus_restored").is_none());
            assert_eq!(text_blocks(&untouched), [headline]);

            let quiet_report = FocusGuardReport::default();
            let quiet = attach_launch_focus_guard(make(), Some(&quiet_report));
            let s = quiet.structured_content.as_ref().unwrap();
            assert_eq!(s["focus_changed"], false);
            assert_eq!(s["focus_restored"], false);
            assert!(s.get("focus_outcome").is_none());
            assert!(s.get("focus_changes").is_none());
            assert_eq!(text_blocks(&quiet), [headline]);

            let restored_report = FocusGuardReport {
                changed: true,
                restored: true,
                changes: vec!["active 0x1->0x2".into()],
                ..Default::default()
            };
            let restored = attach_launch_focus_guard(make(), Some(&restored_report));
            let s = restored.structured_content.as_ref().unwrap();
            assert_eq!(s["focus_changed"], true);
            assert_eq!(s["focus_restored"], true);
            assert_eq!(s["focus_outcome"], "restored");
            assert_eq!(s["focus_changes"], json!(["active 0x1->0x2"]));
            let texts = text_blocks(&restored);
            assert_eq!(texts.len(), 2);
            assert_eq!(texts[0], headline);
            assert!(texts[1].contains("focus_outcome=restored"), "{}", texts[1]);

            let user_report = FocusGuardReport {
                changed: true,
                user_selection: true,
                ..Default::default()
            };
            let user = attach_launch_focus_guard(make(), Some(&user_report));
            let s = user.structured_content.as_ref().unwrap();
            assert_eq!(s["focus_changed"], true);
            assert_eq!(s["focus_restored"], false);
            assert_eq!(s["focus_outcome"], "user_selection");
            assert!(text_blocks(&user)[1].contains("left in place"));

            let failed_report = FocusGuardReport {
                changed: true,
                restored: false,
                changes: vec!["active 0x1->0x2".into()],
                ..Default::default()
            };
            let failed = attach_launch_focus_guard(make(), Some(&failed_report));
            let s = failed.structured_content.as_ref().unwrap();
            assert_eq!(s["focus_restored"], false);
            assert_eq!(s["focus_outcome"], "not_restored");

            let grab_report = FocusGuardReport {
                changed: true,
                grab_held_by: Some(99),
                changes: vec!["active 0x1->0x2".into()],
                ..Default::default()
            };
            let grab = attach_launch_focus_guard(make(), Some(&grab_report));
            let s = grab.structured_content.as_ref().unwrap();
            assert_eq!(s["focus_restored"], false);
            assert_eq!(s["focus_outcome"], "grab_held");
            assert_eq!(s["grab_held_by"], 99);
        }
    }

    #[test]
    fn error_and_timeout_results_attach_focus_guard_only_when_focus_was_disturbed() {
        let quiet = FocusGuardReport::default();
        let restored = FocusGuardReport {
            changed: true,
            restored: true,
            changes: vec!["focus 0x1->0x2".into()],
            ..Default::default()
        };
        let grab_only = FocusGuardReport {
            grab_held_by: Some(77),
            ..Default::default()
        };

        let plain_none =
            attach_launch_focus_guard(ToolResult::error("Failed to launch: boom"), None);
        assert_eq!(plain_none.is_error, Some(true));
        assert!(plain_none.structured_content.is_none());
        assert_eq!(text_blocks(&plain_none), ["Failed to launch: boom"]);

        let plain_quiet =
            attach_launch_focus_guard(ToolResult::error("Failed to launch: boom"), Some(&quiet));
        assert_eq!(plain_quiet.is_error, Some(true));
        assert!(plain_quiet.structured_content.is_none());
        assert_eq!(text_blocks(&plain_quiet), ["Failed to launch: boom"]);

        let plain_restored =
            attach_launch_focus_guard(ToolResult::error("Failed to launch: boom"), Some(&restored));
        assert_eq!(plain_restored.is_error, Some(true));
        let s = plain_restored.structured_content.as_ref().unwrap();
        assert_eq!(s["focus_changed"], true);
        assert_eq!(s["focus_restored"], true);
        assert_eq!(s["focus_outcome"], "restored");
        let texts = text_blocks(&plain_restored);
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0], "Failed to launch: boom");
        assert!(texts[1].contains("focus_outcome=restored"), "{}", texts[1]);

        let plain_grab = attach_launch_focus_guard(
            ToolResult::error("Failed to launch: boom"),
            Some(&grab_only),
        );
        assert_eq!(plain_grab.is_error, Some(true));
        let s = plain_grab.structured_content.as_ref().unwrap();
        assert_eq!(s["focus_changed"], false);
        assert_eq!(s["focus_restored"], false);
        assert_eq!(s["grab_held_by"], 77);
        assert_eq!(text_blocks(&plain_grab).len(), 2);

        let timeout_quiet = attach_launch_focus_guard(
            launch_handoff_timeout_result("Nautilus", 4242, 8),
            Some(&quiet),
        );
        let s = timeout_quiet.structured_content.as_ref().unwrap();
        assert_eq!(s["code"], "launch_handoff_timeout");
        assert_eq!(s["effect"], "refused");
        assert!(s.get("focus_changed").is_none());
        assert_eq!(text_blocks(&timeout_quiet).len(), 1);

        let timeout_restored = attach_launch_focus_guard(
            launch_handoff_timeout_result("Nautilus", 4242, 8),
            Some(&restored),
        );
        assert_eq!(timeout_restored.is_error, Some(true));
        let s = timeout_restored.structured_content.as_ref().unwrap();
        assert_eq!(s["code"], "launch_handoff_timeout");
        assert_eq!(s["effect"], "refused");
        assert_eq!(s["launcher_pid"], 4242);
        assert_eq!(s["focus_changed"], true);
        assert_eq!(s["focus_restored"], true);
        assert_eq!(s["focus_outcome"], "restored");
        assert_eq!(text_blocks(&timeout_restored).len(), 2);
    }

    fn wait_for_window_viewable(
        conn: &x11rb::rust_connection::RustConnection,
        window: x11rb::protocol::xproto::Window,
    ) -> anyhow::Result<()> {
        use x11rb::protocol::xproto::{ConnectionExt as _, MapState};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if conn.get_window_attributes(window)?.reply()?.map_state == MapState::VIEWABLE {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("window 0x{window:x} did not become viewable within 2s");
    }

    fn create_test_window(
        conn: &x11rb::rust_connection::RustConnection,
        root: x11rb::protocol::xproto::Window,
        pos: i16,
        pid: Option<u32>,
    ) -> anyhow::Result<x11rb::protocol::xproto::Window> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{
            AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
        };
        use x11rb::wrapper::ConnectionExt as _;
        let id = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            id,
            root,
            pos,
            pos,
            64,
            64,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        if let Some(pid) = pid {
            let pid_atom = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
            conn.change_property32(PropMode::REPLACE, id, pid_atom, AtomEnum::CARDINAL, &[pid])?
                .check()?;
        }
        Ok(id)
    }

    fn read_window_prop32(
        conn: &x11rb::rust_connection::RustConnection,
        window: x11rb::protocol::xproto::Window,
        atom: u32,
    ) -> Option<Vec<u32>> {
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
        let reply = conn
            .get_property(false, window, atom, AtomEnum::ANY, 0, u32::MAX)
            .ok()?
            .reply()
            .ok()?;
        (reply.type_ != 0 && reply.format == 32)
            .then(|| reply.value32().map(Iterator::collect))
            .flatten()
    }

    struct RootPropertyGuard {
        root: x11rb::protocol::xproto::Window,
        saved: Vec<(u32, Option<Vec<u32>>)>,
    }

    impl RootPropertyGuard {
        fn capture(
            conn: &x11rb::rust_connection::RustConnection,
            root: x11rb::protocol::xproto::Window,
            atoms: &[u32],
        ) -> Self {
            let saved = atoms
                .iter()
                .copied()
                .map(|atom| (atom, read_window_prop32(conn, root, atom)))
                .collect();
            Self { root, saved }
        }
    }

    impl Drop for RootPropertyGuard {
        fn drop(&mut self) {
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
            use x11rb::wrapper::ConnectionExt as _;
            if let Ok((conn, _)) = x11rb::rust_connection::RustConnection::connect(None) {
                for (atom, value) in &self.saved {
                    match value {
                        Some(values) => {
                            let _ = conn.change_property32(
                                PropMode::REPLACE,
                                self.root,
                                *atom,
                                AtomEnum::WINDOW,
                                values,
                            );
                        }
                        None => {
                            let _ = conn.delete_property(self.root, *atom);
                        }
                    }
                }
                let _ = conn.flush();
            }
        }
    }

    struct FakeEwmhWm {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeEwmhWm {
        fn start(
            root: x11rb::protocol::xproto::Window,
            active_atom: u32,
            stacking_atom: u32,
        ) -> anyhow::Result<Self> {
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{
                AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, PropMode,
            };
            use x11rb::protocol::Event;
            use x11rb::rust_connection::RustConnection;
            use x11rb::wrapper::ConnectionExt as _;

            let (conn, _) = RustConnection::connect(None)?;
            conn.change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            )?
            .check()?;
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = std::sync::Arc::clone(&stop);
            let handle = std::thread::Builder::new()
                .name("cua-test-fake-wm".into())
                .spawn(move || {
                    while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                        loop {
                            match conn.poll_for_event() {
                                Ok(Some(Event::ClientMessage(msg)))
                                    if msg.type_ == active_atom && msg.window != 0 =>
                                {
                                    let target = msg.window;
                                    let _ = conn.change_property32(
                                        PropMode::REPLACE,
                                        root,
                                        active_atom,
                                        AtomEnum::WINDOW,
                                        &[target],
                                    );
                                    if let Some(mut stack) =
                                        read_window_prop32(&conn, root, stacking_atom)
                                    {
                                        stack.retain(|&w| w != 0 && w != target);
                                        if !stack.is_empty() {
                                            stack.push(target);
                                            let _ = conn.change_property32(
                                                PropMode::REPLACE,
                                                root,
                                                stacking_atom,
                                                AtomEnum::WINDOW,
                                                &stack,
                                            );
                                        }
                                    }
                                    let _ = conn.flush();
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => break,
                                Err(_) => return,
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                })?;
            Ok(Self {
                stop,
                handle: Some(handle),
            })
        }
    }

    impl Drop for FakeEwmhWm {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    async fn restore_launch_focus_restores_prior_window_even_for_same_pid() -> anyhow::Result<()> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
        use x11rb::rust_connection::RustConnection;

        let _lock = crate::test_env::x11_focus_lock().lock().await;

        let (conn, screen_num) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let pid = std::process::id();
        let prior = create_test_window(&conn, root, 20, Some(pid))?;
        let second = create_test_window(&conn, root, 140, Some(pid))?;
        for id in [prior, second] {
            conn.map_window(id)?.check()?;
            wait_for_window_viewable(&conn, id)?;
        }
        conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
            .check()?;
        assert_eq!(conn.get_input_focus()?.reply()?.focus, prior);

        let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");

        conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?
            .check()?;
        assert_eq!(conn.get_input_focus()?.reply()?.focus, second);

        let report = restore_launch_focus(Some(snapshot), std::time::Duration::ZERO)
            .await
            .expect("focus guard report");
        let restored_focus = conn.get_input_focus()?.reply()?.focus;
        let _ = conn.destroy_window(second);
        let _ = conn.destroy_window(prior);
        let _ = conn.flush();

        assert!(report.changed, "expected focus change to be detected");
        assert!(report.restored, "expected focus to be restored: {report:?}");
        assert_eq!(report.outcome(), Some("restored"));
        assert_eq!(restored_focus, prior);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    async fn restore_launch_focus_waits_for_async_focus_change_on_x11() -> anyhow::Result<()> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
        use x11rb::rust_connection::RustConnection;

        let _lock = crate::test_env::x11_focus_lock().lock().await;
        let (conn, screen_num) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let prior = create_test_window(&conn, root, 20, None)?;
        let second = create_test_window(&conn, root, 140, None)?;
        for id in [prior, second] {
            conn.map_window(id)?.check()?;
            wait_for_window_viewable(&conn, id)?;
        }
        conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
            .check()?;
        let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");

        // Simulate an async `xdg-open` handler (e.g. exo-open / gio open) whose
        // child steals focus after the launcher process has already exited 0.
        let stealer = std::thread::spawn(move || -> anyhow::Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(120));
            let (conn, _) = RustConnection::connect(None)?;
            conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?
                .check()?;
            Ok(())
        });

        let started = std::time::Instant::now();
        let report = restore_launch_focus(Some(snapshot), XDG_OPEN_FOCUS_WAIT)
            .await
            .expect("focus guard report");
        let elapsed = started.elapsed();
        stealer.join().expect("stealer thread")?;

        let restored_focus = conn.get_input_focus()?.reply()?.focus;
        let _ = conn.destroy_window(second);
        let _ = conn.destroy_window(prior);
        let _ = conn.flush();

        assert!(
            report.changed,
            "expected delayed focus steal to be detected"
        );
        assert!(report.restored, "expected focus to be restored: {report:?}");
        assert_eq!(report.outcome(), Some("restored"));
        assert_eq!(restored_focus, prior);
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "expected early exit once focus moved, took {elapsed:?}"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a bare live X11 server (run under xvfb-run)"]
    async fn restore_launch_focus_handles_client_list_fallback_to_stacking_publication(
    ) -> anyhow::Result<()> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, InputFocus, PropMode};
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        let _lock = crate::test_env::x11_focus_lock().lock().await;
        let (conn, screen_num) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let active_atom = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
            .reply()?
            .atom;
        let list_atom = conn.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
        let stacking_atom = conn
            .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")?
            .reply()?
            .atom;
        let _props =
            RootPropertyGuard::capture(&conn, root, &[active_atom, list_atom, stacking_atom]);

        let prior = create_test_window(&conn, root, 20, Some(std::process::id()))?;
        let second = create_test_window(&conn, root, 140, Some(std::process::id()))?;
        conn.map_window(prior)?.check()?;
        wait_for_window_viewable(&conn, prior)?;

        // Mimic single-window xfwm4 where `_NET_CLIENT_LIST_STACKING` carries
        // no non-zero entries (`[0]`) and only `_NET_CLIENT_LIST` names `prior`.
        conn.change_property32(
            PropMode::REPLACE,
            root,
            list_atom,
            AtomEnum::WINDOW,
            &[0, prior],
        )?
        .check()?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            stacking_atom,
            AtomEnum::WINDOW,
            &[0],
        )?
        .check()?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            active_atom,
            AtomEnum::WINDOW,
            &[prior],
        )?
        .check()?;
        conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
            .check()?;

        let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");
        let _wm = FakeEwmhWm::start(root, active_atom, stacking_atom)?;

        let stealer = std::thread::spawn(move || -> anyhow::Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let (conn, _) = RustConnection::connect(None)?;
            conn.map_window(second)?.check()?;
            wait_for_window_viewable(&conn, second)?;
            conn.change_property32(
                PropMode::REPLACE,
                root,
                list_atom,
                AtomEnum::WINDOW,
                &[prior, second],
            )?;
            conn.change_property32(
                PropMode::REPLACE,
                root,
                stacking_atom,
                AtomEnum::WINDOW,
                &[prior, second],
            )?;
            conn.change_property32(
                PropMode::REPLACE,
                root,
                active_atom,
                AtomEnum::WINDOW,
                &[second],
            )?;
            conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?
                .check()?;
            Ok(())
        });

        let started = std::time::Instant::now();
        let report = restore_launch_focus(Some(snapshot), XDG_OPEN_FOCUS_WAIT)
            .await
            .expect("focus guard report");
        let elapsed = started.elapsed();
        stealer.join().expect("stealer thread")?;

        let restored_focus = conn.get_input_focus()?.reply()?.focus;
        let restored_active = read_window_prop32(&conn, root, active_atom);
        let restored_stack = read_window_prop32(&conn, root, stacking_atom);
        drop(_wm);
        drop(_props);
        let _ = conn.destroy_window(second);
        let _ = conn.destroy_window(prior);
        let _ = conn.flush();

        assert!(report.changed, "expected delayed launch change: {report:?}");
        assert!(report.restored, "expected restore to hold: {report:?}");
        assert_eq!(report.outcome(), Some("restored"));
        assert_eq!(restored_focus, prior);
        assert_eq!(restored_active, Some(vec![prior]));
        assert_eq!(restored_stack, Some(vec![second, prior]));
        assert!(
            elapsed < std::time::Duration::from_millis(1200),
            "expected early exit once stacking published, took {elapsed:?}"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a bare live X11 server with MIT-SCREEN-SAVER (run under xvfb-run)"]
    async fn restore_launch_focus_restores_when_preexisting_other_pid_window_activates(
    ) -> anyhow::Result<()> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, InputFocus, PropMode};
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        let _lock = crate::test_env::x11_focus_lock().lock().await;
        let (conn, screen_num) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let active_atom = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
            .reply()?
            .atom;
        let list_atom = conn.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
        let stacking_atom = conn
            .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")?
            .reply()?
            .atom;
        let _props =
            RootPropertyGuard::capture(&conn, root, &[active_atom, list_atom, stacking_atom]);

        let prior_pid = std::process::id();
        let browser_pid = if prior_pid == 1 { 2 } else { prior_pid - 1 };
        let prior = create_test_window(&conn, root, 20, Some(prior_pid))?;
        let browser = create_test_window(&conn, root, 140, Some(browser_pid))?;
        for id in [prior, browser] {
            conn.map_window(id)?.check()?;
            wait_for_window_viewable(&conn, id)?;
        }

        // Both windows already exist in `_NET_CLIENT_LIST` (warm browser opening a new tab).
        conn.change_property32(
            PropMode::REPLACE,
            root,
            list_atom,
            AtomEnum::WINDOW,
            &[prior, browser],
        )?
        .check()?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            stacking_atom,
            AtomEnum::WINDOW,
            &[browser, prior],
        )?
        .check()?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            active_atom,
            AtomEnum::WINDOW,
            &[prior],
        )?
        .check()?;
        conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
            .check()?;

        // Ensure XScreenSaver idle time strictly exceeds `captured.elapsed() + 2ms`
        // even on a freshly started Xvfb server.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");
        let _wm = FakeEwmhWm::start(root, active_atom, stacking_atom)?;

        // Activate the already-open browser without any user input.
        conn.change_property32(
            PropMode::REPLACE,
            root,
            stacking_atom,
            AtomEnum::WINDOW,
            &[prior, browser],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            active_atom,
            AtomEnum::WINDOW,
            &[browser],
        )?;
        conn.set_input_focus(InputFocus::PARENT, browser, x11rb::CURRENT_TIME)?
            .check()?;

        let report = restore_launch_focus(Some(snapshot), XDG_OPEN_FOCUS_WAIT)
            .await
            .expect("focus guard report");
        let restored_focus = conn.get_input_focus()?.reply()?.focus;
        let restored_active = read_window_prop32(&conn, root, active_atom);
        drop(_wm);
        drop(_props);
        let _ = conn.destroy_window(browser);
        let _ = conn.destroy_window(prior);
        let _ = conn.flush();

        assert!(report.changed, "expected focus change: {report:?}");
        assert!(
            !report.user_selection,
            "programmatic activation of an existing window must not be treated as user_selection: {report:?}"
        );
        assert!(report.restored, "expected restore to hold: {report:?}");
        assert_eq!(report.outcome(), Some("restored"));
        assert_eq!(restored_focus, prior);
        assert_eq!(restored_active, Some(vec![prior]));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    async fn restore_launch_focus_respects_bound_action_deadline_across_spawn_blocking(
    ) -> anyhow::Result<()> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
        use x11rb::rust_connection::RustConnection;

        let _lock = crate::test_env::x11_focus_lock().lock().await;
        let (conn, screen_num) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let prior = create_test_window(&conn, root, 20, None)?;
        conn.map_window(prior)?.check()?;
        wait_for_window_viewable(&conn, prior)?;
        conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
            .check()?;
        let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");

        let action = crate::input::action::Action::new(std::time::Duration::from_millis(80));
        let started = std::time::Instant::now();
        let report = {
            let _bound = crate::input::action::bind(action);
            restore_launch_focus(Some(snapshot), std::time::Duration::from_secs(5))
                .await
                .expect("focus guard report")
        };
        let elapsed = started.elapsed();

        let _ = conn.destroy_window(prior);
        let _ = conn.flush();

        assert!(!report.changed, "unexpected focus change: {report:?}");
        assert!(
            elapsed < std::time::Duration::from_millis(1000),
            "expected outer 80ms Action deadline to clamp 5s wait across spawn_blocking, took {elapsed:?}"
        );
        Ok(())
    }
}
