// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{protocol::ToolResult, window_target::z_index_from_front_to_back};
use serde_json::json;

use super::impl_::{is_chromium_browser_target, split_launchable_target};

/// Index of the first URL not already consumed as the primary shell target.
/// An explicit app target consumes no URL; a URLs-only launch consumes index 0.
fn first_unopened_shell_url_index(has_app_target: bool) -> usize {
    usize::from(!has_app_target)
}

/// Anti-throttling flags injected on hidden Chromium launches (#1620).
///
/// `launch_app` uses `SW_SHOWNOACTIVATE` so the launched window is
/// non-foreground from birth. Chromium's `CalculateNativeWinOcclusion`
/// feature treats that as occluded and suspends the renderer process for
/// the tab's entire lifetime — UIA tree exposes only browser chrome, no
/// page DOM, and `PrintWindow` returns a blank body.
///
/// `CalculateNativeWinOcclusion` is the root cause; the two
/// `--disable-backgrounding-*` flags backstop the same effect through the
/// process-priority and renderer-throttling layers (Chromium suspends
/// renderers on multiple signals).
const CHROMIUM_ANTI_THROTTLING_FLAGS: &[&str] = &[
    "--disable-features=CalculateNativeWinOcclusion",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
];

/// Prepend the Chromium anti-throttling flags to `extra_args` unless the
/// caller already has each one. Merges into an existing `--disable-features=`
/// list rather than appending a second `--disable-features=` entry (Chromium
/// has subtle merging rules across duplicate flags).
fn inject_chromium_anti_throttling_flags(extra_args: &mut Vec<String>) {
    const OCCLUSION_FEATURE: &str = "CalculateNativeWinOcclusion";

    // Merge `CalculateNativeWinOcclusion` into any existing
    // `--disable-features=` entry, or insert a fresh one at the front.
    let has_occlusion = extra_args.iter().any(|a| {
        a.strip_prefix("--disable-features=")
            .map(|v| v.split(',').any(|f| f.trim() == OCCLUSION_FEATURE))
            .unwrap_or(false)
    });
    if !has_occlusion {
        if let Some(idx) = extra_args
            .iter()
            .position(|a| a.starts_with("--disable-features="))
        {
            extra_args[idx] = format!("{},{OCCLUSION_FEATURE}", extra_args[idx]);
        } else {
            extra_args.insert(0, format!("--disable-features={OCCLUSION_FEATURE}"));
        }
    }

    // Boolean toggles — insert at front only when not already present.
    for flag in &[
        "--disable-backgrounding-occluded-windows",
        "--disable-renderer-backgrounding",
    ] {
        if !extra_args.iter().any(|a| a == flag) {
            extra_args.insert(0, (*flag).to_string());
        }
    }
    let _ = CHROMIUM_ANTI_THROTTLING_FLAGS; // referenced for docs alignment
}

// ── launch_app ───────────────────────────────────────────────────────────────

/// Shape of the resolved launch-target params, used to decide whether the
/// best-effort foreground-restore guard should fire.
///
/// The decision is intentionally a pure function of the params (not of any
/// HWND state) so it can be unit-tested. See
/// [`should_restore_foreground_after_launch`].
#[derive(Clone, Copy, Debug)]
struct LaunchTargetShape {
    has_aumid: bool,
    has_bundle_id: bool,
    has_name: bool,
    has_path: bool,
    has_launch_path: bool,
    has_urls: bool,
}

/// True iff the launch is "open an app in the background" (so we want to
/// restore the user's foreground after the spawn activates the new window)
/// rather than "open a URL in the default browser" (where the user
/// explicitly asked for that page to come up).
///
/// Rule, matching the audit spec:
/// - URLs-only call (no app-identifying field set) → SKIP restore. The
///   user asked for `https://…` to be openable in their default browser;
///   a browser instance freshly launched for that URL is the legitimate
///   foreground.
/// - Any app-identifying field present (`aumid` / `bundle_id` / `name` /
///   `path` / `launch_path`) → RESTORE. The intent is hidden-launch +
///   background drive; the no-foreground contract applies.
fn should_restore_foreground_after_launch(shape: LaunchTargetShape) -> bool {
    let has_app_identifier = shape.has_aumid
        || shape.has_bundle_id
        || shape.has_name
        || shape.has_path
        || shape.has_launch_path;
    // URLs-only carve-out: when the caller passed urls AND no
    // app-identifying field, skip the restore.
    if shape.has_urls && !has_app_identifier {
        return false;
    }
    has_app_identifier
}

/// Bound on one standard-user shell launch helper. It stays inside the 15 s
/// launch deadline so a helper stuck on a shell dialog is terminated rather
/// than left behind.
const STANDARD_USER_SHELL_LAUNCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

type ShellLaunch = (u32, Option<std::collections::HashSet<u64>>);

/// Minimum delay before re-polling after a `DesktopState` wake so rapid bursts
/// of events (such as `EVENT_OBJECT_DESTROY`) cannot trigger zero-sleep
/// back-to-back desktop and process scans inside the packaged launch wait.
const PACKAGED_WINDOW_MIN_REPOLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(15);

/// Sleep up to `limit`, waking sooner if the desktop watcher reports a window
/// list or focus change after `before`, while enforcing a 15 ms minimum re-poll
/// floor capped at `limit`. Falls back to a bounded sleep when the WinEvent
/// watcher has not been started yet.
async fn wait_for_packaged_window_signal(
    before: cua_driver_core::desktop_state::DesktopSnapshot,
    limit: std::time::Duration,
) {
    let desktop = cua_driver_core::desktop_state::desktop();
    if !before.connected {
        tokio::time::sleep(limit).await;
        return;
    }
    let now = std::time::Instant::now();
    let deadline = now + limit;
    let floor = now + limit.min(PACKAGED_WINDOW_MIN_REPOLL_INTERVAL);
    let mut seen = before;
    loop {
        if seen.windows_epoch != before.windows_epoch || seen.focus_epoch != before.focus_epoch {
            let pad = floor.saturating_duration_since(std::time::Instant::now());
            if !pad.is_zero() {
                tokio::time::sleep(pad).await;
            }
            return;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        desktop.changed_since(seen, remaining).await;
        seen = desktop.snapshot();
    }
}

fn is_explorer_launch_target(target: &str) -> bool {
    let trimmed = target.trim().trim_matches('"');
    if trimmed
        .replace('/', "\\")
        .to_ascii_lowercase()
        .starts_with(r"shell:appsfolder\microsoft.windows.explorer")
    {
        return true;
    }
    let file = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    file.eq_ignore_ascii_case("explorer") || file.eq_ignore_ascii_case("explorer.exe")
}

fn windows_to_json(wins: &[crate::win32::WindowInfo]) -> Vec<serde_json::Value> {
    let window_count = wins.len();
    wins.iter()
        .enumerate()
        .map(|(position, w)| {
            json!({
                "window_id": w.hwnd,
                "title": w.title,
                "bounds": { "x": w.x, "y": w.y, "width": w.width, "height": w.height },
                "layer": 0,
                "z_index": z_index_from_front_to_back(window_count, position),
                "is_on_screen": w.is_on_screen,
            })
        })
        .collect()
}

async fn restore_after_launch(
    window: usize,
    pid: u32,
    input: Option<u32>,
    watch: cua_driver_core::desktop_state::UndoWatch,
) {
    use std::time::Duration;
    use windows::Win32::{
        Foundation::{CloseHandle, HWND},
        System::Threading::{
            OpenProcess, WaitForInputIdle, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        },
        UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SetForegroundWindow,
        },
    };
    if !watch.is_armed() || input.is_none() {
        return;
    }
    // WaitForInputIdle may block for a slow launcher. Keep it off the
    // runtime and never delay the tool reply.
    let _ = tokio::task::spawn_blocking(move || unsafe {
        if let Ok(handle) = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) {
            let _ = WaitForInputIdle(handle, 1000);
            let _ = CloseHandle(handle);
        }
    })
    .await;
    watch
        .watch_launch(
            Duration::ZERO,
            Duration::from_millis(100),
            Duration::from_secs(3),
            || unsafe {
                let current = GetForegroundWindow();
                let mut owner = 0;
                GetWindowThreadProcessId(current, Some(&mut owner));
                current.0 as usize != window && owner == pid
            },
            || crate::focus::last_input() != input,
            || unsafe {
                let prior = HWND(window as *mut _);
                if IsWindow(Some(prior)).as_bool() {
                    let _ = SetForegroundWindow(prior);
                }
                true
            },
        )
        .await;
}

pub(super) async fn launch(launch: cua_driver_core::os_backend::Launch) -> ToolResult {
    let cua_driver_core::os_backend::Launch {
        launch_path: launch_path_opt,
        path: path_opt,
        name: name_opt,
        bundle_id: bundle_id_opt,
        aumid: aumid_opt,
        urls,
        additional_arguments: mut extra_args,
        start_minimized,
        creates_new_instance,
        ..
    } = launch;
    // `nShow` for the ShellExecuteEx-based launches. SW_SHOWNOACTIVATE
    // keeps the new window from grabbing focus but still renders it on
    // top of the previous frontmost window. SW_SHOWMINNOACTIVE both
    // skips activation AND drops the window to the taskbar, which is
    // what an agent doing background work wants — the user's terminal
    // stays visually on top. UIA / PostMessage / set_value all keep
    // working against a minimized window; only screenshot and
    // delivery_mode:"foreground" pay a cost.
    let direct = cua_driver_core::desktop_state::DesktopMode::foreground();
    let n_show: i32 = if direct && !start_minimized {
        windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL.0
    } else if start_minimized {
        windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE.0
    } else {
        windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE.0
    };
    // Snapshot the set of currently-running pids BEFORE we launch. The
    // detached start_minimized polling task uses this to detect "any
    // process that came into existence as a result of our launch", so
    // it can minimize their windows too — covers the launcher-stub
    // case (LibreOffice swriter.exe → soffice.bin, GIMP gimp-3.exe →
    // gimp-3.2.exe, etc.) where the launched pid exits and a child
    // process with a different name owns the actual window. Captured
    // here (before the launch) so the new soffice.bin pid won't be
    // in the snapshot.
    let pre_launch_pids: std::sync::Arc<std::collections::HashSet<u32>> = if start_minimized {
        let pids: std::collections::HashSet<u32> = crate::win32::list_processes()
            .into_iter()
            .map(|p| p.pid)
            .collect();
        std::sync::Arc::new(pids)
    } else {
        std::sync::Arc::new(std::collections::HashSet::new())
    };

    let launch_shape = LaunchTargetShape {
        has_aumid: aumid_opt.is_some(),
        has_bundle_id: bundle_id_opt.is_some(),
        has_name: name_opt.is_some(),
        has_path: path_opt.is_some(),
        has_launch_path: launch_path_opt.is_some(),
        has_urls: !urls.is_empty(),
    };
    let prior = (!direct && should_restore_foreground_after_launch(launch_shape)).then(|| {
        let hwnd =
            unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as usize;
        (
            hwnd,
            crate::focus::last_input(),
            cua_driver_core::desktop_state::UndoWatch::arm(),
        )
    });
    // Record whether the caller supplied explicit arguments before Chromium
    // anti-throttling flag injection so default packaged-app reuse reflects
    // the caller's request rather than injected desktop flags.
    let has_additional_arguments = !extra_args.is_empty();
    // Resolve target — launch_path > path > aumid > name > bundle_id
    // (alias of name on Windows). launch_path is highest precedence for
    // round-trip with list_apps; the value is handed to ShellExecuteEx
    // unchanged (UWP routing below is bypassed when launch_path is set).
    let target = launch_path_opt
        .clone()
        .or(path_opt.clone())
        .or(aumid_opt.clone())
        .or(name_opt.clone())
        .or(bundle_id_opt.clone());

    // #1620: auto-inject Chromium anti-throttling flags when the resolved
    // target names a Chromium-based browser (Edge / Chrome / Brave /
    // Vivaldi / Opera / Chromium / Arc / Thorium / Iridium / Yandex).
    // launch_app hides the window via SW_SHOWNOACTIVATE; Chromium's
    // occlusion logic suspends the renderer in that case, leaving the
    // UIA tree empty and PrintWindow capturing a blank body. The three
    // flags below defeat that for the lifetime of the launched process
    // without affecting normal interactive use.
    //
    // Skipped when `aumid` or `bundle_id` route through the UWP path
    // (packaged Edge is the exception; the desktop Edge channel is what
    // ships now and that goes through the ShellExecuteEx path below).
    if launch_path_opt.is_some() || path_opt.is_some() || name_opt.is_some() {
        if let Some(t) = target.as_deref() {
            if is_chromium_browser_target(t) {
                inject_chromium_anti_throttling_flags(&mut extra_args);
            }
        }
    }

    if target.is_none() && urls.is_empty() {
        // Error message lists every field the resolver actually accepts.
        // The Swift-original "bundle_id or name" message predated the Windows
        // additions (aumid, path, launch_path, urls) and made #1635 look like
        // an aumid-specific bug. The actual cause of #1635 was the upstream
        // PS argv quote-stripping bug fixed in #1637; this message just stops
        // misleading anyone who hits the error for unrelated reasons.
        return ToolResult::error(
                "Provide one of: bundle_id, name, aumid, path, launch_path, or urls to identify the app to launch.",
            );
    }

    // ── Packaged-app (UWP / MSIX) routing decision ──────────────────────
    //
    // Routing precedence — most explicit signal wins:
    //   1. `launch_path` set: skip UWP routing entirely — round-trip
    //      semantics demand the value be handed to ShellExecuteEx
    //      unchanged. Callers wanting precise UWP pid capture should
    //      pass `aumid` instead.
    //   2. `aumid` parameter (any value): packaged path, AUMID = value.
    //   3. `bundle_id` containing `!`: packaged path, AUMID = value
    //      (Win32 PATH lookups never produce a `!` in the executable
    //      name, so this is a safe marker of caller intent).
    //   4. `name` with no `path`: try `shell:AppsFolder` lookup. A
    //      packaged hit uses the resolved AUMID; a desktop registration
    //      uses `shell:AppsFolder\<AppUserModelID>` via ShellExecuteExW.
    //      On miss, fall through to the existing Win32 path.
    //   5. Anything else: existing ShellExecuteExW path.
    //
    // `path` is intentionally excluded from packaged routing — when
    // the caller has a concrete executable in mind they want
    // CreateProcess semantics, not Start Menu activation.
    let mut name_lookup_missed = false;
    let mut shell_target_from_name: Option<String> = None;
    let aumid_for_uwp: Option<String> = if launch_path_opt.is_some() || path_opt.is_some() {
        None
    } else if let Some(a) = aumid_opt.clone() {
        Some(a)
    } else if let Some(b) = bundle_id_opt
        .clone()
        .filter(|s| crate::launch_uwp::is_aumid(s))
    {
        Some(b)
    } else if let Some(n) = name_opt.clone() {
        // The cold AppsFolder COM walk can stop making progress when its
        // interactive shell broker is unhealthy. Bound it before the
        // separate ShellExecuteEx deadline below; the resolver keeps a
        // timed-out worker single-flight until COM really returns.
        match crate::launch_uwp::resolve_apps_folder_target_by_name_bounded(n.clone()).await {
                Ok(Some(crate::launch_uwp::AppsFolderLaunchTarget::PackagedAumid(aumid))) => {
                    Some(aumid)
                }
                Ok(Some(crate::launch_uwp::AppsFolderLaunchTarget::ShellLaunchPath(
                    launch_path,
                ))) => {
                    shell_target_from_name = Some(launch_path);
                    None
                }
                Ok(None) => {
                    name_lookup_missed = true;
                    None
                }
                Err(crate::launch_uwp::AppsFolderLookupError::Timeout) => {
                    return ToolResult::error(format!(
                        "App name lookup for {n:?} is temporarily unavailable: Windows did not respond to the shell:AppsFolder query within 4s. No app was launched; retry after the shell recovers, or pass an explicit path or aumid."
                    ))
                }
                Err(crate::launch_uwp::AppsFolderLookupError::Busy) => {
                    return ToolResult::error(format!(
                        "App name lookup for {n:?} is temporarily unavailable because a prior Windows shell lookup is still running or cooling down. No app was launched; retry later, or pass an explicit path or aumid."
                    ))
                }
                Err(crate::launch_uwp::AppsFolderLookupError::Unavailable) => {
                    return ToolResult::error(format!(
                        "App name lookup for {n:?} is unavailable because the Windows shell lookup worker failed. No app was launched; pass an explicit path or aumid."
                    ))
                }
            }
    } else {
        None
    };
    let resolved_target = shell_target_from_name.or(target);

    // Single launch path. `display` is the human-readable identifier
    // we report in the success header; for the packaged path it's
    // the AUMID, which is more informative than the display name.
    let display = aumid_for_uwp
        .clone()
        .or_else(|| resolved_target.clone())
        .unwrap_or_else(|| urls.join(", "));

    // When the resolved target came from `launch_path` it may carry
    // shortcut arguments (e.g. `"C:\Path\chrome.exe" --profile-directory="Profile 2"`).
    // Split it into a file token + arguments tail so ShellExecuteEx
    // sees them separately — passing the whole string as lpFile would
    // fail because the shell only resolves a single filesystem path
    // there. No-op for AUMID tokens / plain paths without args / UWP
    // `shell:appsFolder\..!..` tokens.
    let (target_file_opt, extra_joined) = {
        let base_extra = crate::cmdline_quote::join_windows_args(&extra_args);
        if launch_path_opt.is_some() {
            if let Some(t) = resolved_target.as_deref() {
                let (file, args_tail) = split_launchable_target(t);
                let combined = if args_tail.is_empty() {
                    base_extra
                } else if base_extra.is_empty() {
                    args_tail
                } else {
                    format!("{args_tail} {base_extra}")
                };
                let file_opt = if file.is_empty() { None } else { Some(file) };
                (file_opt, combined)
            } else {
                (None, base_extra)
            }
        } else {
            (resolved_target.clone(), base_extra)
        }
    };

    // Strict no-activation is available only for the desktop launch path.
    // UWP activation is broker-controlled and retains its existing
    // restore-after-activation behavior.
    let mut foreground_lock = if start_minimized && aumid_for_uwp.is_none() {
        Some(crate::input::ForegroundLockGuard::acquire())
    } else {
        None
    };
    if foreground_lock
        .as_ref()
        .is_some_and(|guard| !guard.acquired())
    {
        return ToolResult::error(
            "Background minimized launch is unavailable because Windows did not grant the \
                 foreground lock required to prevent the new process from activating. No process \
                 was started. Launch without start_minimized only when a foreground change is \
                 acceptable.",
        )
        .with_structured(json!({
            "code": "background_unavailable",
            "delivery_mode": "background",
            "event_kind": "app_launch",
        }));
    }

    // Branch: AUMID reuse-or-activation if we resolved one; else legacy
    // ShellExecuteExW. Both branches still need to handle `urls`
    // (additional URLs always go through ShellExecuteExW since the
    // Start Menu doesn't activate by URL).
    let mut reused_packaged = None;
    let (pid, pre_launch_explorer_hwnds, pre_launch_packaged_hwnds) = if let Some(aumid) =
        aumid_for_uwp.clone()
    {
        let reuse_policy = crate::packaged_launch::PackagedReusePolicy {
            creates_new_instance,
            has_additional_arguments,
            has_urls: !urls.is_empty(),
        };
        let aumid_clone = aumid.clone();
        let args_clone = extra_joined.clone();
        let activation = cua_driver_core::desktop_state::spawn_blocking(move || {
            // Reuse an already-running, OS-attested same-AUMID instance
            // when allowed by `reuse_policy` so multi-instance packaged
            // apps (such as Calculator) do not spawn a new process and
            // window on every call (#9430). Otherwise capture pre-launch
            // HWNDs from the same snapshot before activating.
            crate::win32::launch_or_reuse_packaged_app(&aumid_clone, &args_clone, reuse_policy)
        })
        .await;
        match activation {
            Ok(Ok(crate::packaged_launch::PackagedActivation::Reused(matched))) => {
                let owner_pid = matched.owner_pid;
                reused_packaged = Some(matched);
                (
                    owner_pid,
                    None,
                    std::sync::Arc::new(std::collections::HashSet::new()),
                )
            }
            Ok(Ok(crate::packaged_launch::PackagedActivation::Activated {
                pid,
                pre_launch_hwnds,
            })) => (pid, None, std::sync::Arc::new(pre_launch_hwnds)),
            Ok(Err(e)) => {
                return ToolResult::error(format!("Failed to activate packaged app {aumid:?}: {e}"))
            }
            Err(e) => return ToolResult::error(format!("Task error: {e}")),
        }
    } else {
        // Legacy ShellExecuteExW path for plain Win32 apps and for
        // callers passing an explicit `path` / `launch_path`. An elevated
        // Driver runs these launches with its standard-user token so the
        // app does not inherit administrator rights (#3607).
        let launch_token = match crate::standard_user_launch::app_launch_token() {
            Ok(token) => token,
            Err(message) => return ToolResult::error(message),
        };
        let urls_clone = urls.clone();
        let target_for_shell = target_file_opt.clone();
        let explorer_target = target_for_shell
            .as_deref()
            .is_some_and(is_explorer_launch_target);
        let extra_for_shell = extra_joined.clone();
        let n_show_for_shell = n_show;
        let direct_minimized_exe = start_minimized
            && target_for_shell.as_deref().is_some_and(|target| {
                std::path::Path::new(target).is_file()
                    && std::path::Path::new(target)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            });
        // Bound the shell launch with a timeout. An unregistered protocol
        // or file association makes `ShellExecuteExW` block on a modal shell
        // dialog ("you'll need a new app to open this …") on the *session*
        // desktop — which a Session-0/headless daemon can neither see nor
        // dismiss — wedging the launch (and that request) indefinitely.
        // `SEE_MASK_FLAG_NO_UI` (below) suppresses the no-association error
        // UI so that case fails fast with an error code; the timeout is the
        // backstop for any *other* blocking broker dialog (SmartScreen, an
        // elevation/consent surface) so a bad target can't hang the daemon.
        let launch = cua_driver_core::desktop_state::spawn_blocking(
            move || -> anyhow::Result<ShellLaunch> {
                let pre_launch_explorer_hwnds = explorer_target
                    .then(crate::win32::snapshot_visible_explorer_windows)
                    .flatten();
                use windows::core::{PCWSTR, PWSTR};
                use windows::Win32::Foundation::CloseHandle;
                use windows::Win32::System::Threading::{
                    CreateProcessW, GetProcessId, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
                    STARTF_USESHOWWINDOW, STARTUPINFOW,
                };
                use windows::Win32::UI::Shell::{
                    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS,
                    SHELLEXECUTEINFOW,
                };

                fn to_wide(s: &str) -> Vec<u16> {
                    s.encode_utf16().chain(std::iter::once(0)).collect()
                }
                let op_w = to_wide("open");
                let file_w = to_wide(if let Some(t) = target_for_shell.as_deref() {
                    t
                } else {
                    urls_clone.first().map(|s| s.as_str()).unwrap_or("")
                });
                let args_w = to_wide(&extra_for_shell);

                use crate::standard_user_launch::AppLaunchToken;
                let pid = if direct_minimized_exe {
                    let target = target_for_shell
                        .as_deref()
                        .expect("checked executable path");
                    let command_line_text = if extra_for_shell.is_empty() {
                        format!(r#""{target}""#)
                    } else {
                        format!(r#""{target}" {extra_for_shell}"#)
                    };
                    if let AppLaunchToken::StandardUser(token) = &launch_token {
                        crate::standard_user_launch::create_process(
                            token,
                            target,
                            &command_line_text,
                            n_show_for_shell,
                        )
                        .map_err(anyhow::Error::msg)?
                    } else {
                        let mut command_line = to_wide(&command_line_text);
                        let startup = STARTUPINFOW {
                            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                            dwFlags: STARTF_USESHOWWINDOW,
                            wShowWindow: n_show_for_shell as u16,
                            ..Default::default()
                        };
                        let mut process = PROCESS_INFORMATION::default();
                        unsafe {
                            CreateProcessW(
                                PCWSTR(file_w.as_ptr()),
                                Some(PWSTR(command_line.as_mut_ptr())),
                                None,
                                None,
                                false,
                                PROCESS_CREATION_FLAGS(0),
                                None,
                                PCWSTR::null(),
                                &startup,
                                &mut process,
                            )?;
                            let _ = CloseHandle(process.hThread);
                            let _ = CloseHandle(process.hProcess);
                        }
                        process.dwProcessId
                    }
                } else if let AppLaunchToken::StandardUser(token) = &launch_token {
                    let file = target_for_shell
                        .as_deref()
                        .or_else(|| urls_clone.first().map(String::as_str))
                        .unwrap_or("");
                    crate::standard_user_launch::shell_execute(
                        token,
                        file,
                        &extra_for_shell,
                        n_show_for_shell,
                        STANDARD_USER_SHELL_LAUNCH_TIMEOUT,
                    )
                    .map_err(anyhow::Error::msg)?
                } else {
                    let mut info = SHELLEXECUTEINFOW {
                        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
                        lpVerb: PCWSTR(op_w.as_ptr()),
                        lpFile: PCWSTR(file_w.as_ptr()),
                        lpParameters: if extra_for_shell.is_empty() {
                            PCWSTR::null()
                        } else {
                            PCWSTR(args_w.as_ptr())
                        },
                        nShow: n_show_for_shell,
                        ..Default::default()
                    };
                    unsafe {
                        ShellExecuteExW(&mut info)?;
                    }
                    if !info.hProcess.is_invalid() {
                        let p = unsafe { GetProcessId(info.hProcess) };
                        unsafe {
                            let _ = CloseHandle(info.hProcess);
                        }
                        p
                    } else {
                        0
                    }
                };

                // Open any additional URLs in the default browser (no focus
                // steal, no pid capture for these — Swift's NSWorkspace flow
                // behaves the same way for secondary URLs).
                // When an app target was launched above, none of the URLs has
                // been consumed yet. URLs-only launches use the first URL as
                // `lpFile`, so only their remaining URLs belong here.
                let first_unopened_url = first_unopened_shell_url_index(target_for_shell.is_some());
                for url in &urls_clone[first_unopened_url.min(urls_clone.len())..] {
                    if let AppLaunchToken::StandardUser(token) = &launch_token {
                        let _ = crate::standard_user_launch::shell_execute(
                            token,
                            url,
                            "",
                            n_show_for_shell,
                            STANDARD_USER_SHELL_LAUNCH_TIMEOUT,
                        );
                        continue;
                    }
                    let file = to_wide(url);
                    let mut url_info = SHELLEXECUTEINFOW {
                        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                        fMask: SEE_MASK_FLAG_NO_UI,
                        lpVerb: PCWSTR(op_w.as_ptr()),
                        lpFile: PCWSTR(file.as_ptr()),
                        nShow: n_show_for_shell,
                        ..Default::default()
                    };
                    unsafe {
                        let _ = ShellExecuteExW(&mut url_info);
                    }
                }

                Ok((pid, pre_launch_explorer_hwnds))
            },
        );
        // 15s is generous: ShellExecuteExW returns once activation starts
        // (process created), not when the window appears, so a healthy
        // launch resolves in well under a second. On timeout we abandon the
        // blocking task (a spawn_blocking thread can't be cancelled — it
        // unblocks if/when the modal is dismissed) and return an error so
        // the daemon stays responsive instead of wedging on the request.
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), launch).await;

        match result {
                Ok(Ok(Ok((launched_pid, explorer_hwnds)))) => (
                    launched_pid,
                    explorer_hwnds,
                    std::sync::Arc::new(std::collections::HashSet::new()),
                ),
                Ok(Ok(Err(e))) if name_lookup_missed => {
                    return ToolResult::error(format!(
                        "App {:?} was not found in shell:AppsFolder or by Windows PATH/association lookup: {e}",
                        name_opt.as_deref().unwrap_or("")
                    ))
                }
                Ok(Ok(Err(e))) => return ToolResult::error(format!("Failed to launch: {e}")),
                Ok(Err(e)) => return ToolResult::error(format!("Task error: {e}")),
                Err(_elapsed) => {
                    return ToolResult::error(format!(
                        "Launch of {:?} timed out after 15s — the target likely has no \
                     registered handler and a blocking shell dialog appeared on the \
                     session desktop; aborted to keep the daemon responsive.",
                        target_file_opt
                            .as_deref()
                            .or_else(|| urls.first().map(|s| s.as_str()))
                            .unwrap_or("")
                    ))
                }
            }
    };

    // Packaged activation handles its own synchronous handback.
    if let Some((window, input, watch)) =
        prior.filter(|(hwnd, _, _)| aumid_for_uwp.is_none() && *hwnd != 0 && pid != 0)
    {
        tokio::spawn(restore_after_launch(window, pid, input, watch));
    }

    // When the packaged path was taken we still need to fan out any
    // extra URLs to the default browser (ShellExecuteEx — no pid
    // capture, mirroring Swift's NSWorkspace secondary-URL flow).
    if aumid_for_uwp.is_some() && !urls.is_empty() {
        let urls_clone = urls.clone();
        let n_show_for_urls = n_show;
        let _ = cua_driver_core::desktop_state::spawn_blocking(move || {
            use windows::core::PCWSTR;
            use windows::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};
            fn to_wide(s: &str) -> Vec<u16> {
                s.encode_utf16().chain(std::iter::once(0)).collect()
            }
            let op_w = to_wide("open");
            for url in &urls_clone {
                let file = to_wide(url);
                let mut url_info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    lpVerb: PCWSTR(op_w.as_ptr()),
                    lpFile: PCWSTR(file.as_ptr()),
                    nShow: n_show_for_urls,
                    ..Default::default()
                };
                unsafe {
                    let _ = ShellExecuteExW(&mut url_info);
                }
            }
        })
        .await;
    }

    // Resolve the pid's windows so the caller can skip a list_windows
    // round-trip — same approach as Swift's `resolveWindows`. Retry
    // 5×200ms (10×200ms for File Explorer handoffs); Win32 window
    // registration can lag the launch.
    //
    // Launcher-stub fallback: when the launched binary is a wrapper that
    // re-execs and exits (GIMP's `gimp-3.exe` → `gimp-3.2.exe`; LO's
    // `swriter.exe` → `soffice.bin`), the launched pid never gets a
    // window — list_windows(Some(pid)) stays empty forever. After the
    // primary retry budget we fall back to scanning the launched pid's
    // descendant + name-related processes and pick the first one with a
    // window. The resolved pid is reflected in the response's `pid` field
    // so callers can target it with subsequent calls. See #1615.
    let spawned_pid = pid;
    let mut windows_json: Vec<serde_json::Value> = Vec::new();
    let mut resolved_pid: u32 = pid;
    let mut app_pid: Option<u32> = None;

    // Reuse the matched pre-existing packaged window without polling when
    // activation was skipped (#9430). Otherwise wait once across hosted
    // frames, directly owned windows, descendants, and OS-attested
    // same-AUMID siblings (including brokered pid == 0 activations and
    // single-instance redirects). Terminates as soon as a ready window
    // appears instead of burning the full 3 s budget, and skips the
    // redundant primary/stub retry loops below (#9740).
    let reused_existing = reused_packaged.is_some();
    if let Some(matched) = reused_packaged {
        windows_json = windows_to_json(&matched.windows);
        // Window tools require the frame owner's pid. A shared
        // ApplicationFrameHost also reports the hosted app's pid.
        resolved_pid = matched.owner_pid;
        app_pid = matched.app_pid;
    } else if let Some(aumid) = aumid_for_uwp.as_deref() {
        let aumid_arc: std::sync::Arc<str> = std::sync::Arc::from(aumid);
        let pre_hwnds_arc = std::sync::Arc::clone(&pre_launch_packaged_hwnds);
        let started = std::time::Instant::now();
        let last_snapshot = std::sync::Arc::new(std::sync::Mutex::new(
            cua_driver_core::desktop_state::desktop().snapshot(),
        ));
        let snapshot_for_poll = std::sync::Arc::clone(&last_snapshot);
        let snapshot_for_wait = std::sync::Arc::clone(&last_snapshot);

        if let Some(matched) = crate::packaged_launch::wait_for_packaged_launch(
            crate::packaged_launch::PACKAGED_WINDOW_WAIT_TIMEOUT,
            crate::packaged_launch::PACKAGED_WINDOW_POLL_INTERVAL,
            move || started.elapsed(),
            move || {
                let current = cua_driver_core::desktop_state::desktop().snapshot();
                *snapshot_for_poll
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = current;
                let aumid_poll = std::sync::Arc::clone(&aumid_arc);
                let pre_hwnds_poll = std::sync::Arc::clone(&pre_hwnds_arc);
                async move {
                    cua_driver_core::desktop_state::spawn_blocking(move || {
                        crate::win32::probe_packaged_launch_windows(
                            pid,
                            &aumid_poll,
                            &pre_hwnds_poll,
                        )
                    })
                    .await
                    .unwrap_or(
                        crate::packaged_launch::PackagedPollOutcome::Pending { fallback: None },
                    )
                }
            },
            move |limit| {
                let before = *snapshot_for_wait
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                wait_for_packaged_window_signal(before, limit)
            },
        )
        .await
        {
            windows_json = windows_to_json(&matched.windows);
            // Window tools require the frame owner's pid. A shared
            // ApplicationFrameHost also reports the hosted app's pid.
            resolved_pid = matched.owner_pid;
            app_pid = matched.app_pid;
        }
    }

    let primary_attempts = if aumid_for_uwp.is_some() {
        0
    } else if pre_launch_explorer_hwnds.is_some() {
        10
    } else if pid != 0 {
        5
    } else {
        0
    };
    for attempt in 0..primary_attempts {
        if !windows_json.is_empty() {
            break;
        }
        if pid != 0 {
            let wins = cua_driver_core::desktop_state::spawn_blocking(move || {
                crate::win32::list_windows(Some(pid))
            })
            .await
            .unwrap_or_default();
            if !wins.is_empty() {
                windows_json = windows_to_json(&wins);
                break;
            }
        }
        if let Some(pre_hwnds) = pre_launch_explorer_hwnds.as_ref() {
            let pre_hwnds = pre_hwnds.clone();
            if let Some((explorer_pid, wins)) =
                cua_driver_core::desktop_state::spawn_blocking(move || {
                    crate::win32::find_new_explorer_windows(&pre_hwnds)
                })
                .await
                .unwrap_or(None)
            {
                windows_json = windows_to_json(&wins);
                resolved_pid = explorer_pid;
                break;
            }
        }
        if attempt + 1 < primary_attempts {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    if windows_json.is_empty() && aumid_for_uwp.is_none() && pid != 0 {
        // Launcher-stub fallback. Compute the exe basename from the
        // launchable target so name-based matching has something to work
        // with (e.g. "gimp-3.exe" → prefix "gimp" matches "gimp-3.2.exe").
        let basename_for_match = target_file_opt
            .as_deref()
            .and_then(|t| t.rsplit(['\\', '/']).next())
            .unwrap_or("")
            .to_owned();
        // Known-slow launchers get an extended retry budget. GIMP 3.x in
        // particular spends 10-20s on its first launch (font cache rebuild,
        // plugin scan, etc.) before the main window registers. We don't
        // want to wait 20s for every launcher — gate on basename prefix
        // matching known-slow apps. Add to this list as encountered.
        let bn_lower = basename_for_match.to_ascii_lowercase();
        let is_slow_launcher = bn_lower.starts_with("gimp")
                || bn_lower.starts_with("blender")          // OpenGL init can stall
                || bn_lower.starts_with("inkscape")         // similar GTK pattern
                || bn_lower.starts_with("krita")
                || bn_lower.starts_with("freecad");
        let max_candidate_attempts: usize = if is_slow_launcher { 30 } else { 3 };

        let basename_clone = basename_for_match.clone();
        let candidates_initial = cua_driver_core::desktop_state::spawn_blocking(move || {
            crate::win32::related_processes(pid, &basename_clone)
        })
        .await
        .unwrap_or_default();

        // For slow launchers we may also need to RE-SCAN candidates over
        // time, because the wrapper may not have spawned its child yet
        // when we first scanned. Cap total wait at ~12s (slow) / 0.6s (fast).
        let mut tried: std::collections::HashSet<u32> = std::collections::HashSet::new();
        tried.insert(pid); // already tried in the primary loop
        let mut candidate_queue: Vec<u32> = candidates_initial
            .into_iter()
            .filter(|p| tried.insert(*p))
            .collect();
        let mut total_attempts: usize = 0;
        'outer: loop {
            while let Some(candidate_pid) = candidate_queue.pop() {
                for _ in 0..max_candidate_attempts {
                    total_attempts += 1;
                    let wins = cua_driver_core::desktop_state::spawn_blocking(move || {
                        crate::win32::list_windows(Some(candidate_pid))
                    })
                    .await
                    .unwrap_or_default();
                    if !wins.is_empty() {
                        windows_json = windows_to_json(&wins);
                        resolved_pid = candidate_pid;
                        break 'outer;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
            // For slow launchers, keep re-scanning descendants — the
            // wrapper may not have spawned its child yet. Cap total
            // wait at ~12s (60 × 200ms) for the slow path.
            if !is_slow_launcher || total_attempts > 60 {
                break;
            }
            // Give the wrapper a moment to spawn before re-scanning.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            total_attempts += 3; // count the 500ms wait as 3 attempts
            let basename_rescan = basename_for_match.clone();
            let fresh = cua_driver_core::desktop_state::spawn_blocking(move || {
                crate::win32::related_processes(pid, &basename_rescan)
            })
            .await
            .unwrap_or_default();
            let new_ones: Vec<u32> = fresh.into_iter().filter(|p| tried.insert(*p)).collect();
            candidate_queue = new_ones;
            // Continue the outer loop regardless — even with empty
            // new_ones we want another iteration that hits the
            // total_attempts cap. The loop body handles the empty queue
            // by falling through to the re-scan again.
        }
    }
    let pid = resolved_pid;

    // start_minimized post-pass: drop every resolved window to the
    // taskbar. The desktop ShellExecuteEx path already minimizes via
    // nShow=SW_SHOWMINNOACTIVE, but three cases still need this
    // fallback:
    //   1. AUMID / UWP activations come up un-minimized —
    //      ActivateApplication has no nShow.
    //   2. Apps that ignore the nShow hint and decide their own geometry
    //      (notable offenders: LibreOffice, some Electron apps).
    //   3. Launcher-stub flows (LO swriter.exe → soffice.bin, GIMP, etc.)
    //      where the launched pid exits before the real window appears,
    //      so `windows_json` is empty at this point.
    //
    // To cover (3) we spawn a background polling task that keeps
    // looking for windows under the launched pid family for up to 5 s
    // and minimizes anything that materializes. The task runs detached
    // so the launch_app response isn't held up by it.
    //
    // SW_SHOWMINNOACTIVE preserves the foreground while minimizing. Using
    // SW_MINIMIZE here would itself activate the next z-order window and
    // force a visible restore-after-steal cycle.
    // Skip minimizing or polling when reusing an already-running instance
    // so we do not disturb the existing window or stall on a no-spawn call.
    if start_minimized && !reused_existing {
        // First, minimize anything already resolved (covers the common
        // single-process path where windows_json was populated).
        let immediate_hwnds: Vec<u64> = windows_json
            .iter()
            .filter_map(|w| w["window_id"].as_u64())
            .collect();
        // Capture pid + basename for the post-launch polling task to
        // pick up launcher-stub child processes.
        let stub_basename = target_file_opt
            .as_deref()
            .and_then(|t| t.rsplit(['\\', '/']).next())
            .unwrap_or("")
            .to_owned();
        // parent_pid is the launched pid family root — keep the original
        // spawned pid so a handoff to the existing desktop shell does not
        // sweep unrelated apps the user launches from the taskbar.
        let parent_pid = spawned_pid;
        let immediate_hwnds_for_poll = immediate_hwnds.clone();
        let _ = cua_driver_core::desktop_state::spawn_blocking(move || {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWMINNOACTIVE};
            for h in immediate_hwnds {
                unsafe {
                    let _ = ShowWindow(HWND(h as *mut _), SW_SHOWMINNOACTIVE);
                }
            }
        })
        .await;
        // Poll launcher-stub late-window cases before returning. The
        // start_minimized contract is observable at response time; a
        // detached task allowed callers to see a transient restored
        // window immediately after a successful launch.
        // Strategy: every 200 ms for 5 s, find pids that
        //   (a) weren't in the pre-launch snapshot, AND
        //   (b) are part of the launched app's family — either a
        //       descendant of the launched root pid, OR a process
        //       sharing the launched binary's name prefix (covers
        //       renamed-binary chains like swriter.exe → soffice.bin
        //       where the child's name doesn't match but it's a
        //       direct descendant).
        // Minimize THEIR visible windows only. Without the family
        // constraint, anything the user opens during the 5 s window
        // (Chrome, terminal, IDE) would also get minimized — that's
        // the regression CodeRabbit flagged.
        //
        // Loop ends early once we've minimized the first set of
        // windows AND they remain minimized for three ticks — the typical
        // app has its main window up within ~2 s of launch.
        let pre_pids = pre_launch_pids.clone();
        let basename_for_poll = stub_basename.clone();
        let launch_foreground_lock = foreground_lock.take();
        (async move {
            use std::collections::HashSet;
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                IsIconic, ShowWindow, SW_SHOWMINNOACTIVE,
            };
            let _foreground_lock = launch_foreground_lock;
            if parent_pid == 0 {
                return;
            }
            let mut minimized: HashSet<u64> = immediate_hwnds_for_poll.into_iter().collect();
            let mut idle_ticks_after_any_hit: u8 = 0;
            let mut hit_count_total = minimized.len();
            for _ in 0..25 {
                let pre_pids_clone = pre_pids.clone();
                let basename_clone = basename_for_poll.clone();
                // Build the family pid set fresh each tick — both
                // descendant graph and name-relatives can grow as
                // launcher-stub chains spawn deeper children.
                let family_new_pids: Vec<u32> =
                    cua_driver_core::desktop_state::spawn_blocking(move || {
                        let related: std::collections::HashSet<u32> =
                            crate::win32::related_processes(parent_pid, &basename_clone)
                                .into_iter()
                                .chain(std::iter::once(parent_pid))
                                .collect();
                        crate::win32::list_processes()
                            .into_iter()
                            .filter(|p| {
                                !pre_pids_clone.contains(&p.pid) && related.contains(&p.pid)
                            })
                            .map(|p| p.pid)
                            .collect()
                    })
                    .await
                    .unwrap_or_default();
                let mut tick_hits: usize = 0;
                for cpid in family_new_pids {
                    let wins = cua_driver_core::desktop_state::spawn_blocking(move || {
                        crate::win32::list_windows(Some(cpid))
                    })
                    .await
                    .unwrap_or_default();
                    for w in wins {
                        let is_new = minimized.insert(w.hwnd);
                        if is_new {
                            hit_count_total += 1;
                        }
                        let hwnd_iso = w.hwnd as usize;
                        let restored =
                            cua_driver_core::desktop_state::spawn_blocking(move || unsafe {
                                let hwnd = HWND(hwnd_iso as *mut _);
                                if IsIconic(hwnd).as_bool() {
                                    false
                                } else {
                                    let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
                                    true
                                }
                            })
                            .await
                            .unwrap_or(false);
                        if is_new || restored {
                            tick_hits += 1;
                        }
                    }
                }
                if tick_hits == 0 {
                    idle_ticks_after_any_hit += 1;
                    if hit_count_total > 0 && idle_ticks_after_any_hit >= 3 {
                        // Stable: known windows remained minimized and no
                        // new window appeared for 600 ms.
                        break;
                    }
                } else {
                    idle_ticks_after_any_hit = 0;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        })
        .await;
    }

    // A window or an app process of its own proves the launch is running even
    // when the launched stub has exited; pid 0 is a launch that named none.
    let running = !windows_json.is_empty()
        || [Some(pid), app_pid]
            .into_iter()
            .flatten()
            .any(crate::win32::process_exists);
    // Match Swift text format 1:1.
    let mut summary = if running {
        format!("✅ Launched {display} (pid {pid}) in background.")
    } else {
        format!("Launched {display}, but its process (pid {pid}) has already exited.")
    };
    if !windows_json.is_empty() {
        summary.push_str("\n\nWindows:");
        for w in &windows_json {
            let title = w["title"].as_str().unwrap_or("");
            let title_disp = if title.is_empty() {
                "(no title)".to_owned()
            } else {
                format!("\"{title}\"")
            };
            let wid = w["window_id"].as_u64().unwrap_or(0);
            summary.push_str(&format!("\n- {title_disp} [window_id: {wid}]"));
        }
        summary.push_str(&format!(
            "\n→ Call get_window_state(pid: {pid}, window_id) to inspect."
        ));
    }
    // `bundle_id` is the AUMID when we went through the packaged-app
    // path (so the caller can round-trip the same value to relaunch),
    // and `null` for plain Win32 launches (which truly have no bundle
    // identifier concept on Windows).
    let bundle_id_response = match aumid_for_uwp.as_ref() {
        Some(a) => serde_json::Value::String(a.clone()),
        None => serde_json::Value::Null,
    };
    let mut structured = json!({
        "pid":       pid,
        "bundle_id": bundle_id_response,
        "name":      display,
        "running":   running,
        "active":    false,  // SW_SHOWNOACTIVATE — Swift's background-launch invariant
        "windows":   windows_json,
    });
    if let Some(app_pid) = app_pid {
        structured["app_pid"] = json!(app_pid);
        summary.push_str(&format!("\nApp process: pid {app_pid}."));
    }
    ToolResult::text(summary).with_structured(structured)
}

#[cfg(test)]
mod launch_focus_restore_decision_tests {
    use super::{should_restore_foreground_after_launch, LaunchTargetShape};

    #[test]
    fn only_app_identifying_launches_restore_foreground() {
        for (fields, restore) in [
            // A urls-only launch explicitly asks for navigation in the default
            // browser; that browser is the legitimate foreground.
            (&["urls"][..], false),
            (&["name"], true),
            (&["path"], true),
            // The AUMID path restores synchronously in launch_uwp.rs; the
            // caller gates the polling restore on `aumid_for_uwp.is_none()`.
            (&["aumid"], true),
            (&["bundle_id"], true),
            (&["launch_path"], true),
            // An app-identifying field alongside urls opens them in that app
            // in the background, so the prior foreground is restored.
            (&["name", "urls"], true),
            (&["path", "urls"], true),
            (&["aumid", "urls"], true),
            // Nothing was launched.
            (&[], false),
        ] {
            let shape = LaunchTargetShape {
                has_aumid: fields.contains(&"aumid"),
                has_bundle_id: fields.contains(&"bundle_id"),
                has_name: fields.contains(&"name"),
                has_path: fields.contains(&"path"),
                has_launch_path: fields.contains(&"launch_path"),
                has_urls: fields.contains(&"urls"),
            };
            assert_eq!(
                should_restore_foreground_after_launch(shape),
                restore,
                "{fields:?}"
            );
        }
    }
}

#[cfg(test)]
mod chromium_flag_injection_tests {
    use super::{inject_chromium_anti_throttling_flags, is_chromium_browser_target};

    #[test]
    fn detects_bare_browser_names() {
        for name in [
            "msedge", "chrome", "brave", "opera", "vivaldi", "chromium", "thorium", "iridium",
            "browser", "arc",
        ] {
            assert!(is_chromium_browser_target(name), "{name} should match");
            assert!(
                is_chromium_browser_target(&format!("{name}.exe")),
                "{name}.exe should match"
            );
            // Case-insensitive.
            assert!(
                is_chromium_browser_target(&name.to_uppercase()),
                "uppercase {name} should match"
            );
        }
    }

    #[test]
    fn detects_full_paths() {
        assert!(is_chromium_browser_target(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        ));
        assert!(is_chromium_browser_target(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        // Forward slashes too (some shells write paths that way).
        assert!(is_chromium_browser_target(
            r"C:/Program Files/Google/Chrome/Application/chrome.exe"
        ));
    }

    #[test]
    fn detects_launch_path_with_trailing_args() {
        // Round-tripped launch_path from list_apps with shortcut arguments.
        assert!(is_chromium_browser_target(
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory="Profile 2""#
        ));
    }

    #[test]
    fn does_not_match_non_chromium_apps() {
        for name in ["firefox", "notepad", "explorer", "code", "soffice"] {
            assert!(!is_chromium_browser_target(name), "{name} should NOT match");
            assert!(
                !is_chromium_browser_target(&format!("{name}.exe")),
                "{name}.exe should NOT match"
            );
        }
        // Empty target.
        assert!(!is_chromium_browser_target(""));
    }

    #[test]
    fn merges_into_existing_disable_features_list() {
        let mut args = vec!["--disable-features=Foo,Bar".to_string()];
        inject_chromium_anti_throttling_flags(&mut args);
        // Should NOT have two --disable-features= entries.
        let dfe: Vec<_> = args
            .iter()
            .filter(|a| a.starts_with("--disable-features="))
            .collect();
        assert_eq!(dfe.len(), 1);
        assert!(dfe[0].contains("CalculateNativeWinOcclusion"));
        assert!(dfe[0].contains("Foo"));
        assert!(dfe[0].contains("Bar"));
    }

    #[test]
    fn idempotent_when_all_flags_already_present() {
        let mut args = vec![
            "--disable-features=CalculateNativeWinOcclusion".to_string(),
            "--disable-backgrounding-occluded-windows".to_string(),
            "--disable-renderer-backgrounding".to_string(),
        ];
        let before = args.clone();
        inject_chromium_anti_throttling_flags(&mut args);
        assert_eq!(args, before, "must not duplicate flags");
    }

    #[test]
    fn preserves_user_url_argument_after_flags() {
        let mut args = vec!["file:///C:/test_page.html".to_string()];
        inject_chromium_anti_throttling_flags(&mut args);
        // URL must still be present.
        assert!(args.iter().any(|a| a == "file:///C:/test_page.html"));
        // All three flags now in args.
        assert!(args
            .iter()
            .any(|a| a == "--disable-features=CalculateNativeWinOcclusion"));
        assert!(args
            .iter()
            .any(|a| a == "--disable-backgrounding-occluded-windows"));
        assert!(args.iter().any(|a| a == "--disable-renderer-backgrounding"));
    }
}

#[cfg(test)]
mod explorer_launch_target_tests {
    use super::is_explorer_launch_target;

    #[test]
    fn detects_explorer_launch_targets() {
        for target in [
            "explorer",
            "Explorer.EXE",
            r"C:\Windows\explorer.exe",
            "C:/Windows/explorer.exe",
            r#""C:\Windows\explorer.exe""#,
            r"shell:AppsFolder\Microsoft.Windows.Explorer",
            r"shell:appsFolder\Microsoft.Windows.Explorer_cw5n1h2txyewy!App",
        ] {
            assert!(is_explorer_launch_target(target), "{target} should match");
        }
        for target in ["", "notepad.exe", "iexplorer.exe", r"C:\explorer\app.exe"] {
            assert!(
                !is_explorer_launch_target(target),
                "{target} should not match"
            );
        }
    }
}
