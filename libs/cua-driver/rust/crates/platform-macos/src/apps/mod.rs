// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS app enumeration via NSWorkspace and NSRunningApplication.

pub(crate) mod launch_env;
pub mod launch_helper;
mod names;
pub mod nsworkspace;

use anyhow::Context;
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    data::CFData,
    dictionary::CFDictionary,
    number::{CFNumber, CFNumberIsFloatType},
    propertylist::{create_with_data, kCFPropertyListImmutable},
    string::CFString,
};
use cua_driver_core::app_names::NameMiss;
use serde::{Deserialize, Serialize};
use std::{
    ffi::c_void,
    process::Command,
    sync::{
        mpsc::{self, SyncSender},
        Mutex, Once, OnceLock,
    },
    time::{Duration, Instant},
};

/// `Ok` while `pid` names a process. An app LaunchServices reports as already
/// exited has pid -1, which names none.
pub(crate) fn process_exists(pid: i32) -> std::io::Result<()> {
    if pid <= 0 {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // A process this one may not signal still exists.
    match error.raw_os_error() {
        Some(libc::EPERM) => Ok(()),
        _ => Err(error),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    pub pid: i32,
    pub bundle_id: Option<String>,
    pub running: bool,
    pub active: bool,
    /// Per-platform "how launch_app would consume this entry".
    ///
    /// On macOS: filesystem path to the `.app` bundle (e.g. `/Applications/Safari.app`)
    /// when known. `None` for entries that came only from `NSWorkspace`'s
    /// runtime list and whose bundle path could not be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_path: Option<String>,
    /// Kind discriminator. macOS reports `"desktop"` for every `.app` bundle.
    /// Reserved for future use on platforms with packaged-app distinctions
    /// (e.g. Windows UWP packages).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// RFC3339 timestamp of the launcher's filesystem `LastAccessTime` /
    /// `mtime`, when available. `None` when the field could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used: Option<String>,
}

/// Enumerate running, user-facing apps (the `NSApplicationActivationPolicyRegular`
/// set) from the process table.
///
/// Uses only the process table (libproc) and each bundle's own `Info.plist`, so
/// listing or classifying an application still never triggers the macOS
/// Automation permission for System Events — and, unlike AppKit's cached
/// `runningApplications` array, cannot go stale in a daemon.
pub fn list_running_apps() -> Vec<AppInfo> {
    // KERNEL TRUTH FIRST. `NSWorkspace.runningApplications` is a CACHE that
    // AppKit refreshes from workspace notifications delivered on a main run
    // loop. A long-lived daemon (rcdpd, cua-driver serve) has no such loop
    // servicing it, so the array freezes at the snapshot taken when it was
    // first read: measured in a Space after 32 minutes of uptime, `list_apps`
    // reported 2 running apps -- Finder and `Unity Hub (pid 3082)` -- while the
    // kernel had Finder 391, Unity Hub 3690 (two launches later), Google Chrome
    // 4062 and Blender 5539. A dead pid presented as running is worse than a
    // slow call, and an app that is plainly on screen missing from the list
    // sends an agent off to launch it again.
    //
    // The cache is not made correct by invalidating it -- nothing here owns it,
    // and the notifications that would refresh it are never delivered. So the
    // running set comes from the process table, which cannot go stale, and
    // AppKit is kept only as a fallback for the case where the process table is
    // unreadable.
    let apps = list_running_apps_from_process_table();
    if apps.is_empty() {
        return list_running_apps_native();
    }
    apps
}

/// Every pid the kernel currently has, via `proc_listallpids` (libproc, in
/// libSystem — no entitlement, no extra dependency).
fn all_pids() -> Vec<i32> {
    extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
    }
    unsafe {
        // Size probe (a null buffer returns the count), then read with headroom
        // so a process spawned between the two calls cannot overflow us.
        let count = proc_listallpids(std::ptr::null_mut(), 0);
        if count <= 0 {
            return Vec::new();
        }
        let capacity = (count as usize) + 64;
        let mut pids = vec![0i32; capacity];
        let bytes = (capacity * std::mem::size_of::<i32>()) as i32;
        let written = proc_listallpids(pids.as_mut_ptr() as *mut c_void, bytes);
        if written <= 0 {
            return Vec::new();
        }
        pids.truncate(written as usize);
        pids.retain(|p| *p > 0);
        pids
    }
}

/// The executable path of one live pid, via `proc_pidpath`. `None` when the
/// process has already exited or its path is not readable.
pub(crate) fn path_of_pid(pid: i32) -> Option<String> {
    extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
    }
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4 * 1024;
    let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    let len = unsafe {
        proc_pidpath(
            pid,
            buf.as_mut_ptr() as *mut c_void,
            PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    if len <= 0 {
        return None;
    }
    buf.truncate(len as usize);
    String::from_utf8(buf).ok()
}

/// The `.app` bundle a running executable belongs to, if any.
///
/// The INNERMOST bundle is the right answer: `Google Chrome Helper.app` lives
/// inside `Google Chrome.app`, and it is the helper's own Info.plist
/// (`LSUIElement`) that says it is not a user-facing app. Taking the outermost
/// bundle would list every helper as "Google Chrome".
fn bundle_root_of_executable(path: &str) -> Option<&str> {
    let marker = ".app/Contents/MacOS/";
    let at = path.rfind(marker)?;
    Some(&path[..at + ".app".len()])
}

/// Frameworks that put a Chromium web view inside an app bundle: Chromium
/// Embedded Framework (CEF), Electron, and Microsoft's WebView2 (shipped by
/// new Microsoft Teams instead of Electron, #9352).
const CHROMIUM_RUNTIME_FRAMEWORKS: [&str; 3] = [
    "Chromium Embedded Framework.framework",
    "Electron Framework.framework",
    "MSWebView2.framework",
];

/// Whether `pid` runs from an app bundle that carries CEF, Electron or
/// Microsoft's WebView2.
pub fn bundles_chromium_runtime(pid: i32) -> bool {
    path_of_pid(pid).is_some_and(|path| executable_bundles_chromium_runtime(&path))
}

fn executable_bundles_chromium_runtime(path: &str) -> bool {
    bundle_root_of_executable(path).is_some_and(|root| {
        let frameworks = std::path::Path::new(root).join("Contents/Frameworks");
        CHROMIUM_RUNTIME_FRAMEWORKS
            .iter()
            .any(|framework| frameworks.join(framework).exists())
    })
}

/// Does this bundle declare itself a background/agent process — the
/// `NSApplicationActivationPolicyRegular` filter, read from the bundle instead
/// of from AppKit's cache.
fn is_background_bundle(app_path: &str) -> bool {
    let path = std::path::Path::new(app_path).join("Contents/Info.plist");
    read_bundle_plist(&path).is_some_and(|plist| {
        plist_flag(&plist, "LSUIElement") || plist_flag(&plist, "LSBackgroundOnly")
    })
}

/// Where a user-launchable application lives. Mirrors the roots
/// `scan_installed_apps` walks, so "running" and "installed" agree on what
/// counts as an app.
const APP_DIRECTORY_PREFIXES: [&str; 4] = [
    "/Applications/",
    "/System/Applications/",
    "/Users/Shared/Applications/",
    "/opt/homebrew-cask/Caskroom/",
];

/// Running, user-facing apps, derived from the process table.
fn list_running_apps_from_process_table() -> Vec<AppInfo> {
    let pids = all_pids();
    let live: std::collections::HashSet<i32> = pids.iter().copied().collect();
    let processes: Vec<(i32, String)> = pids
        .into_iter()
        // A pid without a path exited between enumeration and lookup, or is
        // unreadable; either way there is nothing to act on.
        .filter_map(|pid| path_of_pid(pid).map(|path| (pid, path)))
        .collect();
    // The front pid is used only when the kernel agrees it is still alive,
    // and the fallback is the window server's own front-to-back order — which
    // the Space evidence showed to be accurate when the app list was not
    // (`list_space_windows` over rcdp reported reality while `list_apps` did
    // not). Only owner pids are read here, so skip the per-window Space queries.
    let front = frontmost_pid().filter(|p| live.contains(p)).or_else(|| {
        crate::windows::on_screen_descriptions_shared()
            .iter()
            .filter(|w| w.layer == 0)
            .map(|w| w.pid)
            .find(|p| live.contains(p))
    });
    let windowed: std::collections::HashSet<i32> = crate::windows::all_windows_without_spaces()
        .into_iter()
        .map(|w| w.pid)
        .collect();
    let mut app_roots: Vec<String> = APP_DIRECTORY_PREFIXES
        .iter()
        .map(|root| (*root).to_owned())
        .collect();
    app_roots.push(format!(
        "{}/Applications/",
        std::env::var("HOME").unwrap_or_default()
    ));
    running_apps_from_processes(&processes, front, &windowed, &app_roots)
}

/// Classify one process-table snapshot into running, user-facing apps.
///
/// `processes` is every live `(pid, executable path)`; `front` is the
/// frontmost pid already checked against that snapshot; `windowed` is every
/// pid that owns a window; `app_roots` are the directories a user launches
/// apps from. Every reported pid comes from `processes`, so the answer can
/// never be staler than the snapshot it was given.
fn running_apps_from_processes(
    processes: &[(i32, String)],
    front: Option<i32>,
    windowed: &std::collections::HashSet<i32>,
    app_roots: &[String],
) -> Vec<AppInfo> {
    let mut background: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut meta: std::collections::HashMap<String, Option<AppInfo>> =
        std::collections::HashMap::new();
    // bundle path -> the pids of its live, user-facing processes.
    let mut by_bundle: std::collections::HashMap<String, Vec<i32>> =
        std::collections::HashMap::new();
    let mut apps: Vec<AppInfo> = Vec::new();

    for (pid, exec_path) in processes {
        let Some(app_path) = bundle_root_of_executable(exec_path) else {
            continue; // not an app bundle: a daemon, a CLI, a helper tool
        };
        let app_path = app_path.to_owned();
        if *background
            .entry(app_path.clone())
            .or_insert_with(|| is_background_bundle(&app_path))
        {
            continue;
        }
        meta.entry(app_path.clone()).or_insert_with(|| {
            let plist = format!("{app_path}/Contents/Info.plist");
            read_app_plist(std::path::Path::new(&plist))
        });
        by_bundle.entry(app_path).or_default().push(*pid);
    }

    // Apps a user could have launched live in the app directories. Everything
    // else that happens to be bundled -- `sociallayerd.app`,
    // `UserNotificationCenter.app`, a framework's `Python.app` -- is a system
    // service that sets its activation policy in code rather than in its
    // Info.plist, so the plist filter alone cannot see it. Admit those only
    // when they actually own a window, which is the same evidence a user has
    // for calling something a running app. Finder is the standing exception:
    // it lives in CoreServices and may legitimately have no window open.
    for (app_path, mut pids) in by_bundle {
        let Some(Some(info)) = meta.get(&app_path).cloned() else {
            continue; // no bundle id / name: not a launchable app
        };
        let in_app_dir = app_roots.iter().any(|root| app_path.starts_with(root));
        let is_finder = info.bundle_id.as_deref() == Some("com.apple.finder");
        if !in_app_dir && !is_finder && !pids.iter().any(|p| windowed.contains(p)) {
            continue;
        }
        // NSWorkspace lists every running instance of an app, not one per
        // bundle: two copies of one bundle (`open -n`, a second Electron
        // window process, a test fixture next to a sentinel built from the
        // same app) are separate apps with separate pids an agent acts on.
        // So report every process of the bundle that owns a window, plus the
        // frontmost one. A bundle none of whose processes qualifies is still
        // running (Finder with no window, an app between windows): report its
        // lowest pid -- the parent, since children are spawned later. Never
        // report a pid the caller cannot act on.
        pids.sort_unstable();
        pids.dedup();
        let mut selected: Vec<i32> = pids
            .iter()
            .copied()
            .filter(|p| windowed.contains(p) || front == Some(*p))
            .collect();
        if selected.is_empty() {
            selected.push(pids[0]);
        }
        for pid in selected {
            apps.push(AppInfo {
                name: info.name.clone(),
                pid,
                bundle_id: info.bundle_id.clone(),
                running: true,
                active: front == Some(pid),
                launch_path: Some(app_path.clone()),
                kind: Some("desktop".to_owned()),
                last_used: None,
            });
        }
    }
    apps.sort_by(|a, b| a.name.cmp(&b.name).then(a.pid.cmp(&b.pid)));
    apps
}

/// AppKit's view of the running apps: the fallback when the process table
/// is unreadable.
fn list_running_apps_native() -> Vec<AppInfo> {
    enumerate_running_apps().0
}

/// Live `(pid, active, bundle path)` entries per bundle identifier.
type RunningAppStates = std::collections::HashMap<String, Vec<(i32, bool, Option<String>)>>;

/// Single walk over `NSWorkspace.runningApplications` producing both views the
/// app listing needs from ONE snapshot:
///
/// * standalone entries — `Regular`-policy apps only, so background helpers
///   and system UI agents stay out of the list. This stays entirely inside
///   AppKit so listing or classifying an application never triggers the
///   macOS Automation permission for System Events.
/// * live `(pid, active)` state for every process that reports a bundle
///   identifier, across ALL activation policies. The `Regular`-only filter
///   above must not decide whether an *installed* app is running: bundles
///   shipped with `LSUIElement = true` (Cua Driver itself, many menu-bar
///   apps) run as `Accessory`, never enter the standalone list, and would
///   otherwise surface as `running = false / pid = 0` while windows and the
///   accessibility tree see the live process (#3060).
fn enumerate_running_apps() -> (Vec<AppInfo>, RunningAppStates) {
    use objc2_app_kit::{NSApplicationActivationPolicy, NSWorkspace};

    let mut standalone = Vec::new();
    let mut states = std::collections::HashMap::new();
    unsafe {
        let workspace = NSWorkspace::sharedWorkspace();
        let running = workspace.runningApplications();
        for index in 0..running.count() {
            let app = running.objectAtIndex(index);
            if app.isTerminated() {
                continue;
            }
            let pid = app.processIdentifier();
            if pid <= 0 {
                continue;
            }
            let bundle_id = app.bundleIdentifier().map(|value| value.to_string());
            let launch_path = app
                .bundleURL()
                .and_then(|url| url.path())
                .map(|path| path.to_string());
            if let Some(bid) = bundle_id.as_deref() {
                if !bid.is_empty() {
                    states.entry(bid.to_owned()).or_insert_with(Vec::new).push((
                        pid,
                        app.isActive(),
                        launch_path.clone(),
                    ));
                }
            }
            if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
                continue;
            }
            let Some(name) = app.localizedName().map(|value| value.to_string()) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            standalone.push(AppInfo {
                name,
                pid,
                bundle_id,
                running: true,
                active: app.isActive(),
                launch_path,
                kind: Some("desktop".to_owned()),
                last_used: None,
            });
        }
    }
    (standalone, states)
}

/// Launch an app by bundle ID via NSWorkspace, background only (no focus
/// steal). Returns the pid on success.
///
/// Replaces a prior `open -g -b` shell-out. The NSWorkspace path:
///   * honors `activates = false` so LaunchServices doesn't bring the
///     target frontmost,
///   * attaches an `aevt/oapp` descriptor for a cold launch or an
///     `aevt/rapp` descriptor when the target is already running, so the
///     app's window-creation handler is invoked reliably without relying on
///     activation,
///   * returns the actual `NSRunningApplication.processIdentifier`
///     without needing a separate `list_running_apps` lookup, so we
///     can't race a same-bundle-id helper that happens to be running.
pub fn launch_app(bundle_id: &str) -> anyhow::Result<i32> {
    // Pass the bundle id straight through — `nsworkspace::resolve_application_url`
    // calls `URLForApplicationWithBundleIdentifier` and uses the resulting
    // NSURL verbatim. Going via a `path` string and back loses the
    // alias/cryptex metadata Safari (and other Cryptex-installed apps)
    // need to relaunch from `/System/Cryptexes/App/...`.
    let cfg = background_launch_config(Some(bundle_id.to_owned()));
    nsworkspace::open_application(bundle_id, &cfg)
        .with_context(|| format!("Failed to launch {bundle_id}"))
}

/// Launch the app a name resolved to via NSWorkspace. Background-only.
/// Returns the pid on success.
pub(crate) fn launch_located(located: AppLocator) -> anyhow::Result<i32> {
    let (app_ref, bid) = located.app_ref_and_bundle_id();
    let cfg = background_launch_config(bid);
    nsworkspace::open_application(&app_ref, &cfg)
        .with_context(|| format!("Failed to launch '{app_ref}'"))
}

fn background_launch_config(apple_event_bundle_id: Option<String>) -> nsworkspace::OpenConfig {
    nsworkspace::OpenConfig {
        apple_event_bundle_id,
        ..Default::default()
    }
}

/// Launch a bundle with URL handoff. Mirrors Swift's
/// `NSWorkspace.open(urls:withApplicationAt:configuration:)` flow.
///
/// `additional_args` and `env` are merged into the `OpenConfig`.
/// `creates_new_instance` corresponds to AppKit's
/// `createsNewApplicationInstance = true`.
pub fn launch_with_urls_by_bundle(
    bundle_id: &str,
    urls: &[String],
    additional_args: &[String],
    env: &std::collections::HashMap<String, String>,
    creates_new_instance: bool,
) -> anyhow::Result<i32> {
    if additional_args.is_empty()
        && env.is_empty()
        && !creates_new_instance
        && finder_folder_handoff(bundle_id, urls)
    {
        return open_finder_folders(urls);
    }

    // Pass the bundle id directly — see `launch_app` rationale above
    // (Cryptex-installed apps).
    //
    // Only attach the `oapp` AppleEvent on the no-URL path. With URLs
    // present, the URL-handoff path delivers its own `aevt/odoc` to
    // the target and attaching `oapp` on top causes
    // openURLs:withApplicationAtURL: to bail with "application not
    // found" for Cryptex-installed apps (Safari). Verified empirically.
    let cfg = nsworkspace::OpenConfig {
        arguments: additional_args.to_vec(),
        environment: env.clone(),
        creates_new_instance,
        apple_event_bundle_id: if urls.is_empty() {
            Some(bundle_id.to_owned())
        } else {
            None
        },
    };
    let launched = if urls.is_empty() {
        nsworkspace::open_application(bundle_id, &cfg)
    } else {
        nsworkspace::open_urls_with_application(urls, bundle_id, &cfg)
    };
    launched.with_context(|| format!("Failed to launch {bundle_id}"))
}

/// Launch the app a name resolved to, with URL handoff. Same contract as
/// `launch_with_urls_by_bundle`.
pub(crate) fn launch_with_urls_located(
    located: AppLocator,
    urls: &[String],
    additional_args: &[String],
    env: &std::collections::HashMap<String, String>,
    creates_new_instance: bool,
) -> anyhow::Result<i32> {
    let (app_ref, bid) = located.app_ref_and_bundle_id();
    if additional_args.is_empty()
        && env.is_empty()
        && !creates_new_instance
        && bid
            .as_deref()
            .is_some_and(|bundle_id| finder_folder_handoff(bundle_id, urls))
    {
        return open_finder_folders(urls);
    }
    // See `launch_with_urls_by_bundle` — skip `oapp` AppleEvent on
    // the URL-handoff path.
    let cfg = nsworkspace::OpenConfig {
        arguments: additional_args.to_vec(),
        environment: env.clone(),
        creates_new_instance,
        apple_event_bundle_id: if urls.is_empty() { bid } else { None },
    };
    let launched = if urls.is_empty() {
        nsworkspace::open_application(&app_ref, &cfg)
    } else {
        nsworkspace::open_urls_with_application(urls, &app_ref, &cfg)
    };
    launched.with_context(|| format!("Failed to launch '{app_ref}'"))
}

pub(crate) fn finder_folder_handoff(bundle_id: &str, urls: &[String]) -> bool {
    bundle_id == "com.apple.finder"
        && !urls.is_empty()
        && urls.iter().all(|url| std::path::Path::new(url).is_dir())
}

fn open_finder_folders(urls: &[String]) -> anyhow::Result<i32> {
    const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

    if objc2_foundation::MainThreadMarker::new().is_some() {
        select_finder_folders(urls)?;
    } else {
        let (tx, rx) = mpsc::sync_channel(1);
        let request = Box::new(FinderFolderRequest {
            folders: urls.to_vec(),
            tx,
        });
        unsafe {
            let main_queue = &raw const _dispatch_main_q as *const c_void;
            dispatch_async_f(
                main_queue,
                Box::into_raw(request) as *mut c_void,
                open_finder_folders_on_main,
            );
        }
        rx.recv_timeout(MAIN_QUEUE_TIMEOUT)
            .context("Timed out waiting for Finder folder handoff on the AppKit main queue")?
            .map_err(anyhow::Error::msg)?;
    }

    list_running_apps()
        .into_iter()
        .find(|app| app.bundle_id.as_deref() == Some("com.apple.finder") && app.pid > 0)
        .map(|app| app.pid)
        .ok_or_else(|| {
            anyhow::anyhow!("Finder accepted the folder open request but is not running")
        })
}

fn select_finder_folders(urls: &[String]) -> anyhow::Result<()> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;

    let workspace = unsafe { NSWorkspace::sharedWorkspace() };
    for folder in urls {
        let folder = NSString::from_str(folder);
        if !unsafe { workspace.selectFile_inFileViewerRootedAtPath(None, &folder) } {
            anyhow::bail!("Finder refused to open folder: {folder}");
        }
    }
    Ok(())
}

struct FinderFolderRequest {
    folders: Vec<String>,
    tx: SyncSender<Result<(), String>>,
}

#[link(name = "System", kind = "framework")]
extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

unsafe extern "C" fn open_finder_folders_on_main(context: *mut c_void) {
    let request = unsafe { Box::from_raw(context.cast::<FinderFolderRequest>()) };
    let result = select_finder_folders(&request.folders).map_err(|error| error.to_string());
    let _ = request.tx.send(result);
}

// ── Bundle resolution ────────────────────────────────────────────────────────

/// What `locate_by_name` resolved a display name into.
///
/// Two shapes because Cryptex-installed apps (Safari on macOS Sonoma+,
/// and a growing set of other system apps) live under
/// `/System/Cryptexes/App/...` — flattening their LaunchServices NSURL
/// to a filesystem path via `-[NSURL path]` loses the
/// alias/cryptex metadata LaunchServices needs to relaunch the bundle.
/// The fix: when the resolver went through LaunchServices, hand the
/// bundle id back to the launch helpers verbatim — they pass it
/// straight through to `URLForApplicationWithBundleIdentifier` and
/// use the resulting NSURL unmodified.
pub(crate) enum AppLocator {
    /// Found by filesystem scan (`/Applications/...`, `~/Applications/...`).
    /// Path-based launch is safe here — these apps aren't Cryptex-installed.
    Path(String),
    /// Found via LaunchServices bundle-id lookup. Carry the bundle id
    /// (NOT the lossy `url.path()`) so the launch helpers re-resolve
    /// the live NSURL on demand and preserve cryptex metadata.
    BundleId(String),
}

impl AppLocator {
    /// `(app_ref_for_nsworkspace, optional_bundle_id_for_oapp_event)`.
    ///
    /// `app_ref` is the string the `nsworkspace::*` helpers consume —
    /// a filesystem path or a bundle id; either flows through
    /// `resolve_application_url` correctly. `bundle_id` is `Some(...)`
    /// when known (either because LaunchServices gave it to us or
    /// because we read it from the bundle's Info.plist) and `None`
    /// when it couldn't be determined — callers use it for the `oapp`
    /// AppleEvent attachment on the no-URL launch path.
    pub(crate) fn app_ref_and_bundle_id(self) -> (String, Option<String>) {
        let bid = self.bundle_id();
        match self {
            AppLocator::Path(p) | AppLocator::BundleId(p) => (p, bid),
        }
    }

    pub(crate) fn bundle_id(&self) -> Option<String> {
        match self {
            AppLocator::Path(p) => bundle_id_for_app_path(p),
            AppLocator::BundleId(bid) => Some(bid.clone()),
        }
    }
}

/// Resolve a bundle id to its `AppLocator::BundleId` form.
///
/// Returns `None` if LaunchServices can't find an app for the given
/// bundle id. Note: we deliberately do NOT call `-[NSURL path]` on
/// the resolved URL — that's the fix for CodeRabbit #3 (Cryptex
/// relaunch). Callers should pass the bundle id back to the
/// `nsworkspace::*` helpers, which re-resolve the live NSURL.
pub(crate) fn resolve_bundle_id_to_locator(bundle_id: &str) -> Option<AppLocator> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;
    unsafe {
        let ws = NSWorkspace::sharedWorkspace();
        let ns = NSString::from_str(bundle_id);
        // We only care about presence here — the live NSURL is
        // re-fetched inside `nsworkspace::resolve_application_url`
        // when the launch actually fires. Returning the bundle id
        // (not a flattened `url.path()`) preserves the alias/cryptex
        // metadata Safari needs to relaunch from `/System/Cryptexes/App/...`.
        let _url = ws.URLForApplicationWithBundleIdentifier(&ns)?;
        Some(AppLocator::BundleId(bundle_id.to_owned()))
    }
}

/// The folders installed apps live in, system first so /Applications wins
/// over ~/Applications, then Finder: the rest of CoreServices is agents and
/// helpers no one launches by name.
fn app_roots() -> Vec<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    vec![
        "/Applications".into(),
        "/System/Applications".into(),
        "/System/Applications/Utilities".into(),
        "/Applications/Utilities".into(),
        home.join("Applications"),
        home.join("Applications/Chrome Apps.localized"),
        "/System/Library/CoreServices/Finder.app".into(),
    ]
}

/// What a `name` argument resolves to:
///
/// 0. an absolute path to an existing `.app` bundle (the `launch_path`
///    `list_apps` reports) is used as given;
/// 1. a bundle identifier LaunchServices knows resolves as
///    `AppLocator::BundleId`, so the launch path uses the live NSURL
///    (Cryptex-safe, see CodeRabbit #3);
/// 2. every name the bundles in the roots, one folder down and Finder ship
///    (file name, `CFBundleDisplayName` / `CFBundleName` and their
///    localizations) is ranked, in any case, accents and spaces as shipped.
///    A name that fits several apps equally well is refused with
///    suggestions, not guessed.
pub(crate) fn locate_by_name(name: &str) -> Result<AppLocator, NameMiss> {
    let as_path = std::path::Path::new(name.trim_end_matches('/'));
    if as_path.is_absolute() {
        return (as_path.extension().is_some_and(|ext| ext == "app") && as_path.is_dir())
            .then(|| AppLocator::Path(as_path.to_string_lossy().into_owned()))
            .ok_or(NameMiss {
                ambiguous: false,
                suggestions: Vec::new(),
            });
    }
    locate_in(name, &app_roots(), resolve_bundle_id_to_locator)
}

fn locate_in(
    name: &str,
    roots: &[std::path::PathBuf],
    bundle_id: impl FnOnce(&str) -> Option<AppLocator>,
) -> Result<AppLocator, NameMiss> {
    if let Some(locator) = bundle_id(name) {
        return Ok(locator);
    }
    names::find(name, roots, &names::preferred_languages())
        .map(|path| AppLocator::Path(path.to_string_lossy().into_owned()))
}

/// The refusal text for a name [`locate_by_name`] could not resolve.
pub(crate) fn name_miss_message(name: &str, miss: &NameMiss) -> String {
    let listed = miss.suggestions.join(", ");
    if miss.ambiguous {
        format!(
            "The name '{name}' matches several installed macOS apps: {listed}. Pass one of these names or a bundle_id."
        )
    } else if listed.is_empty() {
        format!("No installed macOS app found for name '{name}'.")
    } else {
        format!("No installed macOS app found for name '{name}'. Closest names: {listed}.")
    }
}

/// Read `CFBundleIdentifier` from an `.app` bundle's `Info.plist`.
fn bundle_id_for_app_path(app_path: &str) -> Option<String> {
    let path = std::path::Path::new(app_path).join("Contents/Info.plist");
    plist_string(&read_bundle_plist(&path)?, "CFBundleIdentifier")
}

/// Return all apps: running apps merged with installed-but-not-running apps.
///
/// Single flat array. Each entry carries:
///   * `running` (true for currently-live processes, false for installed-only),
///   * `pid` (live pid when running, `0` otherwise),
///   * `launch_path` (filesystem `.app` path when known, else `None`),
///   * `kind` (`"desktop"` on macOS).
pub fn list_all_apps() -> Vec<AppInfo> {
    // The running list comes from the process table (kernel truth). AppKit
    // supplies the all-policies state for installed apps that run as
    // accessories (#3060), kept only for pids the kernel still has, since
    // its cache can go stale in a long-lived daemon.
    let running = list_running_apps();
    let live: std::collections::HashSet<i32> = all_pids().into_iter().collect();
    let (_, mut running_states) = enumerate_running_apps();
    if !live.is_empty() {
        for entries in running_states.values_mut() {
            entries.retain(|(pid, _, _)| live.contains(pid));
        }
        running_states.retain(|_, entries| !entries.is_empty());
    }
    let installed = scan_installed_apps_cached();
    merge_app_lists(running, installed, &running_states)
}

/// Pure merge behind [`list_all_apps`] — extracted so the identity rules
/// are testable without a live NSWorkspace:
///
/// * standalone entries keep the `Regular`-only contract of
///   [`list_running_apps`] (helpers and UI agents stay out of the list);
/// * installed entries resolve `running` / `pid` / `active` against the
///   all-policies running-state map by bundle id and bundle path, so an installed `.app`
///   whose process runs as an accessory reports its live state instead
///   of the `pid = 0` scan defaults (#3060). Exact bundle paths distinguish
///   installed copies that share an identifier. Bundle-id-only fallback is
///   allowed only when the installed copy is unambiguous;
/// * installed entries already covered by a standalone running entry are
///   dropped — the standalone entry wins and is backfilled with the
///   `launch_path` / `last_used` the installed scan resolved.
pub(crate) fn merge_app_lists(
    mut running: Vec<AppInfo>,
    mut installed: Vec<AppInfo>,
    running_states: &RunningAppStates,
) -> Vec<AppInfo> {
    // Lookup: bundle_id → (launch_path, last_used) from the installed scan.
    let installed_by_bundle: std::collections::HashMap<String, (Option<String>, Option<String>)> =
        installed
            .iter()
            .filter_map(|a| {
                a.bundle_id
                    .clone()
                    .map(|b| (b, (a.launch_path.clone(), a.last_used.clone())))
            })
            .collect();
    // Backfill running entries with the launch_path the installed scan resolved.
    for app in running.iter_mut() {
        if let Some(bid) = &app.bundle_id {
            if let Some((path, last_used)) = installed_by_bundle.get(bid) {
                if app.launch_path.is_none() {
                    app.launch_path = path.clone();
                }
                if app.last_used.is_none() {
                    app.last_used = last_used.clone();
                }
            }
        }
    }

    let installed_bundle_counts = installed
        .iter()
        .filter_map(|app| app.bundle_id.clone())
        .fold(
            std::collections::HashMap::<String, usize>::new(),
            |mut counts, bundle| {
                *counts.entry(bundle).or_default() += 1;
                counts
            },
        );

    // Upgrade installed entries whose live process runs outside the Regular
    // list. Prefer the exact bundle path so duplicate debug/release copies do
    // not all inherit one process's live state.
    for app in installed.iter_mut() {
        let Some(bundle_id) = app.bundle_id.as_deref() else {
            continue;
        };
        let Some(candidates) = running_states.get(bundle_id) else {
            continue;
        };
        let exact = app.launch_path.as_deref().and_then(|installed_path| {
            candidates
                .iter()
                .find(|(_, _, live_path)| live_path.as_deref() == Some(installed_path))
        });
        let selected = exact.or_else(|| {
            (installed_bundle_counts.get(bundle_id) == Some(&1))
                .then(|| candidates.last())
                .flatten()
        });
        if let Some(&(pid, active, _)) = selected {
            app.running = true;
            app.pid = pid;
            app.active = active;
        }
    }

    let running_bundles: std::collections::HashSet<String> =
        running.iter().filter_map(|a| a.bundle_id.clone()).collect();

    // Remove apps already in running list.
    installed.retain(|a| {
        !a.bundle_id
            .as_ref()
            .is_some_and(|b| running_bundles.contains(b))
    });

    running.extend(installed);
    running
}

/// The app roots `scan_installed_apps` walks, in scan order.
fn installed_scan_roots() -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    vec![
        "/Applications".to_owned(),
        "/Applications/Utilities".to_owned(),
        "/System/Applications".to_owned(),
        "/System/Applications/Utilities".to_owned(),
        format!("{home}/Applications"),
    ]
}

/// How long a cached installed-app scan stays valid when the root
/// mtimes still match. The mtime key catches an install/uninstall
/// instantly (adding or removing a bundle touches its parent
/// directory); the TTL bounds drift in the per-bundle `last_used`
/// timestamps, which can change without any root directory noticing.
const INSTALLED_CACHE_TTL: Duration = Duration::from_secs(30);

/// Whether a cached scan may be served: the root-mtime key must match
/// and the entry must be younger than the TTL. Pure for unit tests.
fn installed_cache_is_fresh(
    cached_key: &[Option<std::time::SystemTime>],
    key: &[Option<std::time::SystemTime>],
    age: Duration,
) -> bool {
    cached_key == key && age < INSTALLED_CACHE_TTL
}

/// The mtime of each scan root (`None` for an unreadable root — two
/// `None`s compare equal, so a permanently missing root still caches).
fn installed_scan_key(roots: &[String]) -> Vec<Option<std::time::SystemTime>> {
    roots
        .iter()
        .map(|d| std::fs::metadata(d).and_then(|m| m.modified()).ok())
        .collect()
}

/// `scan_installed_apps`, memoized. The uncached scan reads every
/// bundle's Info.plist on every call — hundreds of file reads that
/// dominate `list_apps` latency (seconds under load) for an answer that
/// changes only when something is installed or removed.
struct InstalledCache {
    key: Vec<Option<std::time::SystemTime>>,
    at: std::time::Instant,
    apps: Vec<AppInfo>,
}

/// Serve from `cache` or refresh it via `scan`. The lock is held ACROSS
/// the scan — single-flight: concurrent misses on a cold or expired
/// cache block behind the one running scan and then serve its result,
/// instead of each running the expensive walk themselves. The freshness
/// check re-runs after the lock is acquired, so a waiter that queued
/// behind a refresh takes the fresh entry without scanning again.
/// Generic over `scan` so the single-flight contract is testable with a
/// counting closure.
fn cached_installed_scan(
    cache: &std::sync::Mutex<Option<InstalledCache>>,
    key: Vec<Option<std::time::SystemTime>>,
    scan: impl FnOnce() -> Vec<AppInfo>,
) -> Vec<AppInfo> {
    let mut guard = cache.lock().unwrap();
    if let Some(cached) = guard.as_ref() {
        if installed_cache_is_fresh(&cached.key, &key, cached.at.elapsed()) {
            return cached.apps.clone();
        }
    }
    let apps = scan();
    *guard = Some(InstalledCache {
        key,
        at: std::time::Instant::now(),
        apps: apps.clone(),
    });
    apps
}

fn scan_installed_apps_cached() -> Vec<AppInfo> {
    static CACHE: std::sync::Mutex<Option<InstalledCache>> = std::sync::Mutex::new(None);
    let key = installed_scan_key(&installed_scan_roots());
    cached_installed_scan(&CACHE, key, scan_installed_apps)
}

fn scan_installed_apps() -> Vec<AppInfo> {
    let mut result = Vec::new();
    for dir in installed_scan_roots() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("app") {
                continue;
            }
            let plist_path = path.join("Contents/Info.plist");
            if let Some(mut info) = read_app_plist(&plist_path) {
                info.launch_path = path.to_str().map(str::to_owned);
                info.kind = Some("desktop".to_owned());
                info.last_used = fs_last_used(&path);
                result.push(info);
            }
        }
    }
    result
}

/// Read the bundle's filesystem `mtime` and serialize as RFC3339.
/// Used as `last_used` heuristic — macOS doesn't reliably surface
/// LaunchServices' true "last launched" timestamp without entitlements,
/// so we approximate with whichever of `atime`/`mtime` the filesystem
/// preserves (mtime is the more portable of the two).
fn fs_last_used(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let duration = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    cua_driver_core::timestamp::unix_secs_to_rfc3339(duration.as_secs() as i64)
}

#[derive(Debug)]
enum BundlePlistRead {
    Parsed(CFDictionary),
    /// The file does not exist (`NotFound`) or is not a valid plist dictionary.
    AbsentOrInvalid,
    /// Reading the file failed with a non-`NotFound` I/O error (for example
    /// `EMFILE` under file-descriptor exhaustion).
    IoError,
}

fn read_bundle_plist_status(path: &std::path::Path) -> BundlePlistRead {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return BundlePlistRead::AbsentOrInvalid;
        }
        Err(_) => return BundlePlistRead::IoError,
    };
    let Ok((plist, _)) = create_with_data(CFData::from_buffer(&bytes), kCFPropertyListImmutable)
    else {
        return BundlePlistRead::AbsentOrInvalid;
    };
    match unsafe { CFType::wrap_under_create_rule(plist) }.downcast_into::<CFDictionary>() {
        Some(dict) => BundlePlistRead::Parsed(dict),
        None => BundlePlistRead::AbsentOrInvalid,
    }
}

fn read_bundle_plist(path: &std::path::Path) -> Option<CFDictionary> {
    match read_bundle_plist_status(path) {
        BundlePlistRead::Parsed(dict) => Some(dict),
        BundlePlistRead::AbsentOrInvalid | BundlePlistRead::IoError => None,
    }
}

fn plist_value(plist: &CFDictionary, key: &str) -> Option<CFType> {
    let key = CFString::new(key);
    let value = plist.find(key.as_concrete_TypeRef() as *const c_void)?;
    Some(unsafe { CFType::wrap_under_get_rule(*value) })
}

fn plist_string(plist: &CFDictionary, key: &str) -> Option<String> {
    let value = plist_value(plist, key)?.downcast::<CFString>()?;
    let value = value.to_string().trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn plist_flag(plist: &CFDictionary, key: &str) -> bool {
    let Some(value) = plist_value(plist, key) else {
        return false;
    };
    if let Some(value) = value.downcast::<CFBoolean>() {
        return bool::from(value);
    }
    if let Some(value) = value.downcast::<CFNumber>() {
        return unsafe { CFNumberIsFloatType(value.as_concrete_TypeRef()) == 0 }
            && value.to_i64() == Some(1);
    }
    value.downcast::<CFString>().is_some_and(|value| {
        let raw = value.to_string();
        let raw = raw.trim();
        raw == "1" || raw.eq_ignore_ascii_case("true")
    })
}

fn read_app_plist(plist_path: &std::path::Path) -> Option<AppInfo> {
    let plist = read_bundle_plist(plist_path)?;
    let bundle_id = plist_string(&plist, "CFBundleIdentifier")?;
    let name = plist_string(&plist, "CFBundleDisplayName")
        .or_else(|| plist_string(&plist, "CFBundleName"))
        .unwrap_or_else(|| {
            plist_path
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        });

    if name.is_empty() {
        return None;
    }

    Some(AppInfo {
        name,
        pid: 0,
        bundle_id: Some(bundle_id),
        running: false,
        active: false,
        launch_path: None,
        kind: None,
        last_used: None,
    })
}

/// Safety TTL for the cached frontmost process pid while `NSWorkspace`
/// activation, deactivation, hide, terminate, and session-switch observers are
/// registered.
const FRONTMOST_PID_CACHE_TTL: Duration = Duration::from_secs(10);

const FRONTMOST_PID_INVALIDATION_NOTIFICATIONS: &[&str] = &[
    "NSWorkspaceDidActivateApplicationNotification",
    "NSWorkspaceDidDeactivateApplicationNotification",
    "NSWorkspaceDidHideApplicationNotification",
    "NSWorkspaceDidTerminateApplicationNotification",
    "NSWorkspaceSessionDidBecomeActiveNotification",
    "NSWorkspaceSessionDidResignActiveNotification",
];

/// Subset of `FRONTMOST_PID_INVALIDATION_NOTIFICATIONS` that can alter window
/// existence, visibility, or session ownership. Focus activate/deactivate alone
/// never changes window PID ownership or bounds and therefore only clears
/// `frontmost_pid_cache`.
const WORKSPACE_WINDOW_INVALIDATION_NOTIFICATIONS: &[&str] = &[
    "NSWorkspaceDidHideApplicationNotification",
    "NSWorkspaceDidTerminateApplicationNotification",
    "NSWorkspaceSessionDidBecomeActiveNotification",
    "NSWorkspaceSessionDidResignActiveNotification",
];

struct FrontmostPidCache {
    /// Incremented on every notification, explicit invalidation, or live
    /// `None` probe so a concurrent `_SLPSGetFrontProcess` read started before
    /// the transition cannot write a stale pid back.
    generation: u64,
    entry: Option<(i32, Instant)>,
    observer_installed: bool,
}

impl FrontmostPidCache {
    const fn new() -> Self {
        Self {
            generation: 0,
            entry: None,
            observer_installed: false,
        }
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entry = None;
    }

    fn record_probe(&mut self, generation: u64, pid: Option<i32>, fetched_at: Instant) {
        if self.generation == generation && self.observer_installed {
            if let Some(pid) = pid {
                self.entry = Some((pid, fetched_at));
            } else {
                // Never cache `None`: clear any prior entry and bump
                // `generation` so a concurrent pre-`None` read cannot restore it.
                self.invalidate();
            }
        }
    }

    fn mark_observer_installed(&mut self) {
        if !self.observer_installed {
            self.observer_installed = true;
            self.invalidate();
        }
    }
}

fn frontmost_pid_cache() -> &'static Mutex<FrontmostPidCache> {
    static CACHE: Mutex<FrontmostPidCache> = Mutex::new(FrontmostPidCache::new());
    &CACHE
}

fn lock_frontmost_pid_cache(
    cache: &Mutex<FrontmostPidCache>,
) -> std::sync::MutexGuard<'_, FrontmostPidCache> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Immediately invalidate the cached frontmost process pid (called on
/// `NSWorkspace` activation/deactivation/hide/terminate/session notifications,
/// AX activation events, driver-initiated focus or activation changes, and
/// mutating input dispatch).
pub(crate) fn invalidate_frontmost_pid_cache() {
    lock_frontmost_pid_cache(frontmost_pid_cache()).invalidate();
}

#[cfg(test)]
pub(crate) fn frontmost_pid_cache_generation() -> u64 {
    lock_frontmost_pid_cache(frontmost_pid_cache()).generation
}

pub(crate) fn handle_workspace_invalidation_notification(name: &str) {
    invalidate_frontmost_pid_cache();
    crate::input::skylight::invalidate_primed_key_windows();
    if WORKSPACE_WINDOW_INVALIDATION_NOTIFICATIONS.contains(&name) {
        crate::windows::invalidate_window_description_cache();
    }
}

/// Register the process-wide `NSWorkspace` activation, deactivation, hide,
/// terminate, and session-switch observers once graphic access is available.
///
/// Returns `true` once the observers are installed. Subsequent calls return
/// after a single atomic `Once::is_completed` check with no IPC.
pub(crate) fn ensure_frontmost_pid_observer() -> bool {
    static INSTALL: Once = Once::new();
    if INSTALL.is_completed() {
        return true;
    }
    if !crate::session::has_graphic_access() {
        return false;
    }
    INSTALL.call_once(|| {
        use objc2_app_kit::NSWorkspace;
        use objc2_foundation::{NSNotification, NSOperationQueue, NSString};
        use std::ptr::NonNull;

        let queue = unsafe { NSOperationQueue::new() };
        unsafe { queue.setMaxConcurrentOperationCount(1) };
        let workspace_center = unsafe { NSWorkspace::sharedWorkspace().notificationCenter() };
        for &name in FRONTMOST_PID_INVALIDATION_NOTIFICATIONS {
            let ns_name = NSString::from_str(name);
            let block = block2::RcBlock::new(move |_note: NonNull<NSNotification>| {
                handle_workspace_invalidation_notification(name);
            });
            std::mem::forget(unsafe {
                workspace_center.addObserverForName_object_queue_usingBlock(
                    Some(&ns_name),
                    None,
                    Some(&queue),
                    &block,
                )
            });
        }
        // Mark installed only after every observer is registered so no
        // transition is missed between installation and the first cached read.
        lock_frontmost_pid_cache(frontmost_pid_cache()).mark_observer_installed();
        crate::input::skylight::invalidate_primed_key_windows();
    });
    true
}

fn frontmost_pid_cached_with<N, F>(
    cache: &Mutex<FrontmostPidCache>,
    ttl: Duration,
    now: N,
    probe: F,
) -> Option<i32>
where
    N: Fn() -> Instant,
    F: FnOnce() -> Option<i32>,
{
    let (generation, should_store) = {
        let guard = lock_frontmost_pid_cache(cache);
        if guard.observer_installed {
            let current = now();
            if let Some((pid, fetched_at)) = guard.entry {
                let age = current
                    .checked_duration_since(fetched_at)
                    .unwrap_or(Duration::ZERO);
                if age < ttl {
                    return Some(pid);
                }
            }
        }
        (guard.generation, guard.observer_installed)
    };
    let pid = probe();
    if should_store {
        let fetched_at = now();
        lock_frontmost_pid_cache(cache).record_probe(generation, pid, fetched_at);
    }
    pid
}

fn frontmost_pid_fresh_with<N, F>(cache: &Mutex<FrontmostPidCache>, now: N, probe: F) -> Option<i32>
where
    N: Fn() -> Instant,
    F: FnOnce() -> Option<i32>,
{
    let generation = lock_frontmost_pid_cache(cache).generation;
    let pid = probe();
    let fetched_at = now();
    lock_frontmost_pid_cache(cache).record_probe(generation, pid, fetched_at);
    pid
}

/// Return the pid of the process WindowServer has frontmost now. `None` if
/// there isn't one (rare — e.g. screensaver).
///
/// Backed by `_SLPSGetFrontProcess` rather than
/// `NSWorkspace.frontmostApplication` (which updates only on the main run loop,
/// #5045), served through a generation-guarded, event-invalidated cache (10 s
/// safety TTL) while `NSWorkspace` activation, deactivation, hide, terminate,
/// and session observers are registered on a private serial `NSOperationQueue`. Callers
/// polling or restoring focus immediately after an activation call
/// [`frontmost_pid_fresh`].
pub fn frontmost_pid() -> Option<i32> {
    ensure_frontmost_pid_observer();
    frontmost_pid_cached_with(
        frontmost_pid_cache(),
        FRONTMOST_PID_CACHE_TTL,
        Instant::now,
        crate::input::skylight::front_process_pid,
    )
}

/// Uncached read of WindowServer's frontmost process pid via
/// `_SLPSGetFrontProcess`, refreshing the cache if the observer is installed
/// and no invalidation occurred while the read was in flight.
pub(crate) fn frontmost_pid_fresh() -> Option<i32> {
    frontmost_pid_fresh_with(
        frontmost_pid_cache(),
        Instant::now,
        crate::input::skylight::front_process_pid,
    )
}

/// Activate the app with `pid` at the driver's request (see
/// `BackgroundMachine::note_activation`). Returns `true` if the app was
/// found and activate was attempted, unless the person stopped the agent.
pub fn activate_pid(pid: i32) -> bool {
    if cua_driver_core::desktop_state::check_abort().is_err() {
        return false;
    }
    cua_driver_core::desktop_state::desktop().note_activation();
    reactivate_app(pid)
}

/// Put the user's app `pid` back in front after a target took it. Not a
/// driver activation: the watcher that undoes the target's change keeps
/// running. Best effort: macOS may refuse an activation requested by a
/// background process.
pub fn reactivate_app(pid: i32) -> bool {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    crate::input::skylight::invalidate_primed_key_windows();
    let activated = unsafe {
        match NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            Some(app) => app.activateWithOptions(NSApplicationActivationOptions(0)),
            None => false,
        }
    };
    invalidate_frontmost_pid_cache();
    crate::input::skylight::invalidate_primed_key_windows();
    activated
}

/// Default capacity for per-process `(pid, start_stamp)` metadata LRU caches,
/// matching `ToolkitCache`.
const PROCESS_METADATA_CACHE_CAPACITY: usize = 128;

pub(crate) type ProcessStartStamp = (u64, u64);

struct CachedProcessMetadata<T> {
    stamp: ProcessStartStamp,
    value: T,
    last_used: u64,
}

/// Bounded LRU cache for per-process metadata keyed by `pid` and validated
/// against the kernel start stamp so PID reuse cannot inherit a stale entry.
pub(crate) struct ProcessMetadataCache<T> {
    capacity: usize,
    clock: u64,
    entries: std::collections::HashMap<i32, CachedProcessMetadata<T>>,
}

impl<T: Clone> ProcessMetadataCache<T> {
    pub(crate) fn new() -> Self {
        Self::with_capacity(PROCESS_METADATA_CACHE_CAPACITY)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            clock: 0,
            entries: std::collections::HashMap::new(),
        }
    }

    fn lookup(&mut self, pid: i32, stamp: ProcessStartStamp) -> Option<T> {
        let entry = self.entries.get_mut(&pid)?;
        if entry.stamp != stamp {
            self.entries.remove(&pid);
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry.value.clone())
    }

    fn remember(&mut self, pid: i32, stamp: ProcessStartStamp, value: T) {
        if self.capacity == 0 {
            return;
        }
        if !self.entries.contains_key(&pid) && self.entries.len() >= self.capacity {
            if let Some((&oldest_pid, _)) =
                self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
            {
                self.entries.remove(&oldest_pid);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            pid,
            CachedProcessMetadata {
                stamp,
                value,
                last_used: self.clock,
            },
        );
    }

    /// Look up `pid` by `(pid, read_stamp(pid))`, probing outside `cache` on a
    /// miss and storing the value only when `probe` yields `Some(_)` and the
    /// start stamp matches again afterward. When `read_stamp(pid)` returns
    /// `None`, bypasses the cache without storing (fail closed).
    pub(crate) fn get_or_probe(
        cache: &Mutex<Self>,
        pid: i32,
        read_stamp: impl Fn(i32) -> Option<ProcessStartStamp>,
        probe: impl FnOnce(i32) -> Option<T>,
    ) -> Option<T> {
        let Some(stamp) = read_stamp(pid) else {
            return probe(pid);
        };
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp)
        {
            return Some(hit);
        }
        let value = probe(pid)?;
        if read_stamp(pid) == Some(stamp) {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember(pid, stamp, value.clone());
        }
        Some(value)
    }
}

fn bundle_id_cache() -> &'static Mutex<ProcessMetadataCache<String>> {
    static CACHE: OnceLock<Mutex<ProcessMetadataCache<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ProcessMetadataCache::new()))
}

fn bundle_id_for_pid_live(pid: i32) -> Option<String> {
    use objc2_app_kit::NSRunningApplication;
    unsafe {
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let ns = app.bundleIdentifier()?;
        Some(ns.to_string())
    }
}

fn bundle_id_for_pid_cached_with(
    cache: &Mutex<ProcessMetadataCache<String>>,
    pid: i32,
    read_stamp: impl Fn(i32) -> Option<ProcessStartStamp>,
    probe: impl FnOnce(i32) -> Option<String>,
) -> Option<String> {
    ProcessMetadataCache::get_or_probe(cache, pid, read_stamp, probe)
}

/// Return the bundle identifier of the running process for `pid`, via
/// `NSRunningApplication.runningApplicationWithProcessIdentifier(pid)?.bundleIdentifier`.
///
/// Positive bundle identifiers are cached in a bounded LRU map keyed by
/// `(pid, process_start_stamp)`. `None` results are never cached so a process
/// queried before LaunchServices check-in (or during a transient lookup miss)
/// is re-checked on the next call, and calls whose start stamp cannot be read
/// or changes mid-probe bypass the cache.
///
/// Returns `None` when:
/// - the pid is unknown to NSWorkspace (non-AppKit processes, e.g. raw
///   command-line tools)
/// - the running app exposes no bundle id (rare: unbundled `.app`-less
///   processes).
///
/// Used by [`crate::terminal::is_terminal_pid`] to route `type_text` past
/// the AX path when the target window belongs to a terminal emulator.
pub fn bundle_id_for_pid(pid: i32) -> Option<String> {
    bundle_id_for_pid_cached_with(
        bundle_id_cache(),
        pid,
        crate::ax::enablement::process_start_stamp,
        bundle_id_for_pid_live,
    )
}

/// The `.app` bundle path of the running process `pid`, if it has one.
pub fn bundle_path_for_pid(pid: i32) -> Option<std::path::PathBuf> {
    use objc2_app_kit::NSRunningApplication;
    unsafe {
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let path = app.bundleURL()?.path()?;
        Some(std::path::PathBuf::from(path.to_string()))
    }
}

/// Return the localized application name for a running process by PID: the
/// command name `ps -p {pid} -o comm=` prints, without its path.
/// Returns `None` if the PID is unknown or the command fails.
pub fn get_app_name_for_pid(pid: i32) -> Option<String> {
    let raw = process_command(pid)?;
    // Strip path prefix: "/Applications/Safari.app/Contents/MacOS/Safari" → "Safari"
    Some(
        std::path::Path::new(&raw)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&raw)
            .to_string(),
    )
}

/// What `ps -p {pid} -o comm=` prints for `pid`, trimmed; `None` when it prints
/// nothing.
///
/// `comm` is the process's argv[0]. Read it in-process for the user's own
/// processes, which is every app the driver targets, instead of spawning ps on
/// each call; only processes whose arguments the kernel withholds (another
/// user's) still ask the setuid ps.
pub(crate) fn process_command(pid: i32) -> Option<String> {
    let raw = match process_argv0(pid) {
        Some(argv0) => argv0.trim().to_string(),
        None => {
            let out = Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "comm="])
                .output()
                .ok()?;
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    };
    (!raw.is_empty()).then_some(raw)
}

/// The name `[list_running_apps]` gives `pid` when it lists it, read from that
/// process's own bundle; `None` when the process is not in an app bundle with a
/// name and identifier, so it cannot be listed. A `Some` does not mean the pid
/// is listed: the listing also filters background bundles and windowless
/// processes outside the app directories.
pub(crate) fn bundle_name_for_pid(pid: i32) -> Option<String> {
    let exec_path = path_of_pid(pid)?;
    let app_path = bundle_root_of_executable(&exec_path)?;
    let plist = format!("{app_path}/Contents/Info.plist");
    read_app_plist(std::path::Path::new(&plist)).map(|info| info.name)
}

/// Maximum entries retained in the `(pid, start_stamp)` bundle-names LRU cache.
const BUNDLE_NAMES_CACHE_CAPACITY: usize = 2048;

fn bundle_names_cache() -> &'static Mutex<ProcessMetadataCache<Vec<String>>> {
    static CACHE: OnceLock<Mutex<ProcessMetadataCache<Vec<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ProcessMetadataCache::with_capacity(
            BUNDLE_NAMES_CACHE_CAPACITY,
        ))
    })
}

/// Outcome of probing [`bundle_names_for_pid`] on a cache miss.
enum BundleNamesProbe {
    /// Complete positive lookup eligible for caching.
    Cacheable(Vec<String>),
    /// Partial lookup (such as the `.app` stem after a transient `Info.plist`
    /// I/O error): return to the caller without storing in the cache.
    Uncacheable(Vec<String>),
    /// Unbundled or missing process: return empty without storing.
    Missing,
}

fn bundle_names_for_pid_live(pid: i32) -> BundleNamesProbe {
    let Some(path) = path_of_pid(pid) else {
        return BundleNamesProbe::Missing;
    };
    let Some(app_path) = bundle_root_of_executable(&path) else {
        return BundleNamesProbe::Missing;
    };
    let (names, cacheable) = bundle_names_with_plist_status(app_path, read_bundle_plist_status);
    if names.is_empty() {
        BundleNamesProbe::Missing
    } else if cacheable {
        BundleNamesProbe::Cacheable(names)
    } else {
        BundleNamesProbe::Uncacheable(names)
    }
}

fn bundle_names_for_pid_cached_with(
    cache: &Mutex<ProcessMetadataCache<Vec<String>>>,
    pid: i32,
    read_stamp: impl Fn(i32) -> Option<ProcessStartStamp>,
    probe: impl FnOnce(i32) -> BundleNamesProbe,
) -> Vec<String> {
    if pid <= 0 {
        return Vec::new();
    }
    let mut uncacheable: Option<Vec<String>> = None;
    let cached =
        ProcessMetadataCache::get_or_probe(cache, pid, read_stamp, |pid| match probe(pid) {
            BundleNamesProbe::Cacheable(names) if !names.is_empty() => Some(names),
            BundleNamesProbe::Cacheable(_) | BundleNamesProbe::Missing => None,
            BundleNamesProbe::Uncacheable(names) => {
                uncacheable = Some(names);
                None
            }
        });
    cached.or(uncacheable).unwrap_or_default()
}

/// The names `pid`'s bundle has before localization: its `.app` file name and
/// the display, bundle and executable names in its Info.plist. WindowServer
/// names a window's owner in the system language (`计算器` on a Chinese Mac),
/// while these stay the names `list_apps` and `launch_app` report
/// (`Calculator`). Empty when the process is not in an app bundle.
///
/// Complete positive bundle-name lists are cached in a bounded LRU map
/// ([`BUNDLE_NAMES_CACHE_CAPACITY`]) keyed by `(pid, process_start_stamp)` so
/// repeated `list_windows(app=...)` calls do not reparse `Info.plist` from
/// disk while PID reuse cannot return stale names. Missing/unbundled results
/// and partial results returned after a transient `Info.plist` I/O error are
/// never cached (so transient failures or pre-`exec` wrappers like `xpcproxy`
/// are re-checked), and calls whose start stamp cannot be read or changes
/// mid-probe bypass the cache.
pub(crate) fn bundle_names_for_pid(pid: i32) -> Vec<String> {
    bundle_names_for_pid_cached_with(
        bundle_names_cache(),
        pid,
        crate::ax::enablement::process_start_stamp,
        bundle_names_for_pid_live,
    )
}

fn bundle_names_with_plist_status(
    app_path: &str,
    read_plist: impl FnOnce(&std::path::Path) -> BundlePlistRead,
) -> (Vec<String>, bool) {
    let app_path = std::path::Path::new(app_path);
    let mut names: Vec<String> = app_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .into_iter()
        .collect();
    let cacheable = match read_plist(&app_path.join("Contents/Info.plist")) {
        BundlePlistRead::Parsed(info) => {
            for key in ["CFBundleDisplayName", "CFBundleName", "CFBundleExecutable"] {
                names.extend(plist_string(&info, key));
            }
            true
        }
        BundlePlistRead::AbsentOrInvalid => true,
        BundlePlistRead::IoError => false,
    };
    let mut seen = std::collections::HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    (names, cacheable)
}

#[cfg(test)]
fn bundle_names_at(app_path: &str) -> Vec<String> {
    bundle_names_with_plist_status(app_path, read_bundle_plist_status).0
}

/// `argv[0]` of `pid` from `KERN_PROCARGS2`, or `None` when the kernel does
/// not return the process's arguments to this user.
fn process_argv0(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query with a null buffer, on a stack MIB of length 3.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < std::mem::size_of::<libc::c_int>()
    {
        return None;
    }
    let mut buffer = vec![0_u8; size];
    // SAFETY: `buffer` holds `size` writable bytes and `size` reports its length.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    parse_procargs2_argv0(&buffer[..size.min(buffer.len())])
}

/// `KERN_PROCARGS2` is `argc`, the executable path, NUL padding, then the
/// NUL-terminated arguments.
fn parse_procargs2_argv0(buffer: &[u8]) -> Option<String> {
    let argc_len = std::mem::size_of::<libc::c_int>();
    let argc = libc::c_int::from_ne_bytes(buffer.get(..argc_len)?.try_into().ok()?);
    if argc < 1 {
        return None;
    }
    let rest = &buffer[argc_len..];
    let after_path = &rest[rest.iter().position(|byte| *byte == 0)?..];
    let start = after_path.iter().position(|byte| *byte != 0)?;
    let argv = &after_path[start..];
    let end = argv
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(argv.len());
    Some(String::from_utf8_lossy(&argv[..end]).into_owned())
}

#[cfg(test)]
mod plist_tests {
    use super::{
        bundle_id_for_app_path, bundle_names_at, is_background_bundle, read_app_plist,
        read_bundle_plist,
    };
    use core_foundation::{
        base::TCFType,
        propertylist::{create_data, kCFPropertyListBinaryFormat_v1_0},
    };

    fn write_plist(root: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = root.join("Fixture.app/Contents/Info.plist");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(r#"<?xml version="1.0"?><plist version="1.0">{body}</plist>"#),
        )
        .unwrap();
        path
    }

    #[test]
    fn xml_and_binary_bundle_metadata_match() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_plist(
            temp.path(),
            r#"<dict>
<key>CFBundleIdentifier</key><string> com.trycua.test </string>
<key>CFBundleDisplayName</key><string> 测试 &amp; App </string>
<key>CFBundleName</key><string>Fallback</string>
<key>LSBackgroundOnly</key><true/>
</dict>"#,
        );
        let dictionary = read_bundle_plist(&path).unwrap();
        let binary =
            create_data(dictionary.as_CFTypeRef(), kCFPropertyListBinaryFormat_v1_0).unwrap();

        for bytes in [std::fs::read(&path).unwrap(), binary.bytes().to_vec()] {
            std::fs::write(&path, bytes).unwrap();
            let app = read_app_plist(&path).unwrap();
            assert_eq!(app.name, "测试 & App");
            assert_eq!(app.bundle_id.as_deref(), Some("com.trycua.test"));
            assert_eq!(app.pid, 0);
            assert!(!app.running && !app.active);
            assert!(app.launch_path.is_none() && app.kind.is_none() && app.last_used.is_none());
            let bundle = path.parent().unwrap().parent().unwrap().to_str().unwrap();
            assert_eq!(bundle_id_for_app_path(bundle), app.bundle_id);
            assert!(is_background_bundle(bundle));
        }
    }

    #[test]
    fn bundle_names_fall_back_and_metadata_is_reread() {
        let temp = tempfile::tempdir().unwrap();
        for (display, name, expected) in [
            ("Display", "Bundle", "Display"),
            (" \n ", " Bundle ", "Bundle"),
            ("", "", "Fixture"),
        ] {
            let path = write_plist(
                temp.path(),
                &format!(
                    "<dict><key>CFBundleIdentifier</key><string>com.test</string>\
                     <key>CFBundleDisplayName</key><string>{display}</string>\
                     <key>CFBundleName</key><string>{name}</string></dict>"
                ),
            );
            assert_eq!(read_app_plist(&path).unwrap().name, expected);
        }
        let path = write_plist(
            temp.path(),
            "<dict><key>CFBundleIdentifier</key><string>com.changed</string></dict>",
        );
        let app = read_app_plist(&path).unwrap();
        assert_eq!(app.bundle_id.as_deref(), Some("com.changed"));
        assert_eq!(app.name, "Fixture");
    }

    #[test]
    fn bundle_names_are_the_unlocalized_file_plist_and_executable_names() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_plist(
            temp.path(),
            "<dict><key>CFBundleIdentifier</key><string>com.apple.calculator</string>\
             <key>CFBundleName</key><string>Calculator</string>\
             <key>CFBundleExecutable</key><string>CalculatorBin</string></dict>",
        );
        let app = path.parent().unwrap().parent().unwrap();
        assert_eq!(
            bundle_names_at(app.to_str().unwrap()),
            ["Fixture", "Calculator", "CalculatorBin"]
        );
        assert_eq!(
            bundle_names_at(temp.path().join("Missing.app").to_str().unwrap()),
            ["Missing"]
        );
    }

    #[test]
    fn background_flags_accept_boolean_number_and_string_forms() {
        let temp = tempfile::tempdir().unwrap();
        for key in ["LSUIElement", "LSBackgroundOnly"] {
            for (value, expected) in [
                ("<true/>", true),
                ("<integer>1</integer>", true),
                ("<string> 1 </string>", true),
                ("<string> TrUe </string>", true),
                ("<false/>", false),
                ("<integer>0</integer>", false),
                ("<integer>2</integer>", false),
                ("<real>1.0</real>", false),
                ("<real>1.5</real>", false),
                ("<string>false</string>", false),
                ("<array/>", false),
                ("<array><string>item</string></array>", false),
                ("<dict/>", false),
            ] {
                let path = write_plist(
                    temp.path(),
                    &format!("<dict><key>{key}</key>{value}</dict>"),
                );
                let bundle = path.parent().unwrap().parent().unwrap().to_str().unwrap();
                assert_eq!(is_background_bundle(bundle), expected, "{key}: {value}");
            }
        }
    }

    #[test]
    fn invalid_bundle_metadata_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        for body in [
            "<dict/>",
            "<dict><key>CFBundleIdentifier</key><string> </string></dict>",
            "<dict><key>CFBundleIdentifier</key><integer>1</integer></dict>",
            "<array/>",
            "invalid plist",
        ] {
            let path = write_plist(temp.path(), body);
            let bundle = path.parent().unwrap().parent().unwrap().to_str().unwrap();
            assert!(read_app_plist(&path).is_none(), "{body}");
            assert!(bundle_id_for_app_path(bundle).is_none(), "{body}");
            assert!(!is_background_bundle(bundle), "{body}");
        }
        let missing = temp.path().join("Missing.app/Contents/Info.plist");
        assert!(read_app_plist(&missing).is_none());
        assert!(!is_background_bundle(
            missing
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_str()
                .unwrap()
        ));

        let path = write_plist(
            temp.path(),
            "<dict><key>CFBundleIdentifier</key><string>com.test</string>\
             <key>CFBundleDisplayName</key><array/>\
             <key>CFBundleName</key><integer>42</integer></dict>",
        );
        assert_eq!(read_app_plist(&path).unwrap().name, "Fixture");
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn procargs2_argv0_skips_the_executable_path_and_padding() {
        let mut buffer = 2_i32.to_ne_bytes().to_vec();
        buffer
            .extend_from_slice(b"/Applications/Brave Browser.app/Contents/MacOS/Brave Browser    ");
        buffer.extend_from_slice(b"Brave Browser Helper (Renderer) --type=renderer ");
        assert_eq!(
            super::parse_procargs2_argv0(&buffer).as_deref(),
            Some("Brave Browser Helper (Renderer)")
        );
        assert_eq!(super::parse_procargs2_argv0(&0_i32.to_ne_bytes()), None);
        assert_eq!(super::parse_procargs2_argv0(&[1, 0]), None);
    }

    #[test]
    fn app_name_matches_ps_for_this_process() {
        let pid = std::process::id() as i32;
        let out = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .expect("ps runs");
        let comm = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let expected = std::path::Path::new(&comm)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&comm)
            .to_string();
        assert_eq!(super::get_app_name_for_pid(pid), Some(expected));
    }
    use super::{
        all_pids, bundle_root_of_executable, bundles_chromium_runtime,
        executable_bundles_chromium_runtime, finder_folder_handoff, merge_app_lists, path_of_pid,
        running_apps_from_processes, AppInfo,
    };
    use std::collections::HashSet;

    fn app(name: &str, pid: i32, bundle: Option<&str>, running: bool) -> AppInfo {
        AppInfo {
            name: name.to_owned(),
            pid,
            bundle_id: bundle.map(str::to_owned),
            running,
            active: false,
            launch_path: None,
            kind: None,
            last_used: None,
        }
    }

    fn states(pairs: &[(&str, i32, bool, Option<&str>)]) -> super::RunningAppStates {
        pairs.iter().fold(
            super::RunningAppStates::new(),
            |mut states, (bundle, pid, active, path)| {
                states.entry((*bundle).to_owned()).or_default().push((
                    *pid,
                    *active,
                    path.map(str::to_owned),
                ));
                states
            },
        )
    }

    #[test]
    fn locate_by_name_accepts_absolute_app_bundle_path() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Zz Path Only Fixture.app");
        std::fs::create_dir(&bundle).unwrap();
        let expected = bundle.to_string_lossy().into_owned();
        assert!(matches!(
            super::locate_by_name(&expected),
            Ok(super::AppLocator::Path(p)) if p == expected
        ));
        // A trailing slash (as shells and Finder add) resolves to the same bundle.
        assert!(matches!(
            super::locate_by_name(&format!("{expected}/")),
            Ok(super::AppLocator::Path(p)) if p == expected
        ));
        // A missing bundle is still "not installed".
        let missing = dir
            .path()
            .join("Missing.app")
            .to_string_lossy()
            .into_owned();
        assert!(super::locate_by_name(&missing).is_err());
    }

    #[test]
    fn chromium_runtimes_are_recognised_by_the_framework_in_their_bundle() {
        assert!(!bundles_chromium_runtime(std::process::id() as i32));
        let root =
            std::env::temp_dir().join(format!("cua-chromium-runtime-shape-{}", std::process::id()));
        for (i, framework) in [
            "Chromium Embedded Framework.framework",
            "Electron Framework.framework",
            "MSWebView2.framework",
        ]
        .into_iter()
        .enumerate()
        {
            let app = root.join(format!("Fake{i}.app"));
            let exe = app.join("Contents/MacOS/Fake");
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            assert!(!executable_bundles_chromium_runtime(exe.to_str().unwrap()));
            std::fs::create_dir_all(app.join("Contents/Frameworks").join(framework)).unwrap();
            assert!(
                executable_bundles_chromium_runtime(exe.to_str().unwrap()),
                "{framework}"
            );
        }
        let native_app = root.join("Native.app");
        let native_exe = native_app.join("Contents/MacOS/Native");
        std::fs::create_dir_all(native_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(native_app.join("Contents/Frameworks/Sparkle.framework")).unwrap();
        assert!(!executable_bundles_chromium_runtime(
            native_exe.to_str().unwrap()
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn installed_app_running_as_accessory_reports_live_state() {
        // The #3060 shape: CuaDriver.app ships LSUIElement=true, so its live
        // process runs as Accessory and never enters the Regular list.
        let mut entry = app("Cua Driver", 0, Some("com.trycua.driver"), false);
        entry.launch_path = Some("/Applications/CuaDriver.app".to_owned());
        let merged = merge_app_lists(
            vec![],
            vec![entry],
            &states(&[(
                "com.trycua.driver",
                31438,
                false,
                Some("/Applications/CuaDriver.app"),
            )]),
        );
        assert_eq!(merged.len(), 1);
        assert!(merged[0].running);
        assert_eq!(merged[0].pid, 31438);
        // The upgrade must not clobber the fields the installed scan owns.
        assert_eq!(
            merged[0].launch_path.as_deref(),
            Some("/Applications/CuaDriver.app")
        );
    }

    #[test]
    fn installed_app_not_running_keeps_scan_defaults() {
        let merged = merge_app_lists(
            vec![],
            vec![app("TextEdit", 0, Some("com.apple.TextEdit"), false)],
            &states(&[]),
        );
        assert_eq!(merged.len(), 1);
        assert!(!merged[0].running);
        assert_eq!(merged[0].pid, 0);
    }

    #[test]
    fn regular_running_app_wins_over_installed_entry() {
        let running = vec![app("Safari", 100, Some("com.apple.Safari"), true)];
        let installed = vec![{
            let mut entry = app("Safari", 0, Some("com.apple.Safari"), false);
            entry.launch_path = Some("/Applications/Safari.app".to_owned());
            entry
        }];
        let merged = merge_app_lists(
            running,
            installed,
            &states(&[(
                "com.apple.Safari",
                100,
                true,
                Some("/Applications/Safari.app"),
            )]),
        );
        assert_eq!(merged.len(), 1);
        assert!(merged[0].running);
        assert_eq!(merged[0].pid, 100);
        assert_eq!(
            merged[0].launch_path.as_deref(),
            Some("/Applications/Safari.app")
        );
    }

    #[test]
    fn accessory_process_without_installed_bundle_adds_no_entry() {
        // A background helper with a bundle id but no installed .app must not
        // materialize a row just because it appears in the states map.
        let merged = merge_app_lists(
            vec![],
            vec![],
            &states(&[("dev.helper.agent", 9, false, None)]),
        );
        assert!(merged.is_empty());
    }

    #[test]
    fn duplicate_bundle_ids_upgrade_only_the_live_bundle_path() {
        let mut release = app("Cua Driver", 0, Some("com.trycua.driver"), false);
        release.launch_path = Some("/Applications/CuaDriver.app".to_owned());
        let mut debug = app("Cua Driver", 0, Some("com.trycua.driver"), false);
        debug.launch_path = Some("/Users/test/CuaDriver.app".to_owned());

        let merged = merge_app_lists(
            vec![],
            vec![release, debug],
            &states(&[(
                "com.trycua.driver",
                42,
                false,
                Some("/Users/test/CuaDriver.app"),
            )]),
        );

        assert!(!merged[0].running);
        assert_eq!(merged[0].pid, 0);
        assert!(merged[1].running);
        assert_eq!(merged[1].pid, 42);
    }

    #[test]
    fn a_file_name_another_app_also_shows_is_refused_not_guessed() {
        let root = tempfile::tempdir().unwrap();
        for (file, id, display) in [
            ("Notes.app", "com.example.notes", ""),
            ("Jot.app", "com.example.jot", "Notes"),
        ] {
            let contents = root.path().join(file).join("Contents");
            std::fs::create_dir_all(&contents).unwrap();
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{id}</string>
<key>CFBundleDisplayName</key><string>{display}</string>
</dict></plist>"#
                ),
            )
            .unwrap();
        }
        let roots = [root.path().to_path_buf()];
        let miss = super::locate_in("Notes", &roots, |_| None).err().unwrap();
        assert!(miss.ambiguous);
        assert!(super::locate_in("Notes.app", &roots, |_| None).is_err());
    }

    #[test]
    fn a_known_bundle_id_wins_over_a_name_it_starts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("com.example.notes Helper.app")).unwrap();
        let roots = [root.path().to_path_buf()];
        let known = |id: &str| {
            (id == "com.example.notes").then(|| super::AppLocator::BundleId(id.to_owned()))
        };
        assert!(matches!(
            super::locate_in("com.example.notes", &roots, known),
            Ok(super::AppLocator::BundleId(id)) if id == "com.example.notes"
        ));
    }

    #[test]
    fn finder_is_located_by_name_outside_the_app_roots() {
        let (_, bundle_id) = super::locate_by_name("Finder")
            .expect("Finder ships with every macOS")
            .app_ref_and_bundle_id();
        assert_eq!(bundle_id.as_deref(), Some("com.apple.finder"));
    }

    #[test]
    fn finder_folder_handoff_is_narrowly_selected() {
        let folder = std::env::temp_dir().to_string_lossy().into_owned();

        assert!(finder_folder_handoff(
            "com.apple.finder",
            std::slice::from_ref(&folder)
        ));
        assert!(!finder_folder_handoff("com.apple.TextEdit", &[folder]));
        assert!(!finder_folder_handoff(
            "com.apple.finder",
            &["https://example.com".to_owned()]
        ));
    }

    /// Write a minimal `.app` bundle under `root` and return its executable
    /// path. Nothing is executed: the classifier only reads the bundle's
    /// Info.plist, so no process, window, or LaunchServices record appears.
    fn synthetic_bundle(root: &std::path::Path, name: &str, extra_plist: &str) -> String {
        let bundle = root.join(format!("{name}.app"));
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("create bundle");
        std::fs::write(
            bundle.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.trycua.test.{name}</string>
<key>CFBundleName</key><string>{name}</string>
<key>CFBundleExecutable</key><string>{name}</string>
{extra_plist}
</dict></plist>
"#
            ),
        )
        .expect("write Info.plist");
        macos.join(name).to_str().expect("utf-8 path").to_owned()
    }

    fn pid_of(apps: &[AppInfo], name: &str) -> Option<i32> {
        let bundle_id = format!("com.trycua.test.{name}");
        apps.iter()
            .find(|app| app.bundle_id.as_deref() == Some(bundle_id.as_str()))
            .map(|app| app.pid)
    }

    /// The regression this file exists for: the running list is derived from
    /// the process-table snapshot it is given, never from a cache, so an app
    /// appears with the pid that snapshot holds and disappears as soon as a
    /// snapshot no longer holds it (the stale-pid bug).
    #[test]
    fn running_apps_follow_the_process_snapshot() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = format!("{}/", temp.path().display());
        let regular = synthetic_bundle(temp.path(), "CuaAppProbe", "");
        let roots = [root];
        let nothing = HashSet::new();

        let launched = [(4242, regular.clone()), (4243, "/usr/bin/ssh".to_owned())];
        let apps = running_apps_from_processes(&launched, None, &nothing, &roots);
        assert_eq!(pid_of(&apps, "CuaAppProbe"), Some(4242));
        assert_eq!(
            apps.len(),
            1,
            "a non-bundled process is not an app: {apps:?}"
        );
        assert!(!apps[0].active);

        let exited = [(4243, "/usr/bin/ssh".to_owned())];
        let apps = running_apps_from_processes(&exited, None, &nothing, &roots);
        assert_eq!(
            pid_of(&apps, "CuaAppProbe"),
            None,
            "an app missing from the snapshot must not be reported (stale pid)"
        );
    }

    /// A bundle with no windowed process is one entry: the frontmost pid when
    /// it belongs to the bundle, otherwise the lowest (parent) pid. Every
    /// reported pid is one the snapshot holds.
    #[test]
    fn windowless_bundle_is_one_entry_preferring_the_front_pid() {
        let temp = tempfile::tempdir().expect("temp dir");
        let exe = synthetic_bundle(temp.path(), "CuaMulti", "");
        let roots = [format!("{}/", temp.path().display())];
        let nothing = HashSet::new();
        let processes = [(900, exe.clone()), (700, exe.clone()), (800, exe)];

        let apps = running_apps_from_processes(&processes, None, &nothing, &roots);
        assert_eq!(apps.len(), 1, "{apps:?}");
        assert_eq!((apps[0].pid, apps[0].active), (700, false));

        let apps = running_apps_from_processes(&processes, Some(800), &nothing, &roots);
        assert_eq!(apps.len(), 1, "{apps:?}");
        assert_eq!((apps[0].pid, apps[0].active), (800, true));

        let apps = running_apps_from_processes(&processes, Some(1), &nothing, &roots);
        assert_eq!(apps.len(), 1, "{apps:?}");
        assert_eq!((apps[0].pid, apps[0].active), (700, false));
    }

    /// Two windowed instances of one bundle are two apps, as NSWorkspace
    /// reports them. A frontmost second instance must not hide the first
    /// (the E2E fixture vs. foreground-sentinel regression: both are
    /// CuaTestHarness.Electron.app, the sentinel is frontmost).
    #[test]
    fn every_windowed_instance_of_a_bundle_is_listed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let exe = synthetic_bundle(temp.path(), "CuaTwin", "");
        // Outside the app roots, so only windowed processes qualify.
        let roots = ["/nonexistent-app-root/".to_owned()];
        let windowed: HashSet<i32> = [700, 800].into_iter().collect();
        let processes = [(700, exe.clone()), (800, exe.clone()), (900, exe)];

        let apps = running_apps_from_processes(&processes, Some(800), &windowed, &roots);
        let listed: Vec<(i32, bool)> = apps.iter().map(|a| (a.pid, a.active)).collect();
        assert_eq!(listed, vec![(700, false), (800, true)], "{apps:?}");
    }

    /// Agent and background bundles are never apps; a bundle outside the app
    /// directories counts only once it owns a window.
    #[test]
    fn background_and_windowless_system_bundles_are_filtered() {
        let temp = tempfile::tempdir().expect("temp dir");
        let agent = synthetic_bundle(temp.path(), "CuaAgent", "<key>LSUIElement</key><true/>");
        let background = synthetic_bundle(
            temp.path(),
            "CuaBackground",
            "<key>LSBackgroundOnly</key><string>1</string>",
        );
        let service = synthetic_bundle(temp.path(), "CuaService", "");
        let processes = [(10, agent), (11, background), (12, service)];
        let in_roots = [format!("{}/", temp.path().display())];

        let apps = running_apps_from_processes(&processes, None, &HashSet::new(), &in_roots);
        assert_eq!(
            apps.iter().map(|app| app.pid).collect::<Vec<_>>(),
            vec![12],
            "agent and background-only bundles must be filtered: {apps:?}"
        );

        let elsewhere = ["/Applications/".to_owned()];
        let apps = running_apps_from_processes(&processes, None, &HashSet::new(), &elsewhere);
        assert!(
            apps.is_empty(),
            "windowless system bundle admitted: {apps:?}"
        );
        let apps = running_apps_from_processes(&processes, None, &HashSet::from([12]), &elsewhere);
        assert_eq!(pid_of(&apps, "CuaService"), Some(12));
    }

    /// The process-table readers see this very process at its own path. This
    /// reads only the kernel's record of the test process: no window server,
    /// no LaunchServices, no other application.
    #[test]
    fn process_table_reports_this_process() {
        let own = std::process::id() as i32;
        assert!(all_pids().contains(&own));
        let path = path_of_pid(own).expect("own executable path");
        let expected = std::fs::canonicalize(std::env::current_exe().expect("current exe"))
            .expect("canonical exe");
        assert_eq!(std::path::Path::new(&path), expected);
    }

    #[test]
    fn bundle_root_takes_the_innermost_bundle() {
        assert_eq!(
            bundle_root_of_executable(
                "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
            ),
            Some("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper.app")
        );
        assert_eq!(
            bundle_root_of_executable("/Applications/Blender.app/Contents/MacOS/Blender"),
            Some("/Applications/Blender.app")
        );
        assert_eq!(bundle_root_of_executable("/usr/bin/ssh"), None);
    }

    /// Concurrent misses on a cold cache must run exactly one scan
    /// (single-flight): the lock is held across the refresh, so racers
    /// queue behind it and serve the fresh entry. The previous shape —
    /// lock released before scanning — let every racer run the
    /// expensive walk; under this test that reports 8 scans, not 1
    /// (verified by mutating the implementation back).
    #[test]
    fn concurrent_cold_misses_scan_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let cache: Arc<Mutex<Option<super::InstalledCache>>> = Arc::new(Mutex::new(None));
        let scans = Arc::new(AtomicUsize::new(0));
        let key: Vec<Option<std::time::SystemTime>> = vec![Some(std::time::SystemTime::UNIX_EPOCH)];
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let scans = scans.clone();
            let key = key.clone();
            handles.push(std::thread::spawn(move || {
                super::cached_installed_scan(&cache, key, || {
                    scans.fetch_add(1, Ordering::SeqCst);
                    // Widen the race window: a non-single-flight
                    // implementation lets every racer enter here.
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    Vec::new()
                })
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            scans.load(Ordering::SeqCst),
            1,
            "cold cache scanned more than once"
        );
    }

    #[test]
    fn frontmost_pid_cache_hits_expires_invalidates_and_guards_generation() {
        use std::cell::Cell;
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        for name in [
            "NSWorkspaceDidActivateApplicationNotification",
            "NSWorkspaceDidDeactivateApplicationNotification",
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "NSWorkspaceSessionDidResignActiveNotification",
        ] {
            assert!(
                super::FRONTMOST_PID_INVALIDATION_NOTIFICATIONS.contains(&name),
                "{name}"
            );
        }
        assert_eq!(super::FRONTMOST_PID_CACHE_TTL, Duration::from_secs(10));

        let cache = Mutex::new(super::FrontmostPidCache::new());
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let probes = Cell::new(0u32);
        let ttl = super::FRONTMOST_PID_CACHE_TTL;

        // Before observer installation, every read probes live and does not cache.
        for _ in 0..2 {
            assert_eq!(
                super::frontmost_pid_cached_with(
                    &cache,
                    ttl,
                    || clock.get(),
                    || {
                        probes.set(probes.get() + 1);
                        Some(42)
                    },
                ),
                Some(42)
            );
        }
        assert_eq!(probes.get(), 2);

        // Once installed, positive reads cache and hit within TTL.
        super::lock_frontmost_pid_cache(&cache).mark_observer_installed();
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    Some(42)
                },
            ),
            Some(42)
        );
        clock.set(t0 + Duration::from_secs(9));
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || panic!("frontmost_pid cache must hit within TTL"),
            ),
            Some(42)
        );
        assert_eq!(probes.get(), 3);

        // Invalidation clears the entry and forces a live probe.
        super::lock_frontmost_pid_cache(&cache).invalidate();
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    Some(77)
                },
            ),
            Some(77)
        );
        assert_eq!(probes.get(), 4);

        // Concurrent invalidation during an in-flight probe blocks stale writeback.
        super::lock_frontmost_pid_cache(&cache).invalidate();
        let stale = super::frontmost_pid_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                super::lock_frontmost_pid_cache(&cache).invalidate();
                Some(77)
            },
        );
        assert_eq!(stale, Some(77));
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    Some(88)
                },
            ),
            Some(88)
        );
        assert_eq!(probes.get(), 5);

        // `None` is never cached and clears any prior cached pid.
        assert_eq!(
            super::frontmost_pid_fresh_with(
                &cache,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    None
                },
            ),
            None
        );
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    Some(91)
                },
            ),
            Some(91)
        );
        assert_eq!(probes.get(), 7);

        // `frontmost_pid_fresh_with` always probes live and refreshes the cache
        // only when no concurrent invalidation raced it.
        assert_eq!(
            super::frontmost_pid_fresh_with(
                &cache,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    super::lock_frontmost_pid_cache(&cache).invalidate();
                    Some(91)
                },
            ),
            Some(91)
        );
        assert!(super::lock_frontmost_pid_cache(&cache).entry.is_none());
        assert_eq!(probes.get(), 8);
        assert_eq!(
            super::frontmost_pid_fresh_with(
                &cache,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    Some(92)
                },
            ),
            Some(92)
        );
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || panic!("fresh read must refresh cached pid"),
            ),
            Some(92)
        );
        assert_eq!(probes.get(), 9);

        // TTL expiry triggers a fresh probe.
        clock.set(clock.get() + ttl);
        assert_eq!(
            super::frontmost_pid_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    Some(93)
                },
            ),
            Some(93)
        );
        assert_eq!(probes.get(), 10);
    }

    #[test]
    fn bundle_id_cache_hits_evicts_lru_and_handles_pid_reuse_and_missing_stamp() {
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::sync::Mutex;

        let cache = Mutex::new(super::ProcessMetadataCache::<String>::with_capacity(2));
        let stamps = RefCell::new(HashMap::from([
            (10, (100u64, 1u64)),
            (20, (100u64, 2u64)),
            (30, (100u64, 3u64)),
        ]));
        let read_stamp = |pid| stamps.borrow().get(&pid).copied();
        let probes = Cell::new(0usize);

        // Missing start stamp fails closed: probes live and never stores.
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 99, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.nostamp".to_owned())
            }),
            Some("com.example.nostamp".to_owned())
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 99, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.nostamp".to_owned())
            }),
            Some("com.example.nostamp".to_owned())
        );
        assert_eq!(probes.get(), 2);
        assert!(cache.lock().unwrap().entries.is_empty());

        // `None` is not cached, so a subsequent check-in is observed and cached.
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                probes.set(probes.get() + 1);
                None
            }),
            None
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.ten".to_owned())
            }),
            Some("com.example.ten".to_owned())
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                panic!("bundle_id cache must hit for matching (pid, stamp)")
            }),
            Some("com.example.ten".to_owned())
        );
        assert_eq!(probes.get(), 4);

        // Fill capacity (2), touch pid 10 so pid 20 is LRU, then insert pid 30.
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.twenty".to_owned())
            }),
            Some("com.example.twenty".to_owned())
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                panic!("pid 10 should still be cached")
            }),
            Some("com.example.ten".to_owned())
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 30, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.thirty".to_owned())
            }),
            Some("com.example.thirty".to_owned())
        );
        assert_eq!(cache.lock().unwrap().entries.len(), 2);
        // pid 10 stayed warm; pid 20 was evicted.
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                panic!("recently used pid 10 must not be evicted")
            }),
            Some("com.example.ten".to_owned())
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.twenty".to_owned())
            }),
            Some("com.example.twenty".to_owned())
        );
        assert_eq!(probes.get(), 7);

        // PID reuse (new start stamp) misses and replaces without evicting pid 20.
        stamps.borrow_mut().insert(10, (200, 9));
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                probes.set(probes.get() + 1);
                Some("com.example.reused".to_owned())
            }),
            Some("com.example.reused".to_owned())
        );
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                panic!("replacing reused pid 10 must not evict pid 20")
            }),
            Some("com.example.twenty".to_owned())
        );
        assert_eq!(probes.get(), 8);

        // Mid-probe stamp change (PID exited/reused while probing) is not stored.
        stamps.borrow_mut().insert(10, (300, 1));
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                probes.set(probes.get() + 1);
                stamps.borrow_mut().insert(10, (301, 2));
                Some("com.example.stale".to_owned())
            }),
            Some("com.example.stale".to_owned())
        );
        assert!(!cache.lock().unwrap().entries.contains_key(&10));
        assert_eq!(probes.get(), 9);

        // Dropping the start stamp for a cached pid bypasses its stale entry.
        stamps.borrow_mut().remove(&20);
        assert_eq!(
            super::bundle_id_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                probes.set(probes.get() + 1);
                None
            }),
            None
        );
        assert_eq!(probes.get(), 10);

        // Default cache stays bounded at PROCESS_METADATA_CACHE_CAPACITY.
        let bounded = Mutex::new(super::ProcessMetadataCache::<String>::new());
        for pid in 1..=(super::PROCESS_METADATA_CACHE_CAPACITY as i32 + 16) {
            let _ = super::bundle_id_for_pid_cached_with(
                &bounded,
                pid,
                |p| Some((1, p as u64)),
                |p| Some(format!("com.example.p{p}")),
            );
        }
        assert_eq!(
            bounded.lock().unwrap().entries.len(),
            super::PROCESS_METADATA_CACHE_CAPACITY
        );
    }

    #[test]
    fn bundle_names_cache_hits_invalidates_on_pid_reuse_and_caps_at_2048() {
        use super::{BundleNamesProbe, BundlePlistRead};
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::sync::Mutex;

        let cache = Mutex::new(super::ProcessMetadataCache::<Vec<String>>::with_capacity(2));
        let stamps = RefCell::new(HashMap::from([
            (10, (100u64, 1u64)),
            (20, (100u64, 2u64)),
            (30, (100u64, 3u64)),
        ]));
        let read_stamp = |pid| {
            assert!(cache.try_lock().is_ok(), "cache mutex held in read_stamp");
            stamps.borrow().get(&pid).copied()
        };
        let probes = Cell::new(0usize);
        let run_probe = |result: BundleNamesProbe| {
            assert!(cache.try_lock().is_ok(), "cache mutex held in probe");
            probes.set(probes.get() + 1);
            result
        };

        // Non-positive PIDs return empty without probing or storing.
        for bad_pid in [0, -1, -42] {
            assert!(super::bundle_names_for_pid_cached_with(
                &cache,
                bad_pid,
                read_stamp,
                |_| panic!("non-positive pid must not be probed"),
            )
            .is_empty());
        }
        assert!(cache.lock().unwrap().entries.is_empty());

        // Missing start stamp fails closed: probes live and never stores.
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 99, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec!["NoStamp".to_owned()]))
            }),
            vec!["NoStamp".to_owned()]
        );
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 99, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec!["NoStamp".to_owned()]))
            }),
            vec!["NoStamp".to_owned()]
        );
        assert_eq!(probes.get(), 2);
        assert!(cache.lock().unwrap().entries.is_empty());

        // Missing and empty results (unbundled / pre-exec wrapper) are not cached.
        assert!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                run_probe(BundleNamesProbe::Missing)
            })
            .is_empty()
        );
        assert!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(Vec::new()))
            })
            .is_empty()
        );
        // Transient Info.plist I/O failure returns the stem without caching it.
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                run_probe(BundleNamesProbe::Uncacheable(vec!["Calculator".to_owned()]))
            }),
            vec!["Calculator".to_owned()]
        );
        assert!(!cache.lock().unwrap().entries.contains_key(&10));
        // Once the transient failure clears, the full list is returned and cached.
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec![
                    "Calculator".to_owned(),
                    "Calc".to_owned(),
                ]))
            }),
            vec!["Calculator".to_owned(), "Calc".to_owned()]
        );
        // Matching (pid, stamp) hits without re-probing.
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                panic!("bundle_names cache must hit for matching (pid, stamp)")
            }),
            vec!["Calculator".to_owned(), "Calc".to_owned()]
        );
        assert_eq!(probes.get(), 6);

        // Fill capacity (2), touch pid 10 so pid 20 is LRU, then insert pid 30.
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec!["Safari".to_owned()]))
            }),
            vec!["Safari".to_owned()]
        );
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                panic!("pid 10 should remain cached")
            }),
            vec!["Calculator".to_owned(), "Calc".to_owned()]
        );
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 30, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec!["Finder".to_owned()]))
            }),
            vec!["Finder".to_owned()]
        );
        assert_eq!(cache.lock().unwrap().entries.len(), 2);
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                panic!("recently used pid 10 must not be evicted")
            }),
            vec!["Calculator".to_owned(), "Calc".to_owned()]
        );
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec!["Safari".to_owned()]))
            }),
            vec!["Safari".to_owned()]
        );
        assert_eq!(probes.get(), 9);

        // PID reuse (new start stamp) misses and replaces without evicting pid 20.
        stamps.borrow_mut().insert(10, (200, 9));
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                run_probe(BundleNamesProbe::Cacheable(vec!["Notes".to_owned()]))
            }),
            vec!["Notes".to_owned()]
        );
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 20, read_stamp, |_| {
                panic!("replacing reused pid 10 must not evict pid 20")
            }),
            vec!["Safari".to_owned()]
        );
        assert_eq!(probes.get(), 10);

        // PID reuse by an unbundled process evicts the stale entry and returns empty.
        stamps.borrow_mut().insert(10, (250, 1));
        assert!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                run_probe(BundleNamesProbe::Missing)
            })
            .is_empty()
        );
        assert!(!cache.lock().unwrap().entries.contains_key(&10));
        assert_eq!(probes.get(), 11);

        // Mid-probe stamp change (PID exited/reused while probing) is not stored.
        stamps.borrow_mut().insert(10, (300, 1));
        assert_eq!(
            super::bundle_names_for_pid_cached_with(&cache, 10, read_stamp, |_| {
                assert!(cache.try_lock().is_ok(), "cache mutex held in probe");
                probes.set(probes.get() + 1);
                stamps.borrow_mut().insert(10, (301, 2));
                BundleNamesProbe::Cacheable(vec!["Stale".to_owned()])
            }),
            vec!["Stale".to_owned()]
        );
        assert!(!cache.lock().unwrap().entries.contains_key(&10));
        assert_eq!(probes.get(), 12);

        // `bundle_names_with_plist_status` distinguishes non-NotFound I/O errors
        // (uncacheable stem-only result) from absent or invalid Info.plist files.
        let temp = tempfile::tempdir().unwrap();
        let valid_app = temp.path().join("Fixture.app");
        std::fs::create_dir_all(valid_app.join("Contents")).unwrap();
        std::fs::write(
            valid_app.join("Contents/Info.plist"),
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#,
                r#"<plist version="1.0"><dict><key>CFBundleDisplayName</key><string>Calc</string></dict></plist>"#,
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            super::bundle_names_with_plist_status(
                valid_app.to_str().unwrap(),
                super::read_bundle_plist_status,
            ),
            (vec!["Fixture".to_owned(), "Calc".to_owned()], true)
        );
        let missing_app = temp.path().join("Missing.app");
        assert_eq!(
            super::bundle_names_with_plist_status(
                missing_app.to_str().unwrap(),
                super::read_bundle_plist_status,
            ),
            (vec!["Missing".to_owned()], true)
        );
        let invalid_app = temp.path().join("Invalid.app");
        std::fs::create_dir_all(invalid_app.join("Contents")).unwrap();
        std::fs::write(invalid_app.join("Contents/Info.plist"), b"not-a-plist").unwrap();
        assert_eq!(
            super::bundle_names_with_plist_status(
                invalid_app.to_str().unwrap(),
                super::read_bundle_plist_status,
            ),
            (vec!["Invalid".to_owned()], true)
        );
        let dir_plist_app = temp.path().join("IoErr.app");
        std::fs::create_dir_all(dir_plist_app.join("Contents/Info.plist")).unwrap();
        assert!(matches!(
            super::read_bundle_plist_status(&dir_plist_app.join("Contents/Info.plist")),
            BundlePlistRead::IoError
        ));
        assert_eq!(
            super::bundle_names_with_plist_status(
                dir_plist_app.to_str().unwrap(),
                super::read_bundle_plist_status,
            ),
            (vec!["IoErr".to_owned()], false)
        );
        assert_eq!(
            super::bundle_names_with_plist_status("/Applications/Transient.app", |_| {
                BundlePlistRead::IoError
            }),
            (vec!["Transient".to_owned()], false)
        );

        // Production cache capacity stays bounded at BUNDLE_NAMES_CACHE_CAPACITY (2048).
        assert_eq!(super::BUNDLE_NAMES_CACHE_CAPACITY, 2048);
        let bounded = Mutex::new(super::ProcessMetadataCache::<Vec<String>>::with_capacity(
            super::BUNDLE_NAMES_CACHE_CAPACITY,
        ));
        let overflow = 32;
        let total = super::BUNDLE_NAMES_CACHE_CAPACITY as i32 + overflow;
        for pid in 1..=total {
            let names = super::bundle_names_for_pid_cached_with(
                &bounded,
                pid,
                |p| {
                    assert!(bounded.try_lock().is_ok());
                    Some((1, p as u64))
                },
                |p| {
                    assert!(bounded.try_lock().is_ok());
                    BundleNamesProbe::Cacheable(vec![format!("App{p}")])
                },
            );
            assert_eq!(names, vec![format!("App{pid}")]);
        }
        assert_eq!(
            bounded.lock().unwrap().entries.len(),
            super::BUNDLE_NAMES_CACHE_CAPACITY
        );
        // The oldest `overflow` entries were evicted; the newest 2048 stay warm.
        assert!(!bounded.lock().unwrap().entries.contains_key(&1));
        assert!(!bounded.lock().unwrap().entries.contains_key(&overflow));
        for pid in (overflow + 1)..=total {
            let names = super::bundle_names_for_pid_cached_with(
                &bounded,
                pid,
                |p| {
                    assert!(bounded.try_lock().is_ok());
                    Some((1, p as u64))
                },
                |_| panic!("newest pid {pid} should stay cached within capacity"),
            );
            assert_eq!(names, vec![format!("App{pid}")]);
        }
    }
}
