// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};

use super::impl_::{chromium_family_program, exec_basename, window_record_json};

// ── launch_app ───────────────────────────────────────────────────────────────

pub struct LaunchAppTool;
static LAUNCH_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Spawn a launcher command line (an executable plus arguments, e.g. an XDG
/// `Exec=` value with field codes stripped) in the background and return the
/// child pid.
fn spawn_launch_command(cmd: &str, additional_arguments: &[String]) -> std::io::Result<u32> {
    let mut parts = cmd.split_whitespace();
    let prog = parts.next().unwrap_or(cmd);
    let mut rest: Vec<String> = parts.map(str::to_owned).collect();
    rest.extend(additional_arguments.iter().cloned());
    let mut launch = std::process::Command::new(prog);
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
    if chromium_family_program(prog)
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
                "launch_path":{"type":"string","description":"Round-trip the `launch_path` returned by `list_apps` — the Exec= command from the .desktop file with XDG field codes already stripped. Highest precedence on Linux; spawned directly via the system shell."},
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
        if args.get("cdp_debugging_port").is_some() {
            return ToolResult::error(
                cua_driver_core::launch_guard::CDP_DEBUGGING_PORT_LAUNCH_REFUSAL,
            );
        }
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

        // Snapshot the top-levels before spawning so a window created by an
        // already-running service (D-Bus activation) can be told apart.
        let windows_before: std::collections::HashSet<u64> =
            tokio::task::spawn_blocking(|| crate::wayland::list_windows_dispatch(None))
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|w| w.xid)
                .collect();
        let result = tokio::task::spawn_blocking(
            move || -> anyhow::Result<(String, Option<u32>, String)> {
                // Open URLs via xdg-open.
                if !urls.is_empty() {
                    let mut children = Vec::new();
                    for url in &urls {
                        children.push((
                            url.clone(),
                            std::process::Command::new("xdg-open").arg(url).spawn()?,
                        ));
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
                            return Ok((
                                format!("✅ Launched {cmd} (pid {pid}) in background."),
                                Some(pid),
                                cmd.to_owned(),
                            ));
                        }
                        Err(spawn_error) => {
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
                                return Err(unlaunchable_command_error(
                                    &spawn_error,
                                    cmd,
                                    std::env::var_os("PATH").as_deref(),
                                    &installed,
                                ));
                            }
                            let child = std::process::Command::new("xdg-open").arg(cmd).spawn()?;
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

        match result {
            Ok(Ok((message, pid_opt, name))) => {
                if let Some(launcher_pid) = pid_opt {
                    // `name` may carry NUL-separated match keys (display name,
                    // query, Exec=) for a desktop-entry launch.
                    let query = name.clone();
                    let name = name.split('\u{0}').next().unwrap_or("").to_owned();
                    let resolved = tokio::task::spawn_blocking(move || {
                        resolve_launched_windows(launcher_pid, &query, &windows_before)
                    })
                    .await
                    .unwrap_or_else(|_| LaunchedWindows::default());
                    let windows: Vec<Value> =
                        resolved.windows.iter().map(window_record_json).collect();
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
                    if resolved.handed_off {
                        match resolved.pid {
                            Some(pid) => {
                                structured["handoff"] = json!("dbus_activation");
                                text.push_str(&format!(
                                    " The launcher handed the request to another process \
                                     (a wrapper or D-Bus activation); the window belongs to pid {pid}."
                                ));
                            }
                            None => {
                                // The launcher exited (D-Bus activation or a failed
                                // start) and the hand-off budget in
                                // `resolve_launched_windows` passed with no new
                                // window ever appearing. This is not a success: we
                                // have no pid, no window, and no way to know the app
                                // actually started. Report a typed refusal instead
                                // of a `pid: null` shape that reads as success.
                                return launch_handoff_timeout_result(
                                    &name,
                                    launcher_pid,
                                    LAUNCH_HANDOFF_BUDGET.as_secs(),
                                );
                            }
                        }
                    }
                    ToolResult::text(text).with_structured(structured)
                } else {
                    ToolResult::text(message).with_structured(json!({
                        "pid": Value::Null,
                        "bundle_id": Value::Null,
                        "name": name,
                        "running": Value::Null,
                        "active": false,
                        "windows": [],
                    }))
                }
            }
            Ok(Err(e)) => launch_failure_result(&e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

/// Whether a program of this name may exist: a path that exists, or a file of
/// that name in a directory of `search_path`. A probe that answers "not found"
/// or "not a directory" (a search path entry that is a file) shows absence;
/// a probe that fails for another reason (for example a permission error)
/// leaves it open. Without a search path absence cannot be shown, because the
/// system's default search path then applies and differs between C libraries,
/// so it answers `true` and the caller keeps the plain error.
fn program_may_exist(program: &str, search_path: Option<&std::ffi::OsStr>) -> bool {
    let may_exist = |path: &std::path::Path| match path.try_exists() {
        Ok(exists) => exists,
        Err(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    };
    if program.contains('/') {
        return may_exist(std::path::Path::new(program));
    }
    match search_path {
        Some(search_path) => {
            std::env::split_paths(search_path).any(|dir| may_exist(&dir.join(program)))
        }
        None => true,
    }
}

/// Whether the command may refer to an installed application, by any of the
/// criteria of [`match_installed_app`] (without its uniqueness rule, so an
/// ambiguous name counts) or by the program of an installed `launch_path`
/// (so a launcher requested with other arguments counts).
fn names_installed_app(apps: &[crate::installed_apps::InstalledApp], command: &str) -> bool {
    let query = command.to_ascii_lowercase();
    if query.is_empty() {
        return false;
    }
    let program = command.split_whitespace().next();
    apps.iter().any(|app| {
        let name = app.name.to_ascii_lowercase();
        name.contains(&query)
            || app.bundle_id.to_ascii_lowercase() == query
            || exec_basename(&app.launch_path) == query
            || (program.is_some() && app.launch_path.split_whitespace().next() == program)
    })
}

/// The error for a command whose direct spawn failed and that matched no
/// installed application and no path `xdg-open` could open. The spawn error
/// `NotFound` alone does not show that nothing by that name exists: Linux
/// reports it as well for a program whose script interpreter or ELF loader is
/// missing. Only when the program is also absent from the path and from
/// `search_path` is it the typed refusal; any other case keeps the plain error.
/// So does a command that may refer to an installed application (see
/// [`names_installed_app`]), whose launcher program is then the thing that is
/// missing, or whose name is ambiguous.
/// The probe runs after the spawn failed, so a file that changes in between can
/// misclassify one launch; the result is a hint for the caller, not a lock.
fn unlaunchable_command_error(
    spawn_error: &std::io::Error,
    cmd: &str,
    search_path: Option<&std::ffi::OsStr>,
    installed: &[crate::installed_apps::InstalledApp],
) -> anyhow::Error {
    let not_found = AppNotFound {
        name: cmd.to_owned(),
    };
    let program = cmd.split_whitespace().next().unwrap_or(cmd);
    if spawn_error.kind() == std::io::ErrorKind::NotFound
        && !names_installed_app(installed, cmd)
        && !program_may_exist(program, search_path)
    {
        not_found.into()
    } else {
        anyhow::anyhow!("{not_found}")
    }
}

/// The result for a launch that failed before an app started: the typed
/// refusal for a missing application, plain text for every other failure.
fn launch_failure_result(error: &anyhow::Error) -> ToolResult {
    match error.downcast_ref::<AppNotFound>() {
        Some(not_found) => app_not_found_result(not_found),
        None => ToolResult::error(format!("Failed to launch: {error}")),
    }
}

/// The requested command (`name` or `launch_path`) is neither an executable on PATH nor an installed
/// `.desktop` application, and not something `xdg-open` could open.
#[derive(Debug)]
struct AppNotFound {
    name: String,
}

impl std::fmt::Display for AppNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is not an executable on PATH and matches no installed .desktop \
             application. Call list_apps and round-trip its launch_path.",
            self.name
        )
    }
}

impl std::error::Error for AppNotFound {}

/// Nothing launchable matches the name: no process was started, so this is a
/// refusal (`code: "app_not_found"`) the caller can tell apart from a launch
/// that failed after it began.
fn app_not_found_result(not_found: &AppNotFound) -> ToolResult {
    ToolResult::error(format!("Failed to launch: {not_found}")).with_structured(json!({
        "code": "app_not_found",
        "effect": "refused",
        "name": not_found.name,
        "pid": Value::Null,
        "running": Value::Null,
    }))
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
        let all = crate::wayland::list_windows_dispatch(None);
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

    #[test]
    fn a_program_may_exist_by_path_or_in_a_search_path_directory() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cua-present"), "").unwrap();
        let search_path = std::env::join_paths([other.path(), dir.path()]).unwrap();
        let search_path = Some(search_path.as_os_str());
        assert!(program_may_exist("cua-present", search_path));
        assert!(!program_may_exist("cua-absent", search_path));
        let absolute = dir.path().join("cua-present");
        assert!(program_may_exist(absolute.to_str().unwrap(), search_path));
        assert!(!program_may_exist(
            dir.path().join("cua-absent").to_str().unwrap(),
            search_path
        ));
        // A search path entry that is a file, not a directory, holds no
        // program, so it shows absence.
        let not_a_directory = std::env::join_paths([absolute.as_path()]).unwrap();
        assert!(!program_may_exist(
            "cua-absent",
            Some(not_a_directory.as_os_str())
        ));
        // A probe that cannot tell (here a directory without search
        // permission, where the platform lets it fail) leaves it open.
        let sealed = dir.path().join("sealed");
        std::fs::create_dir(&sealed).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let blocked = sealed.join("cua-absent");
        if blocked.try_exists().is_err() {
            let search_path = std::env::join_paths([sealed.as_path()]).unwrap();
            assert!(program_may_exist(
                "cua-absent",
                Some(search_path.as_os_str())
            ));
        }
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
        // With no search path, absence cannot be shown.
        assert!(program_may_exist("cua-absent", None));
    }
}
