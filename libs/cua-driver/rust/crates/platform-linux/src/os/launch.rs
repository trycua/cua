// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    input::{FocusGuardReport, FocusSnapshot},
    installed_apps::{list_installed_apps, InstalledApp},
    wayland,
};
use cua_driver_core::{
    desktop_state::{foreground::operation_deadline, spawn_blocking, DesktopMode},
    os_backend::{
        owner_of_launch, Launch, LaunchDetail, LaunchFault, LaunchOwner, LaunchRoute, LaunchSearch,
        Launched, Refusal, WindowId, WindowRecord,
    },
};
use std::{
    collections::HashSet,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// How long an app may take to show a window while its launcher still runs
/// (LibreOffice on a small VM needs well over ten seconds).
const STARTING_BUDGET: Duration = Duration::from_secs(20);
/// And once the launcher has exited: a wrapper or a D-Bus activation has taken
/// over, so the window is either imminent or never coming.
const HANDOFF_BUDGET: Duration = Duration::from_secs(8);

/// How long a window may still take the focus after `xdg-open` exits 0
/// without a pid to follow, or after a launch whose window has not come yet.
/// The wait ends as soon as the focus moves, a window opens or the prior one
/// closes.
const FOCUS_WAIT: Duration = Duration::from_millis(1500);

pub(crate) async fn launch(launch: Launch) -> Result<Launched, Refusal> {
    // An X11 window manager activates a new window, which takes the user's
    // focus.
    let focus = match DesktopMode::foreground() || wayland::is_wayland() {
        true => None,
        false => spawn_blocking(FocusSnapshot::capture).await.ok().flatten(),
    };
    let done = spawn_blocking(move || {
        // A process that already ran may open the window.
        let before = match launch.urls.as_slice() {
            [] => (wayland::list_windows_dispatch(None).iter())
                .map(|window| WindowId(window.xid))
                .collect(),
            _ => HashSet::new(),
        };
        let started = start(launch)?;
        Ok(follow(started, &before))
    })
    .await
    .map_err(Refusal::task)?;

    let (launched, wait) = match done {
        // Nothing ran, so nothing can have moved the focus.
        Err(NotStarted(error)) => return Err(LaunchFault::Failed(error).into()),
        Ok(Ok(launched)) if launched.windows.is_empty() => (Ok(launched), FOCUS_WAIT),
        Ok(launched) => (launched, Duration::ZERO),
    };
    let until = (!wait.is_zero()).then(|| operation_deadline(wait));
    let moved = give_focus_back(focus, until).await;
    match launched {
        Ok(mut launched) => {
            if let LaunchDetail::Linux { focus, .. } = &mut launched.native {
                *focus = moved;
            }
            Ok(launched)
        }
        Err(fault) => Err(Refusal::Launch {
            fault,
            focus: moved.map(Box::new),
        }),
    }
}

/// Every launch is in the background, so even a second window of the app that
/// already has the focus gives it back: the guard is not told the app's pid,
/// for which it would leave the focus on a dialog.
async fn give_focus_back(
    focus: Option<FocusSnapshot>,
    until: Option<Instant>,
) -> Option<FocusGuardReport> {
    let focus = focus?;
    spawn_blocking(move || focus.restore_if_changed_until(None, until))
        .await
        .ok()
}

// ── Starting it ──────────────────────────────────────────────────────────────

/// No process was started.
struct NotStarted(String);

enum Started {
    Command {
        launcher: u32,
        command: String,
        /// The desktop entry a name stood for.
        entry: Option<InstalledApp>,
    },
    /// `xdg-open` runs for these targets. It may start a helper and exit, so
    /// its pid is not the app's.
    Opening(LaunchRoute, String, Vec<(String, Child)>),
}

/// URLs go to `xdg-open`, else a launch path or a name is a command line, a
/// desktop entry or something `xdg-open` can open, in this order.
fn start(launch: Launch) -> Result<Started, NotStarted> {
    let not_started = |error: String| NotStarted(format!("Failed to launch: {error}"));
    if !launch.urls.is_empty() {
        let route = LaunchRoute::Urls(launch.urls.len());
        let mut opening: Vec<(String, Child)> = Vec::new();
        for url in launch.urls {
            match xdg_open(&url) {
                Ok(child) => opening.push((url, child)),
                Err(error) => {
                    opening.into_iter().for_each(|(_, child)| reap(child));
                    return Err(not_started(error.to_string()));
                }
            }
        }
        return Ok(Started::Opening(route, "xdg-open".to_owned(), opening));
    }
    let command = launch.launch_path.or(launch.name).unwrap_or_default();
    let arguments = &launch.additional_arguments;
    if let Ok(launcher) = spawn(&command, arguments) {
        return Ok(Started::Command {
            launcher,
            command,
            entry: None,
        });
    }
    let installed = list_installed_apps();
    if let Some(app) = installed_app(&installed, &command) {
        let launcher = spawn(&app.launch_path, arguments).map_err(|error| {
            not_started(format!(
                "'{command}' matched installed app '{}' but its launcher `{}` failed to start: \
                 {error}",
                app.name, app.launch_path
            ))
        })?;
        return Ok(Started::Command {
            launcher,
            command,
            entry: Some(app.clone()),
        });
    }
    if !command.contains("://") && !std::path::Path::new(&command).exists() {
        return Err(not_started(format!(
            "'{command}' is not an executable on PATH and matches no installed .desktop \
             application. Call list_apps and round-trip its launch_path."
        )));
    }
    let child = xdg_open(&command).map_err(|error| not_started(error.to_string()))?;
    let opening = vec![(command.clone(), child)];
    Ok(Started::Opening(LaunchRoute::Opened, command, opening))
}

fn xdg_open(target: &str) -> std::io::Result<Child> {
    Command::new("xdg-open").arg(target).spawn()
}

/// Start an executable plus arguments, such as an XDG `Exec=` value with its
/// field codes stripped, and return its pid.
fn spawn(command: &str, arguments: &[String]) -> std::io::Result<u32> {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or(command);
    let mut arguments: Vec<&str> = words.chain(arguments.iter().map(String::as_str)).collect();
    const ACCESSIBLE: &str = "--force-renderer-accessibility";
    if chromium_family_program(program) && !arguments.contains(&ACCESSIBLE) {
        arguments.push(ACCESSIBLE);
    }
    let child = Command::new(program)
        .args(&arguments)
        // In private-worker mode stdout is the JSON-RPC stream to the SDK, and
        // an app that logs there would corrupt it.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Accessibility for this child only: GNOME's global switch can start
        // Orca. A toolkit that does not need these ignores them.
        .env("ACCESSIBILITY_ENABLED", "1")
        .env("NO_AT_BRIDGE", "0")
        .spawn()?;
    let pid = child.id();
    reap(child);
    Ok(pid)
}

/// Collect the exit status of a child nobody waits for. An exited app would
/// stay a zombie for as long as the driver runs, and still look alive.
/// Ignoring `SIGCHLD` would do that for the whole process, `Command::status`
/// included.
fn reap(mut child: Child) {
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

/// The desktop application `query` names: its display name, desktop-file id
/// or program, or else the only one whose name contains it.
fn installed_app<'a>(apps: &'a [InstalledApp], query: &str) -> Option<&'a InstalledApp> {
    let query = query.to_ascii_lowercase();
    if query.is_empty() {
        return None;
    }
    let is = |name: &str| name.eq_ignore_ascii_case(&query);
    let exact = |app: &&InstalledApp| {
        is(&app.name) || is(&app.bundle_id) || exec_basename(&app.launch_path) == query
    };
    let mut similar = apps
        .iter()
        .filter(|app| app.name.to_ascii_lowercase().contains(&query));
    apps.iter()
        .find(exact)
        .or_else(|| match (similar.next(), similar.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        })
}

// ── What came of it ──────────────────────────────────────────────────────────

fn follow(started: Started, before: &HashSet<WindowId>) -> Result<Launched, LaunchFault> {
    let linux = |route| LaunchDetail::Linux { route, focus: None };
    let (launcher, command, entry) = match started {
        Started::Opening(route, name, opening) => {
            for (target, child) in opening {
                if let Some(reason) = xdg_open_failure(child) {
                    let error = format!("Failed to launch: could not open '{target}': {reason}");
                    return Err(LaunchFault::Failed(error));
                }
            }
            return Ok(Launched {
                name,
                bundle_id: None,
                pid: None,
                running: None,
                windows: Vec::new(),
                native: linux(route),
            });
        }
        Started::Command {
            launcher,
            command,
            entry,
        } => (launcher, command, entry),
    };
    let names: Vec<String> = match &entry {
        Some(app) => vec![app.name.clone(), command.clone(), app.launch_path.clone()],
        None => vec![command.clone()],
    };
    let search = LaunchSearch {
        launcher,
        names: &names,
        before,
    };
    let (name, entry) = match entry {
        Some(app) => (app.name, Some((app.launch_path, command))),
        None => (command, None),
    };
    let owner = match await_owner(&search) {
        Some(owner) => owner,
        // Neither a process nor a window shows that the app started.
        None if process_exited(launcher) => {
            return Err(LaunchFault::HandoffTimedOut {
                name,
                launcher,
                waited_secs: HANDOFF_BUDGET.as_secs(),
            })
        }
        None => LaunchOwner {
            pid: launcher,
            windows: Vec::new(),
        },
    };
    Ok(Launched {
        name,
        bundle_id: None,
        pid: Some(owner.pid),
        running: Some(true),
        windows: owner.windows,
        native: linux(LaunchRoute::Command {
            launcher,
            entry,
            handed_off: owner.pid != launcher,
        }),
    })
}

fn await_owner(search: &LaunchSearch<'_>) -> Option<LaunchOwner> {
    let started = Instant::now();
    let watch = (!wayland::is_wayland())
        .then(crate::x11::ClientListWatch::open)
        .flatten();
    loop {
        // A popup of a running app is new and carries the app's class, but
        // no launch opened it.
        let all = wayland::without_popups(wayland::list_windows_dispatch(None));
        let all: Vec<WindowRecord> = all.iter().map(Into::into).collect();
        let owner = owner_of_launch(
            search,
            &all,
            |window| crate::x11::window_is_splash(window.0),
            |pid| descends_from(pid, search.launcher),
        );
        let budget = match process_exited(search.launcher) {
            true => HANDOFF_BUDGET,
            false => STARTING_BUDGET,
        };
        if owner.is_some() || started.elapsed() >= budget {
            return owner;
        }
        // A launcher that exits sends no X event.
        let tick = Duration::from_millis(100);
        match &watch {
            Some(watch) => watch.wait(tick),
            None => std::thread::sleep(tick),
        }
    }
}

/// Why `xdg-open` failed, when it does so at once (2: no such file, 3: no
/// handler, 4: the action failed). It can become the app itself, so one that
/// still runs after a moment has succeeded.
fn xdg_open_failure(mut child: Child) -> Option<String> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        // One that is given up on is still owed its exit status.
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return None,
            Ok(Some(status)) => return Some(format!("xdg-open failed ({status})")),
            Ok(None) if Instant::now() >= deadline => {
                reap(child);
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                reap(child);
                return Some(format!("could not observe xdg-open: {e}"));
            }
        }
    }
}

/// The fields of `/proc/<pid>/stat` after the name, which can itself contain
/// spaces and parentheses: the state, then the parent.
fn proc_stat(pid: u32) -> Option<(String, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some((fields.next()?.to_owned(), fields.next()?.parse().ok()?))
}

/// Gone, or a zombie that the reaper has not collected yet.
fn process_exited(pid: u32) -> bool {
    proc_stat(pid).is_none_or(|(state, _)| state == "Z" || state == "X")
}

/// Whether `pid` descends from `ancestor`, as `soffice.bin` does from the
/// `oosplash` launcher that stays alive while it draws the window.
fn descends_from(pid: u32, ancestor: u32) -> bool {
    let parent = |pid: &u32| Some(proc_stat(*pid)?.1).filter(|parent| *parent > 0);
    std::iter::successors(parent(&pid), parent)
        .take(32)
        .any(|parent| parent == ancestor)
}

/// Return the lowercase basename of an executable token, stripping any
/// leading shell-wrapper words and quoting. `env FOO=1 /usr/bin/firefox %U`
/// → `firefox`. `firefox %u` → `firefox`.
pub(crate) fn exec_basename(s: &str) -> String {
    // Take the first whitespace-separated token that looks like a binary,
    // skipping `env`-style prefixes and `K=V` assignments.
    for tok in s.split_whitespace() {
        if tok == "env" {
            continue;
        }
        if tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('-') {
            // `FOO=bar` env-var assignment — skip.
            continue;
        }
        let cleaned = tok.trim_matches(|c| c == '"' || c == '\'');
        let basename = std::path::Path::new(cleaned)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(cleaned);
        return basename.to_ascii_lowercase();
    }
    String::new()
}

fn chromium_family_program(program: &str) -> bool {
    let basename = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    ["chrome", "chromium", "electron", "brave", "edge"]
        .iter()
        .any(|needle| basename.contains(needle))
}

#[cfg(test)]
mod x11_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, bundle_id: &str, launch_path: &str) -> InstalledApp {
        InstalledApp {
            name: name.to_owned(),
            bundle_id: bundle_id.to_owned(),
            launch_path: launch_path.to_owned(),
            last_used: None,
            startup_wm_class: None,
        }
    }

    #[test]
    fn a_name_finds_one_desktop_entry_or_none() {
        let apps = [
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
        ];
        for (query, found) in [
            ("google chrome", Some("google-chrome")),
            ("google-chrome-stable", Some("google-chrome")),
            ("chrome", Some("google-chrome")),
            ("file manager", Some("thunar")),
            // Two entries contain it.
            ("file man", None),
            ("gnome-calculator", None),
            ("", None),
        ] {
            let hit = installed_app(&apps, query).map(|app| app.bundle_id.as_str());
            assert_eq!(hit, found, "{query}");
        }
    }

    #[test]
    fn launched_children_are_reaped_instead_of_lingering_as_zombies() {
        // `/bin/sh` is the one executable POSIX and the Nix build sandbox both
        // guarantee.
        let pid = spawn("/bin/sh -c exit", &[]).expect("/bin/sh should spawn");
        let deadline = Instant::now() + Duration::from_secs(10);
        while proc_stat(pid).is_some() {
            assert!(Instant::now() < deadline, "pid {pid} was never reaped");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn a_child_process_descends_from_this_one_and_not_the_reverse() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        assert!(descends_from(child.id(), std::process::id()));
        assert!(!descends_from(std::process::id(), child.id()));
        assert!(!process_exited(child.id()));
        assert!(!descends_from(u32::MAX - 1, std::process::id()));
        assert!(process_exited(u32::MAX - 1));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn a_command_that_does_not_exist_leaves_the_error_plain() {
        use cua_driver_core::{os_backend::Operation, tool::Tool};
        let result = crate::registry::ToolState::new()
            .tool(Operation::Launch)
            .invoke(serde_json::json!({ "name": "cua-driver-nonexistent-binary-9950" }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(result.structured_content.is_none());
    }
}
