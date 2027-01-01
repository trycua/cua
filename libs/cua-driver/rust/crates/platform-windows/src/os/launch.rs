// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::blocking;
use crate::{
    launch_uwp::{self, AppsFolderLaunchTarget, AppsFolderLookupError},
    packaged_launch::{
        wait_for_packaged_launch, PackagedActivation, PackagedLaunchMatch, PackagedPollOutcome,
        PackagedReusePolicy, PACKAGED_WINDOW_POLL_INTERVAL, PACKAGED_WINDOW_WAIT_TIMEOUT,
    },
    standard_user_launch::{self, AppLaunchToken},
    win32::{self, WindowInfo},
};
use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking, DesktopMode, UndoWatch},
    os::{windows_target, Launch, Launched, Refusal, RefusalCode, WindowRecord},
    window_target::z_index_from_front_to_back,
    PreferredApp,
};
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HWND},
        System::Threading::{
            GetProcessId, OpenProcess, WaitForInputIdle, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        },
        UI::{
            Shell::{
                ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::{
                GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
                SetForegroundWindow, ShowWindow, SHOW_WINDOW_CMD, SW_SHOWMINNOACTIVE,
                SW_SHOWNOACTIVATE, SW_SHOWNORMAL,
            },
        },
    },
};

/// `ShellExecuteExW` returns once the process exists, so a healthy launch
/// takes well under a second. An unregistered protocol or an elevation prompt
/// can block it on a dialog of the session desktop that nobody here can see.
const SHELL_LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
/// The helper that launches for an elevated driver stops within that, so none
/// is left behind on a dialog.
const STANDARD_USER_LAUNCH_TIMEOUT: Duration = Duration::from_secs(12);
/// The least time between two scans of all windows, however many events come.
const MIN_REPOLL: Duration = Duration::from_millis(15);

type Found = (u32, Vec<WindowInfo>);

pub(crate) async fn launch(
    mut launch: Launch,
    browser: Option<PreferredApp>,
) -> Result<Launched, Refusal> {
    // Keep ShellExecute's protocol activation and standard-user token. An
    // association ID is neither an executable nor an extra activation.
    if browser.is_some() {
        launch.bundle_id = None;
    }
    let foreground = DesktopMode::foreground();
    let minimized = launch.start_minimized;
    // Every process from before the launch is not part of it.
    let before: HashSet<u32> = match minimized {
        true => (win32::list_processes().into_iter())
            .map(|p| p.pid)
            .collect(),
        false => HashSet::new(),
    };
    // Someone who only names a URL asked to see it in their browser.
    let prior = (!foreground && launch.names_app()).then(|| {
        let window = unsafe { GetForegroundWindow() }.0 as usize;
        (window, crate::focus::last_input(), UndoWatch::arm())
    });
    let target = resolve(&launch).await?;
    let app = match &target {
        Target::Packaged(aumid) => aumid.clone(),
        Target::Shell { named, .. } => named.clone().unwrap_or_else(|| launch.urls.join(", ")),
    };
    let show = match (minimized, foreground) {
        (true, _) => SW_SHOWMINNOACTIVE,
        (false, true) => SW_SHOWNORMAL,
        (false, false) => SW_SHOWNOACTIVATE,
    };

    let mut started = match target {
        Target::Packaged(aumid) => activate_packaged(&launch, aumid, show).await?,
        Target::Shell {
            file,
            arguments,
            missed,
            ..
        } => {
            // A broker activates packaged apps, so only here can Windows be
            // kept from activating the new process.
            let lock = minimized.then(crate::focus::hold_foreground).flatten();
            if minimized && lock.is_none() {
                let detail = "Windows refused the foreground lock that keeps the new process \
                              from activating; only a launch without start_minimized works";
                return Err(Refusal::new(RefusalCode::BackgroundUnavailable, detail)
                    .reason("foreground_lock_denied"));
            }
            let asked = Command {
                file,
                arguments,
                urls: launch.urls.clone(),
                browser: browser.as_ref().map(|app| app.identifier.clone()),
                show,
                minimized,
            };
            let (pid, explorer) = shell_launch(asked.clone(), missed).await?;
            if let Some((window, input, watch)) =
                prior.filter(|(window, ..)| *window != 0 && pid != 0)
            {
                tokio::spawn(give_foreground_back(window, pid, input, watch));
            }
            let program = asked.program();
            let found = await_shell_windows(pid, explorer, &program).await;
            let (owner, windows) = found.unwrap_or((pid, Vec::new()));
            Started {
                root: pid,
                program,
                pid: owner,
                app_pid: None,
                windows,
                reused: false,
                aumid: None,
                lock,
            }
        }
    };
    // A packaged app has no `nShow`, some apps ignore it, and a launcher stub
    // hands over to a process that never saw it.
    if minimized && !started.reused {
        minimize_family(&started, before).await;
    }
    started.lock = None;

    let Started {
        pid,
        app_pid,
        windows,
        aumid,
        ..
    } = started;
    // Pid 0 is a launch that named none.
    let running =
        !windows.is_empty() || app_pid.into_iter().chain([pid]).any(win32::process_exists);
    Ok(Launched {
        bundle_id: aumid.or_else(|| browser.as_ref().map(|app| app.identifier.clone())),
        name: browser.map_or(app, |app| app.name),
        pid: Some(pid),
        running: Some(running),
        windows: records(windows),
        app_pid,
        notes: Vec::new(),
    })
}

// ── What to launch ───────────────────────────────────────────────────────────

enum Target {
    /// An AUMID, for the activation manager.
    Packaged(String),
    Shell {
        /// The target as it was named, unless only URLs were.
        named: Option<String>,
        file: Option<String>,
        arguments: String,
        /// The name `shell:AppsFolder` does not know, if one was looked up.
        missed: Option<String>,
    },
}

/// The most explicit field wins. `launch_path` round-trips from `list_apps`
/// and a `path` names an executable, so neither is looked up; a `bundle_id`
/// with a `!` can only be an AUMID.
async fn resolve(launch: &Launch) -> Result<Target, Refusal> {
    let explicit = launch.launch_path.as_ref().or(launch.path.as_ref());
    let aumid = launch.aumid.clone().or_else(|| {
        launch
            .bundle_id
            .clone()
            .filter(|id| launch_uwp::is_aumid(id))
    });
    let (mut found, mut missed) = (None, None);
    if explicit.is_none() {
        if let Some(aumid) = aumid {
            return Ok(Target::Packaged(aumid));
        }
        if let Some(name) = &launch.name {
            match look_up(name).await? {
                Some(AppsFolderLaunchTarget::PackagedAumid(aumid)) => {
                    return Ok(Target::Packaged(aumid))
                }
                Some(AppsFolderLaunchTarget::ShellLaunchPath(path)) => found = Some(path),
                None => missed = Some(name.clone()),
            }
        }
    }
    let asked = explicit
        .or(launch.name.as_ref())
        .or(launch.bundle_id.as_ref());
    let arguments = arguments(launch);
    let named = found.or_else(|| asked.cloned());
    // Only a launch path can carry the arguments of a shortcut.
    let (file, arguments) = match &launch.launch_path {
        Some(path) => {
            let (file, own) = windows_target::split(path);
            let all = [own, arguments].map(|part| part.trim().to_owned());
            let all: Vec<_> = all.into_iter().filter(|part| !part.is_empty()).collect();
            (Some(file).filter(|file| !file.is_empty()), all.join(" "))
        }
        None => (named.clone(), arguments),
    };
    Ok(Target::Shell {
        named,
        file,
        arguments,
        missed,
    })
}

fn arguments(launch: &Launch) -> String {
    let mut arguments = launch.additional_arguments.clone();
    let program = launch.launch_path.as_ref().or(launch.path.as_ref());
    let program = program.or(launch.name.as_ref().filter(|_| launch.aumid.is_none()));
    if program.is_some_and(|program| windows_target::is_chromium(program)) {
        windows_target::keep_chromium_awake(&mut arguments);
    }
    crate::cmdline_quote::join_windows_args(&arguments)
}

async fn look_up(name: &str) -> Result<Option<AppsFolderLaunchTarget>, Refusal> {
    let found = launch_uwp::resolve_apps_folder_target_by_name_bounded(name.to_owned()).await;
    found.map_err(|error| {
        let why = match error {
            AppsFolderLookupError::Timeout => "Windows did not answer in time",
            AppsFolderLookupError::Busy => "an earlier lookup still blocks it",
            AppsFolderLookupError::Unavailable => "its worker failed",
        };
        let detail = format!(
            "{name:?} could not be looked up in shell:AppsFolder ({why}); a path or an aumid \
             needs no lookup"
        );
        Refusal::new(RefusalCode::FacilityUnavailable, detail).reason("app_lookup_unavailable")
    })
}

// ── Launching ────────────────────────────────────────────────────────────────

struct Started {
    /// The process Windows started, or 0 when it did not say.
    root: u32,
    /// The executable's file name, which its successors can share.
    program: String,
    /// The process whose windows these are.
    pid: u32,
    app_pid: Option<u32>,
    windows: Vec<WindowInfo>,
    /// It ran before, and its window is as the user left it.
    reused: bool,
    /// The AUMID it was activated by.
    aumid: Option<String>,
    /// Keeps every new process from activating.
    lock: Option<crate::focus::ForegroundHold>,
}

async fn activate_packaged(
    launch: &Launch,
    aumid: String,
    show: SHOW_WINDOW_CMD,
) -> Result<Started, Refusal> {
    let policy = PackagedReusePolicy {
        creates_new_instance: launch.creates_new_instance,
        has_additional_arguments: !launch.additional_arguments.is_empty(),
        has_urls: !launch.urls.is_empty(),
    };
    let (id, arguments) = (aumid.clone(), arguments(launch));
    // One that runs already is used again when nothing says otherwise:
    // Calculator would open a window per call (#9430).
    let activated = blocking(move || win32::launch_or_reuse_packaged_app(&id, &arguments, policy))
        .await?
        .map_err(|error| {
            Refusal::failed(format!("packaged app {aumid:?} did not activate: {error}"))
        })?;
    // Only a file name opens by URL, not an activated package.
    if !launch.urls.is_empty() {
        let urls = launch.urls.clone();
        let _ = spawn_blocking(move || {
            if let Ok(token) = standard_user_launch::app_launch_token() {
                open_in_default_apps(&token, &urls, show);
            }
        })
        .await;
    }
    let (root, matched, reused) = match activated {
        PackagedActivation::Reused(matched) => (matched.owner_pid, Some(matched), true),
        PackagedActivation::Activated {
            pid,
            pre_launch_hwnds,
        } => (
            pid,
            await_packaged_window(pid, &aumid, pre_launch_hwnds).await,
            false,
        ),
    };
    // Window tools need the frame's owner. A shared ApplicationFrameHost also
    // says which app it hosts.
    let (pid, app_pid, windows) = matched.map_or((root, None, Vec::new()), |matched| {
        (matched.owner_pid, matched.app_pid, matched.windows)
    });
    Ok(Started {
        root,
        program: String::new(),
        pid,
        app_pid,
        windows,
        reused,
        aumid: Some(aumid),
        lock: None,
    })
}

#[derive(Clone)]
struct Command {
    file: Option<String>,
    arguments: String,
    urls: Vec<String>,
    browser: Option<String>,
    show: SHOW_WINDOW_CMD,
    minimized: bool,
}

impl Command {
    /// What the shell opens: the app, or else the first URL.
    fn opened(&self) -> &str {
        let first = || self.urls.first().map(String::as_str);
        self.file.as_deref().or_else(first).unwrap_or("")
    }

    fn program(&self) -> String {
        let file = self.file.as_deref().unwrap_or("");
        file.rsplit(['\\', '/']).next().unwrap_or("").to_owned()
    }

    /// Blocking. The pid is 0 when the shell started no process of its own.
    fn run(&self) -> anyhow::Result<u32> {
        let token = standard_user_launch::app_launch_token().map_err(anyhow::Error::msg)?;
        if let Some(id) = &self.browser {
            anyhow::ensure!(
                super::defaults::handles_urls(id, &self.urls),
                "The URL association changed or points to a different application."
            );
        }
        let file = self.opened();
        let path = Path::new(file);
        let is_exe = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let pid = if self.minimized && self.file.is_some() && is_exe && path.is_file() {
            let line = format!(r#""{file}" {}"#, self.arguments);
            let wide = |text: &str| text.encode_utf16().collect::<Vec<_>>();
            standard_user_launch::create_process(
                &token,
                &wide(file),
                wide(line.trim_end()),
                self.show.0,
            )
            .map_err(anyhow::Error::msg)?
            .0
        } else {
            shell_execute(&token, file, &self.arguments, self.show)?
        };
        let opened = usize::from(self.file.is_none()).min(self.urls.len());
        open_in_default_apps(&token, &self.urls[opened..], self.show);
        Ok(pid)
    }
}

/// Start `command`, and say which Explorer windows were open before when it is
/// Explorer that will open one.
async fn shell_launch(
    command: Command,
    missed: Option<String>,
) -> Result<(u32, Option<HashSet<u64>>), Refusal> {
    let target = command.opened().to_owned();
    let launch = spawn_blocking(move || {
        let is_explorer = (command.file.as_deref()).is_some_and(windows_target::is_explorer);
        let explorer = is_explorer
            .then(win32::snapshot_visible_explorer_windows)
            .flatten();
        command.run().map(|pid| (pid, explorer))
    });
    // Nothing can cancel the call. It ends when someone closes the dialog.
    let done = tokio::time::timeout(SHELL_LAUNCH_TIMEOUT, launch)
        .await
        .map_err(|_| {
            let detail = format!(
                "opening {target:?} took over {} s; a shell dialog may be open, as when nothing \
                 is registered for it",
                SHELL_LAUNCH_TIMEOUT.as_secs()
            );
            Refusal::uncertain(detail).reason("launch_timeout")
        })?;
    done.map_err(Refusal::task)?.map_err(|error| match missed {
        Some(name) => {
            let detail = format!("no app or program is named {name:?}: {error}");
            Refusal::failed(detail).reason("app_not_installed")
        }
        None => Refusal::failed(format!("the launch failed: {error}")),
    })
}

fn open_in_default_apps(token: &AppLaunchToken, urls: &[String], show: SHOW_WINDOW_CMD) {
    for url in urls {
        let _ = shell_execute(token, url, "", show);
    }
}

/// Without a dialog when nothing is registered for `file`. An elevated driver
/// hands the launch to the standard user, so that the app gets no
/// administrator rights (#3607).
fn shell_execute(
    token: &AppLaunchToken,
    file: &str,
    arguments: &str,
    show: SHOW_WINDOW_CMD,
) -> anyhow::Result<u32> {
    if let AppLaunchToken::StandardUser(token) = token {
        let timeout = STANDARD_USER_LAUNCH_TIMEOUT;
        return standard_user_launch::shell_execute(token, file, arguments, show.0, timeout)
            .map_err(anyhow::Error::msg);
    }
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let (verb, file, parameters) = (wide("open"), wide(file), wide(arguments));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: match arguments {
            "" => PCWSTR::null(),
            _ => PCWSTR(parameters.as_ptr()),
        },
        nShow: show.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info)? };
    if info.hProcess.is_invalid() {
        return Ok(0);
    }
    let pid = unsafe { GetProcessId(info.hProcess) };
    let _ = unsafe { CloseHandle(info.hProcess) };
    Ok(pid)
}

/// Undo the activation of a new app, for as long as the user has not touched
/// anything. Never delays the answer.
async fn give_foreground_back(window: usize, pid: u32, input: Option<u32>, watch: UndoWatch) {
    if !watch.is_armed() || input.is_none() {
        return;
    }
    // This can block for a slow launcher.
    let _ = tokio::task::spawn_blocking(move || unsafe {
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        if let Ok(handle) = OpenProcess(access, false, pid) {
            let _ = WaitForInputIdle(handle, 1000);
            let _ = CloseHandle(handle);
        }
    })
    .await;
    let taken = || unsafe {
        let current = GetForegroundWindow();
        let mut owner = 0;
        GetWindowThreadProcessId(current, Some(&mut owner));
        current.0 as usize != window && owner == pid
    };
    let give_back = || unsafe {
        let prior = HWND(window as *mut _);
        if IsWindow(Some(prior)).as_bool() {
            let _ = SetForegroundWindow(prior);
        }
        true
    };
    watch
        .watch_launch(
            Duration::ZERO,
            Duration::from_millis(100),
            Duration::from_secs(3),
            taken,
            || crate::focus::last_input() != input,
            give_back,
        )
        .await;
}

// ── Its windows ──────────────────────────────────────────────────────────────

fn records(windows: Vec<WindowInfo>) -> Vec<WindowRecord> {
    let total = windows.len();
    let ranked = windows.into_iter().enumerate().map(|(slot, window)| {
        let app = win32::apps::process_name_and_path(window.pid)
            .map_or_else(String::new, |(name, _)| name);
        WindowRecord {
            z_index: Some(z_index_from_front_to_back(total, slot)),
            ..super::windows::record(window, app)
        }
    });
    ranked.collect()
}

/// The windows of the first of `pids` that has any.
fn windows_of_any(pids: &[u32]) -> Option<Found> {
    pids.iter().filter(|pid| **pid != 0).find_map(|&pid| {
        let windows = win32::list_windows(Some(pid));
        (!windows.is_empty()).then_some((pid, windows))
    })
}

/// Read a launch's windows until there are some or `budget` runs out. A window
/// change on the desktop wakes the next read.
async fn await_windows(
    budget: Duration,
    read: impl Fn() -> Option<Found> + Send + Sync + 'static,
) -> Option<Found> {
    let (until, read) = (Instant::now() + budget, Arc::new(read));
    loop {
        let before = desktop().snapshot();
        let read = Arc::clone(&read);
        let found = spawn_blocking(move || read()).await.ok().flatten();
        let left = until.saturating_duration_since(Instant::now());
        if found.is_some() || left.is_zero() {
            return found;
        }
        let tick = left.min(PACKAGED_WINDOW_POLL_INTERVAL);
        desktop()
            .windows_changed_since(before, tick, MIN_REPOLL)
            .await;
    }
}

/// One wait over the hosting frame, windows of its own, descendants and
/// processes with the same AUMID.
async fn await_packaged_window(
    pid: u32,
    aumid: &str,
    before: HashSet<u64>,
) -> Option<PackagedLaunchMatch<WindowInfo>> {
    let started = Instant::now();
    let search: Arc<(String, HashSet<u64>)> = Arc::new((aumid.to_owned(), before));
    // What the desktop was when the last probe began.
    let seen = Mutex::new(desktop().snapshot());
    let probe = || -> _ {
        *seen.lock().unwrap_or_else(|e| e.into_inner()) = desktop().snapshot();
        let search = Arc::clone(&search);
        async move {
            spawn_blocking(move || win32::probe_packaged_launch_windows(pid, &search.0, &search.1))
                .await
                .unwrap_or(PackagedPollOutcome::Pending { fallback: None })
        }
    };
    let wait = |limit| -> _ {
        let before = *seen.lock().unwrap_or_else(|e| e.into_inner());
        desktop().windows_changed_since(before, limit, MIN_REPOLL)
    };
    wait_for_packaged_launch(
        PACKAGED_WINDOW_WAIT_TIMEOUT,
        PACKAGED_WINDOW_POLL_INTERVAL,
        || started.elapsed(),
        probe,
        wait,
    )
    .await
}

/// The windows of `pid`, or of the process it handed over to: a stub that
/// starts the real program and exits never gets one (#1615).
async fn await_shell_windows(
    pid: u32,
    explorer: Option<HashSet<u64>>,
    program: &str,
) -> Option<Found> {
    let ms = Duration::from_millis;
    let budget = match (&explorer, pid) {
        (Some(_), _) => ms(1800),
        (None, 0) => return None,
        (None, _) => ms(800),
    };
    let own = await_windows(budget, move || {
        windows_of_any(&[pid]).or_else(|| win32::find_new_explorer_windows(explorer.as_ref()?))
    })
    .await;
    if own.is_some() || pid == 0 {
        return own;
    }
    // These take ten seconds and more on their first start: a font cache,
    // plug-ins, OpenGL.
    let slow = ["gimp", "blender", "inkscape", "krita", "freecad"]
        .iter()
        .any(|name| program.to_ascii_lowercase().starts_with(name));
    let mut until = None;
    loop {
        // A slow stub may not have started its child yet.
        let program = program.to_owned();
        let related = spawn_blocking(move || win32::related_processes(pid, &program)).await;
        let mut related = related.unwrap_or_default();
        related.retain(|candidate| *candidate != pid);
        related.reverse();
        let budget = match slow {
            true => ms(12_000),
            false => ms(600) * related.len() as u32,
        };
        let until = *until.get_or_insert_with(|| Instant::now() + budget);
        let left = until.saturating_duration_since(Instant::now());
        let step = if slow { left.min(ms(500)) } else { left };
        let found = await_windows(step, move || windows_of_any(&related)).await;
        if found.is_some() || Instant::now() >= until {
            return found;
        }
    }
}

/// Minimize the windows of a launch, and those its processes still open, until
/// they stay minimized. Only processes that are new and of the app's family
/// count: the user can open something of their own meanwhile.
async fn minimize_family(started: &Started, before: HashSet<u32>) {
    let minimize = |windows: Vec<u64>| {
        // Unlike `SW_MINIMIZE`, this does not activate the next window.
        let hide = move || {
            let mut hidden = 0;
            for window in windows {
                let window = HWND(window as *mut _);
                if !unsafe { IsIconic(window) }.as_bool() {
                    let _ = unsafe { ShowWindow(window, SW_SHOWMINNOACTIVE) };
                    hidden += 1;
                }
            }
            hidden
        };
        async move { spawn_blocking(hide).await.unwrap_or(0) }
    };
    let mut known: HashSet<u64> = started.windows.iter().map(|w| w.hwnd).collect();
    minimize(known.iter().copied().collect()).await;
    let (root, before) = (started.root, Arc::new(before));
    if root == 0 {
        return;
    }
    let mut quiet = 0;
    for _ in 0..25 {
        let (before, program) = (Arc::clone(&before), started.program.clone());
        // Stubs can start further processes at any time.
        let family = spawn_blocking(move || {
            let mut related = win32::related_processes(root, &program);
            related.push(root);
            let related: HashSet<u32> = related.into_iter().collect();
            let live = win32::list_processes().into_iter().map(|p| p.pid);
            live.filter(|pid| !before.contains(pid) && related.contains(pid))
                .flat_map(|pid| win32::list_windows(Some(pid)))
                .map(|window| window.hwnd)
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let new = family
            .iter()
            .filter(|window| known.insert(**window))
            .count();
        if new + minimize(family).await > 0 {
            quiet = 0;
        } else {
            quiet += 1;
            if !known.is_empty() && quiet >= 3 {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
