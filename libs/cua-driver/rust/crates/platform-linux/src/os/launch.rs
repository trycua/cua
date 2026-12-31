// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

mod urls;

use crate::{
    child_stdio::{opener, silent},
    input::{
        focus_guard::events,
        focus_report::{moves, FocusGuardReport},
        handback::SavedFocus,
        FocusSnapshot,
    },
    installed_apps::{defaults::Launcher, list_installed_apps, InstalledApp},
    proc_fs::read_process_stat,
    wayland,
};
use cua_driver_core::{
    desktop_state::{foreground::operation_deadline, spawn_blocking, DesktopMode},
    launch_guard::{contains_remote_debugging_flag, REMOTE_DEBUGGING_LAUNCH_REFUSAL},
    os::{
        owner_of_launch, Launch, LaunchOwner, LaunchSearch, Launched, Refusal, RefusalCode,
        WindowId, WindowRecord,
    },
    PreferredApp,
};
use std::{
    collections::HashSet,
    process::{Child, Command, ExitStatus},
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

/// How long an app may take to show a window while its launcher still runs
/// (LibreOffice on a small VM needs well over ten seconds).
const STARTING_BUDGET: Duration = Duration::from_secs(20);
/// And once the launcher has exited: a wrapper or a D-Bus activation has taken
/// over, so the window is either imminent or never coming.
const HANDOFF_BUDGET: Duration = Duration::from_secs(8);

/// Watch an indirect opener or a handoff with no window. The watch wakes
/// as soon as focus moves, a window opens or the prior one closes.
const FOCUS_WAIT: Duration = Duration::from_secs(2);

pub(crate) async fn launch(
    launch: Launch,
    browser: Option<PreferredApp>,
) -> Result<Launched, Refusal> {
    let plans = if launch.urls.is_empty() {
        let command = launch.launch_path.or(launch.name).unwrap_or_default();
        vec![Plan::Named(command, launch.additional_arguments)]
    } else {
        urls::resolve(launch.urls, browser, &launch.additional_arguments).await?
    };
    // One response can identify only one process. Give each invocation its
    // own focus guard and report the first target, without mixing owners.
    let mut first: Option<Launched> = None;
    for plan in plans {
        let app = spawn_blocking(move || launch_one(plan))
            .await
            .map_err(Refusal::task)??;
        if let Some(first) = &mut first {
            first.notes.extend(app.notes);
        } else {
            first = Some(app);
        }
    }
    first.ok_or_else(|| failed("No launch target"))
}

fn launch_one(plan: Plan) -> Result<Launched, Refusal> {
    // Include URL launches: a running app may map a new window on behalf
    // of the child, but a window that was already open is never evidence.
    let before = match plan {
        Plan::Open(_) => HashSet::new(),
        _ => wayland::list_windows_dispatch(None)
            .iter()
            .map(|window| WindowId(window.xid))
            .collect(),
    };
    let focus = match DesktopMode::foreground() || wayland::is_wayland() {
        true => None,
        false => FocusSnapshot::capture(),
    };
    // Subscribe before starting the handler so its first CreateNotify
    // can be handled before the window manager sees the map request.
    let guard = matches!(plan, Plan::Handler { argv: Some(_), .. })
        && focus
            .as_ref()
            .and_then(FocusSnapshot::previous_focus_window)
            .is_some()
        && events::start();
    let (mut launched, moved) = match start(plan)? {
        Started::Command { child, app, names } => {
            let hint = guard.then(|| events::BackgroundLaunch::track(child.id()));
            let launched = follow(child, app, &names, &before, hint);
            let app = launched.as_ref().ok();
            let until = app
                .filter(|app| app.windows.is_empty())
                .map(|_| operation_deadline(FOCUS_WAIT));
            let pid = app.and_then(|app| app.pid);
            (launched, give_focus_back(focus, pid, until))
        }
        Started::Opening(app, child) => {
            // An opener may exit well before the window appears or become
            // the app itself. Watch focus while collecting its exit status.
            let deadline = operation_deadline(FOCUS_WAIT);
            let status = reap(child);
            let moved = give_focus_back(focus, None, Some(deadline));
            let result =
                match status.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Ok(status)) if !status.success() => {
                        Err(failed(format!("Could not open {} ({status})", app.name)))
                    }
                    Ok(Err(error)) => Err(failed(error)),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        Err(failed("Could not observe the desktop launcher."))
                    }
                    _ => Ok(app),
                };
            (result, moved)
        }
    };
    let mut notes = moved.iter().flat_map(moves);
    match &mut launched {
        Ok(launched) => launched.notes.extend(notes),
        Err(_) => {
            if let Some(note) = notes.next() {
                launched = launched.map_err(|refusal| refusal.beside(note));
            }
        }
    }
    launched
}

/// A new handler is the target of the guard. A handoff to the very app
/// that held focus must still give it back, even for a second window.
fn give_focus_back(
    focus: Option<FocusSnapshot>,
    pid: Option<u32>,
    until: Option<Instant>,
) -> Option<FocusGuardReport> {
    let focus = focus?;
    let target = pid.filter(|pid| *pid != focus.prior().pid);
    Some(focus.restore_if_changed_until(target, until))
}

// ── Starting it ──────────────────────────────────────────────────────────────

#[derive(Debug)]
enum Plan {
    Named(String, Vec<String>),
    Handler {
        entry: Arc<Launcher>,
        argv: Option<Vec<String>>,
        urls: Vec<String>,
    },
    Open(String),
}

enum Started {
    Command {
        child: Child,
        app: Launched,
        names: Vec<String>,
    },
    /// The PID of a desktop helper does not identify the handler.
    Opening(Launched, Child),
}

fn failed(detail: impl std::fmt::Display) -> Refusal {
    Refusal::failed(detail.to_string()).reason("launch_failed")
}

/// Core checked the caller's command line. Apply the same check to every
/// value obtained from the association and to the expanded arguments.
fn check_argument(value: &str) -> Result<(), Refusal> {
    if contains_remote_debugging_flag(value) {
        return Err(Refusal::new(
            RefusalCode::InvalidArguments,
            REMOTE_DEBUGGING_LAUNCH_REFUSAL,
        ));
    }
    Ok(())
}

fn start(plan: Plan) -> Result<Started, Refusal> {
    match plan {
        Plan::Named(command, arguments) => start_named(command, &arguments),
        Plan::Open(url) => xdg_open("xdg-open".into(), &url),
        Plan::Handler { entry, argv, urls } => {
            let app = Launched {
                name: entry.name.clone(),
                bundle_id: Some(entry.identifier.clone()),
                ..Launched::default()
            };
            if let Some(argv) = argv {
                let mut command = Command::new(&argv[0]);
                if let Some(dir) = &entry.directory {
                    command.current_dir(dir);
                }
                match spawn_command(command.args(&argv[1..])) {
                    Ok(child) => {
                        let mut names = vec![
                            entry.name.clone(),
                            entry.identifier.clone(),
                            argv[0].clone(),
                        ];
                        names.extend(entry.startup_wm_class.clone());
                        return Ok(Started::Command { child, app, names });
                    }
                    // The entry can still support activation over D-Bus.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(failed(error)),
                }
            }
            // Preserve the exact association even when direct execution
            // isn't possible. Never retry an already-started command.
            let child = silent(
                Command::new("gio")
                    .arg("launch")
                    .arg(&entry.path)
                    .args(&urls),
            )
            .spawn()
            .or_else(|error| {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error);
                }
                silent(
                    Command::new("gtk-launch")
                        .arg("--")
                        .arg(format!("{}.desktop", entry.identifier))
                        .args(&urls),
                )
                .spawn()
            })
            .map_err(failed)?;
            Ok(Started::Opening(app, child))
        }
    }
}

fn start_named(command: String, arguments: &[String]) -> Result<Started, Refusal> {
    if let Ok(child) = spawn(&command, arguments) {
        return Ok(Started::Command {
            child,
            names: vec![command.clone()],
            app: Launched {
                name: command,
                ..Launched::default()
            },
        });
    }
    let installed = list_installed_apps();
    if let Some(app) = installed_app(&installed, &command) {
        check_argument(&app.launch_path)?;
        let child = spawn(&app.launch_path, arguments).map_err(|error| {
            failed(format_args!(
                "{} is installed, but `{}` failed to start: {error}",
                app.name, app.launch_path
            ))
        })?;
        return Ok(Started::Command {
            child,
            names: vec![app.name.clone(), command, app.launch_path.clone()],
            app: Launched {
                name: app.name.clone(),
                ..Launched::default()
            },
        });
    }
    if !command.contains("://") && !std::path::Path::new(&command).exists() {
        return Err(failed(format_args!(
            "'{command}' is neither a program on PATH nor an installed app; pass a launch_path \
             from list_apps"
        )));
    }
    xdg_open(command.clone(), &command)
}

fn xdg_open(name: String, target: &str) -> Result<Started, Refusal> {
    let child = opener("xdg-open", target).spawn().map_err(failed)?;
    let app = Launched {
        name,
        notes: vec!["xdg-open picks the app and does not say which one.".to_owned()],
        ..Launched::default()
    };
    Ok(Started::Opening(app, child))
}

fn spawn(command: &str, arguments: &[String]) -> std::io::Result<Child> {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or(command);
    spawn_command(Command::new(program).args(words).args(arguments))
}

/// The same tracked launch for a command and a desktop entry. Already
/// expanded arguments must never pass through split_whitespace or a shell.
fn spawn_command(command: &mut Command) -> std::io::Result<Child> {
    const ACCESSIBLE: &str = "--force-renderer-accessibility";
    if chromium_family_program(&command.get_program().to_string_lossy())
        && !command.get_args().any(|arg| arg == ACCESSIBLE)
    {
        command.arg(ACCESSIBLE);
    }
    silent(command)
        // Accessibility for this child only: GNOME's global switch can start
        // Orca. A toolkit that does not need these ignores them.
        .env("ACCESSIBILITY_ENABLED", "1")
        .env("NO_AT_BRIDGE", "0")
        .spawn()
}

/// Collect the exit status even after an app has outlived the request.
fn reap(mut child: Child) -> mpsc::Receiver<std::io::Result<ExitStatus>> {
    let pid = child.id();
    let (send, status) = mpsc::channel();
    let reaper = std::thread::Builder::new()
        .name(format!("cua-reap-{pid}"))
        .stack_size(64 * 1024)
        .spawn(move || {
            let _ = send.send(child.wait());
        });
    if let Err(e) = reaper {
        tracing::debug!(pid, "could not start reaper thread for launched app: {e}");
    }
    status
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

fn follow(
    mut child: Child,
    mut app: Launched,
    names: &[String],
    before: &HashSet<WindowId>,
    hint: Option<events::BackgroundLaunch>,
) -> Result<Launched, Refusal> {
    let launcher = child.id();
    let search = LaunchSearch {
        launcher,
        names,
        before,
    };
    let result = await_owner(&search, &mut child, &app, hint);
    if !matches!(child.try_wait(), Ok(Some(_))) {
        reap(child);
    }
    if let Some(owner) = result? {
        if owner.pid != launcher {
            app.notes.push(format!(
                "Its launcher (pid {launcher}) handed the request to this process."
            ));
        }
        app.pid = Some(owner.pid);
        app.running = Some(true);
        app.windows = owner.windows;
    }
    Ok(app)
}

fn await_owner(
    search: &LaunchSearch<'_>,
    child: &mut Child,
    app: &Launched,
    mut hint: Option<events::BackgroundLaunch>,
) -> Result<Option<LaunchOwner>, Refusal> {
    let starting = operation_deadline(STARTING_BUDGET);
    let handoff = operation_deadline(HANDOFF_BUDGET);
    let watch = (!wayland::is_wayland())
        .then(crate::x11::ClientListWatch::open)
        .flatten();
    loop {
        // A popup of a running app is new and carries the app's class, but
        // no launch opened it.
        let all = wayland::without_popups(wayland::list_windows_dispatch(None));
        let all: Vec<WindowRecord> = all.iter().map(Into::into).collect();
        if let Some(owner) = owner_of_launch(
            search,
            &all,
            |window| crate::x11::window_is_splash(window.0),
            |pid| descends_from(pid, search.launcher),
        ) {
            return Ok(Some(owner));
        }
        let status = child
            .try_wait()
            .map_err(|e| Refusal::uncertain(e.to_string()))?;
        let deadline = if status.is_some() { handoff } else { starting };
        if let Some(status) = status {
            hint.take();
            if app.bundle_id.is_some() {
                if !status.success() {
                    return Err(failed(format!("Could not open {} ({status})", app.name)));
                }
                // A successful URL handoff can just open a tab. If the app
                // already has a window, watch for focus now. Never claim
                // either that window or the exited launcher's PID.
                let existing = LaunchSearch {
                    before: &HashSet::new(),
                    ..*search
                };
                if Instant::now() >= handoff
                    || owner_of_launch(&existing, &all, |_| false, |_| false).is_some()
                {
                    return Ok(None);
                }
            } else if Instant::now() >= handoff {
                let detail = format!(
                    "{} (pid {}) exited, and no window of it came within {HANDOFF_BUDGET:?}",
                    app.name, search.launcher
                );
                return Err(Refusal::uncertain(detail).reason("launch_handoff_timeout"));
            }
        } else if Instant::now() >= starting {
            return Ok(Some(LaunchOwner {
                pid: search.launcher,
                windows: Vec::new(),
            }));
        }
        // A launcher that exits sends no X event.
        let tick =
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now()));
        match &watch {
            Some(watch) => watch.wait(tick),
            None => std::thread::sleep(tick),
        }
    }
}

/// Whether `pid` descends from `ancestor`, as `soffice.bin` does from the
/// `oosplash` launcher that stays alive while it draws the window.
fn descends_from(pid: u32, ancestor: u32) -> bool {
    let parent =
        |pid: &u32| Some(read_process_stat(*pid).ok()??.parent).filter(|parent| *parent > 0);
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
    crate::chromium::is_chromium_identity(program)
}

#[cfg(test)]
mod x11_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc_fs::is_process_live;

    /// The driver child sees only these XDG entries and launch helpers.
    pub(super) fn xdg_child(test: &str, root: &std::path::Path, exec: &str) -> Command {
        use std::{fs, os::unix::fs::PermissionsExt};
        let apps = root.join("applications");
        fs::create_dir(&apps).unwrap();
        for (id, name, command) in [
            ("web", "Bound Browser", "web %U"),
            ("other", "Other Browser", "other %U"),
            ("log", "Log Reader", exec),
        ] {
            let entry = format!(
                "[Desktop Entry]\nType=Application\nNoDisplay=true\nName={name}\nExec={command}\n"
            );
            fs::write(apps.join(format!("{id}.desktop")), entry).unwrap();
        }
        fs::write(root.join("archive access.log"), "request").unwrap();
        let script = |name: &str, body: &str| {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        script(
            "xdg-mime",
            r#"case "$1:$2:$3" in
            "query:filetype:$HOME/archive access.log") echo text/x-log ;;
            query:default:text/plain) echo log.desktop ;;
            query:default:x-scheme-handler/http|query:default:x-scheme-handler/https) echo other.desktop ;;
            *) exit 1 ;;
        esac"#,
        );
        script("xdg-open", r#"printf '%s\n' "$@" >> "$HOME/opened""#);
        script("web", r#"printf '%s\n' "$@" > "$HOME/web-opened""#);
        fs::write(
            root.join("mimeapps.list"),
            "[Default Applications]\nx-scheme-handler/https=web.desktop;\n",
        )
        .unwrap();
        let mut child = crate::test_env::child(test, root);
        for var in [
            "PATH",
            "XDG_CONFIG_HOME",
            "XDG_CONFIG_DIRS",
            "XDG_DATA_HOME",
            "XDG_DATA_DIRS",
        ] {
            child.env(var, root);
        }
        child
    }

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
        let child = spawn("/bin/sh -c exit", &[]).expect("/bin/sh should spawn");
        let pid = child.id();
        reap(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(read_process_stat(pid), Ok(Some(_))) {
            assert!(Instant::now() < deadline, "pid {pid} was never reaped");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn a_child_process_descends_from_this_one_and_not_the_reverse() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        assert!(descends_from(child.id(), std::process::id()));
        assert!(!descends_from(std::process::id(), child.id()));
        assert!(is_process_live(child.id()));
        assert!(!descends_from(u32::MAX - 1, std::process::id()));
        assert!(!is_process_live(u32::MAX - 1));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn a_command_that_does_not_exist_leaves_the_error_plain() {
        use cua_driver_core::wire::Operation;
        let result = crate::registry::State::new()
            .tool(Operation::Launch)
            .invoke(serde_json::json!({ "name": "cua-driver-nonexistent-binary-9950" }))
            .await;
        assert_eq!(result.is_error, Some(true));
        let said = result.structured_content.unwrap();
        assert_eq!(said["reason"], "launch_failed");
    }
}
