// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Thin NSWorkspace launch helpers.
//!
//! Wraps the two AppKit launch entry points used by Swift's `AppLauncher.swift`:
//!
//! * `-[NSWorkspace openApplicationAtURL:configuration:completionHandler:]` —
//!   pure launch (no URL handoff).
//! * `-[NSWorkspace openURLs:withApplicationAtURL:configuration:completionHandler:]` —
//!   launch with one or more `application(_:open:)` payloads (used to open
//!   Safari to `about:blank`, Finder to a folder, etc).
//!
//! Both share an `OpenConfig` builder that mirrors the subset of
//! `NSWorkspaceOpenConfiguration` properties Swift sets:
//!   * `activates = false`         (background launch — no focus steal)
//!   * `addsToRecentItems = false` (don't pollute the Apple menu)
//!   * `createsNewApplicationInstance = …`
//!   * `arguments = …`
//!   * `environment = …` — always set, from the user's account record
//!     plus caller overrides (see `launch_env`)
//!
//! LaunchServices merges the configured environment over the environment
//! of the process that makes the call; it cannot remove a variable. So the
//! public entry points never make the call from the driver: they hand the
//! request to a short-lived helper process whose own environment is exactly
//! the launch environment (see `launch_helper`), and only the helper calls
//! [`open_in_this_process`].
//!   * `appleEvent = oapp|rapp(<bundleId>)` — synthetic `aevt/oapp` or
//!     `aevt/rapp` AppleEvent so LaunchServices reliably triggers window
//!     creation on cold launch and reopens a running app's hidden window.
//!     When a cold-launched regular app finishes launching with zero on-screen
//!     windows (e.g. macOS Resume suppressing `_doOpenUntitled` under
//!     `activates = false` after a clean quit with zero restorable windows),
//!     a single follow-up background `aevt/rapp` asks it to open its initial
//!     window or panel without activating it.
//!
//! The Cocoa completion handler is bridged to a synchronous return value via
//! `tokio::sync::oneshot` + a 30s timeout. A wedged launch surfaces as an
//! error instead of hanging the caller's worker thread.
//!
//! The AppleEvent descriptor uses the
//! `init(eventClass:eventID:targetDescriptor:returnID:transactionID:)`
//! selector which `objc2-foundation 0.2.2` does not bind natively — we
//! hand-roll the binding in [`apple_event`] via `extern_methods!`.

use std::collections::{BTreeMap, HashSet};
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSAppleEventDescriptor, NSArray, NSDictionary, NSError, NSString, NSURL};

use super::launch_helper::LaunchRequest;

/// FourCharCode helper — packs a 4-byte ASCII tag into a `u32` the same way
/// Apple's CoreServices headers do (`kCoreEventClass = 'aevt'` etc).
const fn fourcc(s: &[u8; 4]) -> u32 {
    ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | (s[3] as u32)
}

const K_CORE_EVENT_CLASS: u32 = fourcc(b"aevt"); // kCoreEventClass
const K_AE_OPEN_APPLICATION: u32 = fourcc(b"oapp"); // kAEOpenApplication
const K_AE_REOPEN_APPLICATION: u32 = fourcc(b"rapp"); // kAEReopenApplication
const K_AUTO_GENERATE_RETURN_ID: i16 = -1; // kAutoGenerateReturnID
const K_ANY_TRANSACTION_ID: i32 = 0; // kAnyTransactionID

/// Caller-friendly launch options. Mirrors the subset of
/// `NSWorkspaceOpenConfiguration` properties Swift `AppLauncher` sets.
///
/// Always sends `activates = false` + `addsToRecentItems = false`. The
/// launched app's environment is exactly the one built from the user's
/// account record with `environment` applied on top; nothing of the
/// driver's own environment is added. `arguments` and the AppleEvent are
/// applied only when present.
#[derive(Default, Debug, Clone)]
pub struct OpenConfig {
    /// `--args` for the launched process. Passed as argv entries (no shell
    /// expansion).
    pub arguments: Vec<String>,
    /// Env vars set in the launched app, on top of the default launch
    /// environment built from the user's account record (`HOME`, `USER`,
    /// `LOGNAME`, `SHELL`, `PATH`, `TMPDIR`). These win over the defaults.
    pub environment: std::collections::HashMap<String, String>,
    /// Force a fresh application instance even if one is already running.
    pub creates_new_instance: bool,
    /// Attach a synthetic `aevt/oapp` or `aevt/rapp` AppleEvent addressed to
    /// this bundle id. The event is selected from the target's running state
    /// by `open_application`.
    pub apple_event_bundle_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApplicationEvent {
    Open,
    Reopen,
}

impl ApplicationEvent {
    const fn code(self) -> u32 {
        match self {
            Self::Open => K_AE_OPEN_APPLICATION,
            Self::Reopen => K_AE_REOPEN_APPLICATION,
        }
    }
}

fn application_event(target_already_running: bool, creates_new_instance: bool) -> ApplicationEvent {
    if target_already_running && !creates_new_instance {
        ApplicationEvent::Reopen
    } else {
        ApplicationEvent::Open
    }
}

/// One-shot timeout for the LaunchServices completion handler. A wedged
/// `open(...)` call returns `Err(LaunchError::Timeout)` instead of hanging
/// the calling thread forever.
pub(crate) const COMPLETION_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETION_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Bounded grace window given to LaunchServices' completion handler before
/// reconciliation may settle on a process that was already running.
///
/// The clean launch helper exits as soon as `wait_for_completion` returns;
/// returning a pre-existing PID on the first poll lets the helper exit before
/// LaunchServices finishes delivering the open or reopen event to the app.
const EXISTING_TARGET_GRACE: Duration = Duration::from_secs(5);
/// How long to wait after a cold launch for a regular app to finish launching
/// (or map an on-screen window) before giving up on the windowless reopen check.
/// Kept well under the five-second pre-launch suppression deadline.
const COLD_LAUNCH_FINISH_TIMEOUT: Duration = Duration::from_millis(2500);
/// Brief settle window after `isFinishedLaunching` flips true so WindowServer
/// can register a window mapped during `applicationDidFinishLaunching:` before
/// concluding the cold launch left the app windowless.
const COLD_WINDOW_SETTLE: Duration = Duration::from_millis(500);

/// Compute the single shared deadline for a launch operation, honoring
/// `COMPLETION_TIMEOUT` or a smaller caller-provided limit.
pub(crate) fn launch_deadline(started: Instant, timeout: Option<Duration>) -> Instant {
    let budget = timeout.map_or(COMPLETION_TIMEOUT, |limit| limit.min(COMPLETION_TIMEOUT));
    started + budget
}

/// Remaining time before `deadline`, saturating at zero once expired.
pub(crate) fn remaining_budget(deadline: Instant, now: Instant) -> Duration {
    deadline.saturating_duration_since(now)
}

/// Clamp a sub-phase deadline to `overall_deadline` without overflow.
pub(crate) fn clamped_phase_deadline(
    now: Instant,
    phase_limit: Duration,
    overall_deadline: Instant,
) -> Instant {
    now.checked_add(phase_limit)
        .map_or(overall_deadline, |at| at.min(overall_deadline))
}

/// Errors returned by the NSWorkspace launch helpers.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("NSWorkspace launch failed: {0}")]
    Cocoa(String),
    #[error("NSWorkspace launch returned no NSRunningApplication and no NSError")]
    NoApp,
    #[error(
        "NSWorkspace launch callback did not complete within {:?}, and no matching running application was observed",
        COMPLETION_TIMEOUT
    )]
    Timeout,
    #[error("invalid url: {0}")]
    BadUrl(String),
    #[error("launch helper failed: {0}")]
    Helper(String),
}

impl LaunchRequest {
    /// The request for launching `app` with `cfg`, handing it `urls`.
    ///
    /// The environment is complete: the user's launch environment with the
    /// caller's variables from `cfg.environment` applied last.
    fn new(app: &str, urls: &[String], cfg: &OpenConfig) -> Self {
        let environment: BTreeMap<String, String> =
            super::launch_env::current_user_launch_environment(&cfg.environment)
                .into_iter()
                .collect();
        LaunchRequest {
            app: app.to_owned(),
            urls: urls.to_vec(),
            arguments: cfg.arguments.clone(),
            environment,
            creates_new_instance: cfg.creates_new_instance,
            apple_event_bundle_id: cfg.apple_event_bundle_id.clone(),
            timeout_ms: None,
        }
    }
}

/// Launch the application bundle at `app_url`, no URL handoff.
///
/// Equivalent to Swift's
/// ```swift
/// NSWorkspace.shared.open(appURL, configuration: cfg) { app, err in … }
/// ```
/// — the URL points to a `.app` bundle, NSWorkspace launches it,
/// `activates = false` keeps the prior frontmost app on top, and the
/// `oapp` or `rapp` AppleEvent attached to `cfg.appleEvent` triggers window
/// creation on cold launch or reopens the window of an already-running app.
/// `app_url` may be either:
///   * a bundle id (`com.apple.Safari`) — resolved via
///     `NSWorkspace.URLForApplicationWithBundleIdentifier`, preserving
///     the NSURL exactly as LaunchServices returns it (avoids
///     round-tripping through `path()` which can lose alias/cryptex
///     metadata — Safari lives under `/System/Cryptexes/App/...` and
///     can't be re-opened from its `path()` string),
///   * a filesystem path to an `.app` bundle (`/Applications/Foo.app`),
///   * a URL string with a scheme (`file:///...`, `http://...`).
///
/// Returns the pid of the launched (or reopened) app. The LaunchServices
/// call is made by the launch helper, so the app gets exactly the launch
/// environment and none of the driver's own variables.
pub fn open_application(app_url: &str, cfg: &OpenConfig) -> Result<i32, LaunchError> {
    open_application_within(app_url, cfg, COMPLETION_TIMEOUT)
}

/// Like [`open_application`], bounded by the smaller of `timeout` and
/// `COMPLETION_TIMEOUT` (30 s) across all launch phases.
pub fn open_application_within(
    app_url: &str,
    cfg: &OpenConfig,
    timeout: Duration,
) -> Result<i32, LaunchError> {
    let deadline = launch_deadline(Instant::now(), Some(timeout));
    open_application_until(app_url, cfg, deadline)
}

pub(crate) fn open_application_until(
    app_url: &str,
    cfg: &OpenConfig,
    deadline: Instant,
) -> Result<i32, LaunchError> {
    open_application_outcome_until(app_url, cfg, deadline).map(|outcome| outcome.pid)
}

/// Outcome of [`open_application_outcome_until`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OpenOutcome {
    pub(crate) pid: i32,
    /// `true` when an already-running process with at least one visible layer-0
    /// window was reused directly without spawning `cua-launch-helper` or
    /// invoking `NSWorkspace.openApplicationAtURL:`.
    pub(crate) reused_running: bool,
    /// `true` when the returned process was not already running before the
    /// launch request (or a new instance was requested).
    pub(crate) cold_launched: bool,
}

fn can_reuse_running_without_handoff(cfg: &OpenConfig) -> Option<&str> {
    if !cfg.arguments.is_empty() || !cfg.environment.is_empty() || cfg.creates_new_instance {
        return None;
    }
    cfg.apple_event_bundle_id
        .as_deref()
        .filter(|bundle_id| !bundle_id.is_empty())
}

pub(crate) fn is_visible_layer0_window(window: &crate::windows::WindowDescription) -> bool {
    window.layer == 0
        && window.is_on_screen
        && window.bounds.width > 1.0
        && window.bounds.height > 1.0
}

fn select_reusable_running_pid(
    sorted_pids: &[i32],
    windows: &[crate::windows::WindowDescription],
) -> Option<i32> {
    sorted_pids.iter().copied().find(|&pid| {
        windows
            .iter()
            .any(|window| window.pid == pid && is_visible_layer0_window(window))
    })
}

fn try_reuse_running_with(
    sorted_pids: &[i32],
    windows_for_pids: impl FnOnce(&[i32]) -> Vec<crate::windows::WindowDescription>,
    is_still_alive: impl FnOnce(i32) -> bool,
    unhide: impl FnOnce(i32),
) -> Option<i32> {
    if sorted_pids.is_empty() {
        return None;
    }
    let windows = windows_for_pids(sorted_pids);
    let pid = select_reusable_running_pid(sorted_pids, &windows)?;
    if !is_still_alive(pid) {
        return None;
    }
    unhide(pid);
    Some(pid)
}

fn open_application_outcome_with(
    app_url: &str,
    cfg: &OpenConfig,
    running_pids: impl FnOnce(&str) -> Vec<i32>,
    try_reuse: impl FnOnce(&[i32]) -> Option<i32>,
    fallback_pre_pids: impl FnOnce() -> HashSet<i32>,
    launch_via_helper: impl FnOnce(&LaunchRequest) -> Result<i32, LaunchError>,
) -> Result<OpenOutcome, LaunchError> {
    let mut pre_pids = None;
    if let Some(bundle_id) = can_reuse_running_without_handoff(cfg) {
        let mut sorted_pids = running_pids(bundle_id);
        sorted_pids.sort_unstable();
        sorted_pids.dedup();
        if let Some(pid) = try_reuse(&sorted_pids) {
            return Ok(OpenOutcome {
                pid,
                reused_running: true,
                cold_launched: false,
            });
        }
        pre_pids = Some(sorted_pids.into_iter().collect::<HashSet<i32>>());
    } else if !cfg.creates_new_instance {
        let existing = fallback_pre_pids();
        if !existing.is_empty() {
            pre_pids = Some(existing);
        }
    }
    let pid = launch_via_helper(&LaunchRequest::new(app_url, &[], cfg))?;
    let cold_launched =
        cfg.creates_new_instance || pre_pids.is_none_or(|existing| !existing.contains(&pid));
    Ok(OpenOutcome {
        pid,
        reused_running: false,
        cold_launched,
    })
}

/// Open `app_url`, reusing a running instance that already shows a window when
/// `cfg` asks for nothing more, and bound every phase by `deadline`.
pub(crate) fn open_application_outcome_until(
    app_url: &str,
    cfg: &OpenConfig,
    deadline: Instant,
) -> Result<OpenOutcome, LaunchError> {
    let now = Instant::now();
    let deadline = deadline.min(launch_deadline(now, None));
    if remaining_budget(deadline, now).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let apps = std::cell::RefCell::new(Vec::<(i32, Retained<NSRunningApplication>)>::new());
    open_application_outcome_with(
        app_url,
        cfg,
        |bundle_id| {
            let found = running_apps_for_bundle(bundle_id);
            let pids = found.iter().map(|(pid, _)| *pid).collect();
            *apps.borrow_mut() = found;
            pids
        },
        |sorted_pids| {
            let found = apps.borrow();
            let reused = try_reuse_running_with(
                sorted_pids,
                // Single on-screen CGWindowList read with zero Spaces IPC or
                // z-order pass.
                |_| crate::windows::on_screen_descriptions(),
                |pid| {
                    found
                        .iter()
                        .find(|(candidate, _)| *candidate == pid)
                        .is_some_and(|(_, app)| unsafe { !app.isTerminated() })
                        && crate::apps::process_exists(pid).is_ok()
                },
                |pid| {
                    if let Some((_, app)) = found.iter().find(|(candidate, _)| *candidate == pid) {
                        unhide_without_activating(app);
                    }
                },
            );
            if let Some(pid) = reused {
                tracing::debug!(
                    target: "platform_macos::apps::nsworkspace",
                    pid,
                    ?app_url,
                    "reusing already-running app with visible layer-0 window"
                );
            }
            reused
        },
        || crate::apps::all_pids().into_iter().collect(),
        |request| super::launch_helper::launch_until(request, deadline),
    )
}

/// Make the LaunchServices call for `request` from this process.
///
/// LaunchServices gives the app this process's environment merged with the
/// request's, so only the launch helper, whose environment is the request's
/// environment, may call this.
pub(crate) fn open_in_this_process(request: &LaunchRequest) -> Result<i32, LaunchError> {
    let deadline = launch_deadline(Instant::now(), request.timeout());
    open_in_this_process_until(request, deadline)
}

pub(crate) fn open_in_this_process_until(
    request: &LaunchRequest,
    deadline: Instant,
) -> Result<i32, LaunchError> {
    let deadline = deadline.min(launch_deadline(Instant::now(), request.timeout()));
    let cfg = OpenConfig {
        arguments: request.arguments.clone(),
        environment: Default::default(),
        creates_new_instance: request.creates_new_instance,
        apple_event_bundle_id: request.apple_event_bundle_id.clone(),
    };
    let running = if request.urls.is_empty() {
        open_application_in_this_process(&request.app, &cfg, &request.environment, deadline)?
    } else {
        open_urls_with_application_in_this_process(
            &request.urls,
            &request.app,
            &cfg,
            &request.environment,
            deadline,
        )?
    };
    Ok(unsafe { running.processIdentifier() })
}

fn open_application_in_this_process(
    app_url: &str,
    cfg: &OpenConfig,
    environment: &BTreeMap<String, String>,
    deadline: Instant,
) -> Result<Retained<NSRunningApplication>, LaunchError> {
    if remaining_budget(deadline, Instant::now()).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let ws = unsafe { NSWorkspace::sharedWorkspace() };
    let url = resolve_application_url(&ws, app_url)?;
    let reconciliation = Reconciliation::new(cfg);
    if remaining_budget(deadline, Instant::now()).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let event = application_event(
        reconciliation.target_already_running(),
        cfg.creates_new_instance,
    );
    let reopening = event == ApplicationEvent::Reopen;
    let config = build_configuration(cfg, event, environment);

    tracing::debug!(target: "platform_macos::apps::nsworkspace",
        ?app_url, "calling openApplicationAtURL");

    let running = dispatch_open_application(&ws, &url, &config, reconciliation, deadline)?;
    if reopening {
        unhide_without_activating(&running);
    } else if let Some(bundle_id) = cold_reopen_bundle_id(
        cfg.apple_event_bundle_id.as_deref(),
        cfg.creates_new_instance,
    ) {
        reopen_windowless_cold_launch(&ws, &url, &running, bundle_id, environment, deadline);
    }
    Ok(running)
}

fn dispatch_open_application(
    ws: &NSWorkspace,
    url: &NSURL,
    config: &NSWorkspaceOpenConfiguration,
    reconciliation: Reconciliation,
    deadline: Instant,
) -> Result<Retained<NSRunningApplication>, LaunchError> {
    if remaining_budget(deadline, Instant::now()).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<CompletionResult>(1);
    // NSWorkspace may invoke its completion on another thread; retain atomic
    // callback ownership even though objc2 does not mark the retained app Send.
    #[allow(clippy::arc_with_non_send_sync)]
    let tx = Arc::new(std::sync::Mutex::new(Some(tx)));

    let block = make_completion_block(tx);

    unsafe {
        ws.openApplicationAtURL_configuration_completionHandler(url, config, Some(&block));
    }

    wait_for_completion_until(rx, reconciliation, deadline)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColdLaunchState {
    Exited,
    Launching,
    FinishedRegular,
    FinishedBackground,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColdLaunchProbe {
    Exited,
    WindowVisible,
    Launching,
    FinishedRegularWindowless,
    FinishedBackground,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColdLaunchWindowOutcome {
    ReadyOrSkip,
    NeedsReopen,
}

fn cold_reopen_bundle_id(
    apple_event_bundle_id: Option<&str>,
    creates_new_instance: bool,
) -> Option<&str> {
    if creates_new_instance {
        return None;
    }
    apple_event_bundle_id.filter(|bundle_id| !bundle_id.is_empty())
}

#[derive(Clone, Copy, Debug)]
struct ColdLaunchReopenBudgets {
    finish: Duration,
    settle_after_finish: Duration,
    poll_interval: Duration,
    reopen: Duration,
}

const DEFAULT_COLD_REOPEN_BUDGETS: ColdLaunchReopenBudgets = ColdLaunchReopenBudgets {
    finish: COLD_LAUNCH_FINISH_TIMEOUT,
    settle_after_finish: COLD_WINDOW_SETTLE,
    poll_interval: COMPLETION_POLL_INTERVAL,
    reopen: EXISTING_TARGET_GRACE,
};

fn cold_reopen_finish_timeout_with(
    remaining: Duration,
    finish_limit: Duration,
    settle_after_finish: Duration,
) -> Option<Duration> {
    remaining
        .checked_sub(settle_after_finish)
        .filter(|budget| !budget.is_zero())
        .map(|budget| finish_limit.min(budget))
}

#[cfg(test)]
fn cold_reopen_finish_timeout(remaining: Duration) -> Option<Duration> {
    cold_reopen_finish_timeout_with(remaining, COLD_LAUNCH_FINISH_TIMEOUT, COLD_WINDOW_SETTLE)
}

fn should_send_cold_reopen(pid: i32, running_pids: &HashSet<i32>) -> bool {
    pid > 0 && running_pids.len() == 1 && running_pids.contains(&pid)
}

fn wait_for_cold_launch_window(
    overall_deadline: Instant,
    finish_limit: Duration,
    settle_after_finish: Duration,
    poll_interval: Duration,
    mut probe: impl FnMut() -> ColdLaunchProbe,
) -> ColdLaunchWindowOutcome {
    let started = Instant::now();
    let remaining = remaining_budget(overall_deadline, started);
    let Some(finish_timeout) =
        cold_reopen_finish_timeout_with(remaining, finish_limit, settle_after_finish)
    else {
        return ColdLaunchWindowOutcome::ReadyOrSkip;
    };
    let finish_deadline = clamped_phase_deadline(started, finish_timeout, overall_deadline);
    let mut settle_deadline: Option<Instant> = None;

    loop {
        if Instant::now() >= overall_deadline {
            return ColdLaunchWindowOutcome::ReadyOrSkip;
        }
        match probe() {
            ColdLaunchProbe::WindowVisible
            | ColdLaunchProbe::Exited
            | ColdLaunchProbe::FinishedBackground => {
                return ColdLaunchWindowOutcome::ReadyOrSkip;
            }
            ColdLaunchProbe::FinishedRegularWindowless => {
                let now = Instant::now();
                let deadline = *settle_deadline.get_or_insert_with(|| {
                    now.checked_add(settle_after_finish)
                        .unwrap_or(overall_deadline)
                });
                // Skip reopen unless the full settle window can finish with
                // budget left before `overall_deadline`: reopening early can
                // duplicate a restoring window, and reaching the deadline leaves
                // no budget to dispatch the reopen request.
                if now >= overall_deadline || deadline >= overall_deadline {
                    return ColdLaunchWindowOutcome::ReadyOrSkip;
                }
                if now >= deadline {
                    return ColdLaunchWindowOutcome::NeedsReopen;
                }
                std::thread::sleep(poll_interval.min(deadline.saturating_duration_since(now)));
            }
            ColdLaunchProbe::Launching => {
                let now = Instant::now();
                if now >= finish_deadline {
                    return ColdLaunchWindowOutcome::ReadyOrSkip;
                }
                std::thread::sleep(
                    poll_interval.min(finish_deadline.saturating_duration_since(now)),
                );
            }
        }
    }
}

fn run_cold_launch_reopen<S, T>(
    overall_deadline: Instant,
    budgets: ColdLaunchReopenBudgets,
    probe: impl FnMut() -> ColdLaunchProbe,
    prepare_reopen: impl FnOnce() -> Option<S>,
    dispatch_reopen: impl FnOnce(S, Instant) -> T,
) -> Option<T> {
    let outcome = wait_for_cold_launch_window(
        overall_deadline,
        budgets.finish,
        budgets.settle_after_finish,
        budgets.poll_interval,
        probe,
    );
    if outcome != ColdLaunchWindowOutcome::NeedsReopen {
        return None;
    }
    if remaining_budget(overall_deadline, Instant::now()).is_zero() {
        return None;
    }
    let state = prepare_reopen()?;
    let now = Instant::now();
    if remaining_budget(overall_deadline, now).is_zero() {
        return None;
    }
    let reopen_deadline = clamped_phase_deadline(now, budgets.reopen, overall_deadline);
    Some(dispatch_reopen(state, reopen_deadline))
}

fn cold_launch_state(pid: i32) -> ColdLaunchState {
    // Look up a fresh handle on each poll so `isFinishedLaunching` reflects
    // current LaunchServices state even without a running main run loop.
    unsafe {
        let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
            return ColdLaunchState::Exited;
        };
        if app.isTerminated() {
            return ColdLaunchState::Exited;
        }
        if !app.isFinishedLaunching() {
            return ColdLaunchState::Launching;
        }
        if app.activationPolicy() == NSApplicationActivationPolicy::Regular {
            ColdLaunchState::FinishedRegular
        } else {
            ColdLaunchState::FinishedBackground
        }
    }
}

fn probe_cold_launch(pid: i32) -> ColdLaunchProbe {
    match cold_launch_state(pid) {
        ColdLaunchState::Exited => ColdLaunchProbe::Exited,
        ColdLaunchState::FinishedBackground => ColdLaunchProbe::FinishedBackground,
        ColdLaunchState::Launching => {
            if crate::windows::pid_has_on_screen_window(pid) {
                ColdLaunchProbe::WindowVisible
            } else {
                ColdLaunchProbe::Launching
            }
        }
        ColdLaunchState::FinishedRegular => {
            if crate::windows::pid_has_on_screen_window(pid) {
                ColdLaunchProbe::WindowVisible
            } else {
                ColdLaunchProbe::FinishedRegularWindowless
            }
        }
    }
}

/// On macOS, when Resume (`NSQuitAlwaysKeepsWindows`) is enabled and a
/// document-based app was quit cleanly with zero restorable windows (for
/// example, TextEdit showing its non-restorable app-centric Open panel or
/// after closing its last window), a cold launch with `activates = false`
/// restores zero windows and suppresses `-[NSApplication _doOpenUntitled]`
/// even when `aevt/oapp` is sent. Sending `aevt/rapp` as the initial cold
/// event would fire before window restoration completes and can open a
/// duplicate window when a document is restored.
///
/// Instead, wait for the newly launched regular app to finish launching and
/// settle; if it is still the sole running instance of `bundle_id` and has no
/// on-screen window, send one background `aevt/rapp` so AppKit runs
/// `applicationShouldHandleReopen:hasVisibleWindows:NO` and opens its initial
/// window or Open panel without activating the app.
fn reopen_windowless_cold_launch(
    ws: &NSWorkspace,
    url: &NSURL,
    running: &NSRunningApplication,
    bundle_id: &str,
    environment: &BTreeMap<String, String>,
    deadline: Instant,
) {
    let pid = unsafe { running.processIdentifier() };
    if pid <= 0 {
        return;
    }
    let result = run_cold_launch_reopen(
        deadline,
        DEFAULT_COLD_REOPEN_BUDGETS,
        || probe_cold_launch(pid),
        || {
            let running_pids = running_pids_for_bundle(bundle_id);
            should_send_cold_reopen(pid, &running_pids).then_some(running_pids)
        },
        |running_pids, reopen_deadline| {
            let reopen_cfg = OpenConfig {
                apple_event_bundle_id: Some(bundle_id.to_owned()),
                ..Default::default()
            };
            let reopen_config =
                build_configuration(&reopen_cfg, ApplicationEvent::Reopen, environment);
            let reconciliation = Reconciliation {
                bundle_id: Some(bundle_id.to_owned()),
                pids_before_request: running_pids,
                require_new_pid: false,
            };
            tracing::debug!(
                target: "platform_macos::apps::nsworkspace",
                pid,
                bundle_id,
                "cold-launched regular app finished without an on-screen window; sending background reopen"
            );
            dispatch_open_application(ws, url, &reopen_config, reconciliation, reopen_deadline)
        },
    );
    match result {
        Some(Ok(reopened)) => unhide_without_activating(&reopened),
        Some(Err(error)) => {
            tracing::debug!(
                target: "platform_macos::apps::nsworkspace",
                pid,
                bundle_id,
                %error,
                "background reopen after windowless cold launch did not complete"
            );
        }
        None => {}
    }
}

/// A reopen event only asks the app to show a window. Whether a hidden app
/// does so is its own choice (a bare AppKit app that was not started through
/// LaunchServices ignores it), so unhide it here. `unhide` never activates,
/// which keeps the previous frontmost app on top.
fn unhide_without_activating(running: &NSRunningApplication) {
    unsafe {
        if running.isHidden() && !running.unhide() {
            tracing::debug!(target: "platform_macos::apps::nsworkspace",
                "NSRunningApplication.unhide was refused for a reopened app");
        }
    }
}

/// Launch the application bundle at `app_url` and hand it `urls` via
/// `application(_:open:)`.
///
/// Equivalent to Swift's
/// ```swift
/// NSWorkspace.shared.open(urls, withApplicationAt: appURL,
///                         configuration: cfg) { app, err in … }
/// ```
///
/// Returns the pid of the app. Like [`open_application`], the call is made
/// by the launch helper.
pub fn open_urls_with_application(
    urls: &[String],
    app_url: &str,
    cfg: &OpenConfig,
) -> Result<i32, LaunchError> {
    open_urls_with_application_within(urls, app_url, cfg, COMPLETION_TIMEOUT)
}

/// Like [`open_urls_with_application`], bounded by the smaller of `timeout` and
/// `COMPLETION_TIMEOUT` (30 s) across all launch phases.
pub fn open_urls_with_application_within(
    urls: &[String],
    app_url: &str,
    cfg: &OpenConfig,
    timeout: Duration,
) -> Result<i32, LaunchError> {
    let deadline = launch_deadline(Instant::now(), Some(timeout));
    open_urls_with_application_until(urls, app_url, cfg, deadline)
}

pub(crate) fn open_urls_with_application_until(
    urls: &[String],
    app_url: &str,
    cfg: &OpenConfig,
    deadline: Instant,
) -> Result<i32, LaunchError> {
    let now = Instant::now();
    let deadline = deadline.min(launch_deadline(now, None));
    if remaining_budget(deadline, now).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let request = LaunchRequest::new(app_url, urls, cfg);
    super::launch_helper::launch_until(&request, deadline)
}

fn open_urls_with_application_in_this_process(
    urls: &[String],
    app_url: &str,
    cfg: &OpenConfig,
    environment: &BTreeMap<String, String>,
    deadline: Instant,
) -> Result<Retained<NSRunningApplication>, LaunchError> {
    if remaining_budget(deadline, Instant::now()).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let ws = unsafe { NSWorkspace::sharedWorkspace() };
    let url = resolve_application_url(&ws, app_url)?;
    let config = build_configuration(cfg, ApplicationEvent::Open, environment);
    let reconciliation = Reconciliation::new(cfg);

    let ns_urls: Vec<Retained<NSURL>> = urls
        .iter()
        .map(|u| file_or_app_url(u))
        .collect::<Result<_, _>>()?;
    let ns_array = NSArray::from_vec(ns_urls);

    if remaining_budget(deadline, Instant::now()).is_zero() {
        return Err(LaunchError::Timeout);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<CompletionResult>(1);
    // NSWorkspace may invoke its completion on another thread; retain atomic
    // callback ownership even though objc2 does not mark the retained app Send.
    #[allow(clippy::arc_with_non_send_sync)]
    let tx = Arc::new(std::sync::Mutex::new(Some(tx)));

    let block = make_completion_block(tx);

    tracing::debug!(target: "platform_macos::apps::nsworkspace",
        ?app_url, urls_len = urls.len(), "calling openURLs:withApplicationAtURL");

    unsafe {
        ws.openURLs_withApplicationAtURL_configuration_completionHandler(
            &ns_array,
            &url,
            &config,
            Some(&block),
        );
    }

    wait_for_completion_until(rx, reconciliation, deadline)
}

// ── Internal helpers ─────────────────────────────────────────────────────────

/// Build an `NSWorkspaceOpenConfiguration` from `cfg`.
///
/// Always sets `activates = false` and `addsToRecentItems = false` to match
/// Swift's background-launch invariant, and always sets `environment` as
/// the launched app's environment.
fn build_configuration(
    cfg: &OpenConfig,
    application_event: ApplicationEvent,
    environment: &BTreeMap<String, String>,
) -> Retained<NSWorkspaceOpenConfiguration> {
    let config = unsafe { NSWorkspaceOpenConfiguration::configuration() };
    unsafe {
        config.setActivates(false);
        config.setAddsToRecentItems(false);
        config.setCreatesNewApplicationInstance(cfg.creates_new_instance);

        if !cfg.arguments.is_empty() {
            let strs: Vec<Retained<NSString>> = cfg
                .arguments
                .iter()
                .map(|a| NSString::from_str(a))
                .collect();
            let arr = NSArray::from_vec(strs);
            config.setArguments(&arr);
        }

        // Always set the environment. LaunchServices merges it over this
        // process's own environment; it cannot remove a variable. This runs
        // in the launch helper, whose own environment is this same launch
        // environment, so the merge adds nothing of the driver's.
        let entries: Vec<(&String, &String)> = environment.iter().collect();
        let keys: Vec<Retained<NSString>> =
            entries.iter().map(|(k, _)| NSString::from_str(k)).collect();
        let vals: Vec<Retained<NSString>> =
            entries.iter().map(|(_, v)| NSString::from_str(v)).collect();
        let key_refs: Vec<&NSString> = keys.iter().map(|s| s.as_ref()).collect();
        let dict = NSDictionary::from_vec(&key_refs, vals);
        config.setEnvironment(&dict);

        if let Some(bid) = &cfg.apple_event_bundle_id {
            if !bid.is_empty() {
                let event = apple_event::application_event(bid, application_event.code());
                config.setAppleEvent(Some(&event));
            }
        }
    }
    config
}

/// Resolve a caller-supplied app reference (bundle id, path, or URL
/// string) into the `NSURL` LaunchServices wants. Bundle ids preferred
/// when available — they preserve the NSURL exactly as LaunchServices
/// hands it back, which is the only thing that reliably launches
/// Cryptex-installed apps (Safari, etc).
fn resolve_application_url(
    ws: &NSWorkspace,
    app_ref: &str,
) -> Result<Retained<NSURL>, LaunchError> {
    // Heuristic: bundle ids contain at least one '.' and no '/' and no
    // '://'. Otherwise treat as a path / URL string.
    let looks_like_bundle_id =
        !app_ref.contains('/') && !app_ref.contains("://") && app_ref.contains('.');
    if looks_like_bundle_id {
        let ns = NSString::from_str(app_ref);
        if let Some(url) = unsafe { ws.URLForApplicationWithBundleIdentifier(&ns) } {
            return Ok(url);
        }
        // Fall through to the path/URL parse — caller might have passed
        // something odd that happens to look like a bundle id (e.g. an
        // app folder name).
    }
    file_or_app_url(app_ref)
}

/// Build an `NSURL` from a caller-supplied string.
///
/// * Strings containing `:` (any URL scheme — `http://`, `https://`,
///   `file://`, `about:blank`, custom schemes) go through `URLWithString:`.
///   The colon test catches `about:blank` (no `://`) which Swift's
///   `URL(string:)` also handles.
/// * Anything else is a bare filesystem path → `fileURLWithPath:`.
fn file_or_app_url(s: &str) -> Result<Retained<NSURL>, LaunchError> {
    if s.is_empty() {
        return Err(LaunchError::BadUrl("empty".into()));
    }
    unsafe {
        // A path can contain a colon (rare) but is far less likely to
        // start with `scheme:`. Use a slightly stricter test: must
        // contain a colon AND not start with `/` AND not start with `~`.
        let looks_like_url = s.contains(':') && !s.starts_with('/') && !s.starts_with('~');
        if looks_like_url {
            let ns = NSString::from_str(s);
            match NSURL::URLWithString(&ns) {
                Some(u) => Ok(u),
                None => Err(LaunchError::BadUrl(s.into())),
            }
        } else {
            let ns = NSString::from_str(s);
            Ok(NSURL::fileURLWithPath(&ns))
        }
    }
}

type CompletionResult = Result<Retained<NSRunningApplication>, LaunchError>;

/// Actual-process fallback for daemons where LaunchServices accepts the
/// request but never delivers the completion block. A bundle id is required
/// because it is the only stable identity shared by the request and
/// `NSRunningApplication`.
struct Reconciliation {
    bundle_id: Option<String>,
    pids_before_request: HashSet<i32>,
    require_new_pid: bool,
}

impl Reconciliation {
    fn new(cfg: &OpenConfig) -> Self {
        let bundle_id = cfg.apple_event_bundle_id.clone();
        let pids_before_request = bundle_id
            .as_deref()
            .map(running_pids_for_bundle)
            .unwrap_or_default();
        Self {
            bundle_id,
            pids_before_request,
            require_new_pid: cfg.creates_new_instance,
        }
    }

    fn running_application(&self) -> Option<Retained<NSRunningApplication>> {
        let bundle_id = self.bundle_id.as_deref()?;
        running_application_for_bundle(bundle_id, &self.pids_before_request, self.require_new_pid)
    }

    fn target_already_running(&self) -> bool {
        !self.pids_before_request.is_empty()
    }

    fn grace(&self) -> Duration {
        reconciliation_grace(self.target_already_running(), self.require_new_pid)
    }
}

fn reconciliation_grace(target_already_running: bool, require_new_pid: bool) -> Duration {
    if target_already_running && !require_new_pid {
        EXISTING_TARGET_GRACE
    } else {
        Duration::ZERO
    }
}

fn running_apps_for_bundle(bundle_id: &str) -> Vec<(i32, Retained<NSRunningApplication>)> {
    if bundle_id.is_empty() {
        return Vec::new();
    }
    let bundle_id = NSString::from_str(bundle_id);
    let running =
        unsafe { NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle_id) };
    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    unsafe {
        for index in 0..running.count() {
            let app = running.objectAtIndex(index);
            let pid = app.processIdentifier();
            if pid > 0
                && !app.isTerminated()
                && crate::apps::process_exists(pid).is_ok()
                && seen.insert(pid)
            {
                apps.push((pid, app));
            }
        }
    }
    apps.sort_unstable_by_key(|(pid, _)| *pid);
    apps
}

pub(crate) fn running_pids_for_bundle(bundle_id: &str) -> HashSet<i32> {
    running_apps_for_bundle(bundle_id)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

fn running_application_for_bundle(
    bundle_id: &str,
    pids_before_request: &HashSet<i32>,
    require_new_pid: bool,
) -> Option<Retained<NSRunningApplication>> {
    let current_pids = running_pids_for_bundle(bundle_id);
    reconciliation_pid(&current_pids, pids_before_request, require_new_pid).and_then(|pid| unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
    })
}

fn reconciliation_pid(
    current_pids: &HashSet<i32>,
    pids_before_request: &HashSet<i32>,
    require_new_pid: bool,
) -> Option<i32> {
    current_pids
        .iter()
        .copied()
        .find(|pid| !require_new_pid || !pids_before_request.contains(pid))
}

/// Build the `(NSRunningApplication?, NSError?) -> Void` completion block.
///
/// Sends exactly one result through `tx`. Late completions (after timeout)
/// land in `try_send` and are silently dropped — the channel is closed.
fn make_completion_block(
    tx: Arc<std::sync::Mutex<Option<std::sync::mpsc::SyncSender<CompletionResult>>>>,
) -> RcBlock<dyn Fn(*mut NSRunningApplication, *mut NSError)> {
    RcBlock::new(
        move |app_ptr: *mut NSRunningApplication, err_ptr: *mut NSError| {
            let result: CompletionResult = unsafe {
                if !err_ptr.is_null() {
                    let err = &*err_ptr;
                    let desc = err.localizedDescription();
                    Err(LaunchError::Cocoa(desc.to_string()))
                } else if let Some(app_ref) = NonNull::new(app_ptr) {
                    // `Retained::retain` bumps the refcount so we own it
                    // beyond the block scope.
                    match Retained::retain(app_ref.as_ptr()) {
                        Some(r) => Ok(r),
                        None => Err(LaunchError::NoApp),
                    }
                } else {
                    Err(LaunchError::NoApp)
                }
            };
            // Take the sender out so the channel closes after one send.
            let sender = tx.lock().ok().and_then(|mut guard| guard.take());
            if let Some(s) = sender {
                let _ = s.send(result);
            }
        },
    )
}

/// Wait for either the completion callback or actual process registration.
///
/// LaunchServices can accept an `openApplication...` request and register an
/// `NSRunningApplication` without delivering the callback to a background
/// daemon. Treating the callback as the sole success signal turns that state
/// into a false 30-second timeout. Poll the authoritative running-app state
/// while retaining the callback as the preferred source of Cocoa errors. When
/// targeting an already-running instance without creating a new one, defer
/// reconciliation for [`EXISTING_TARGET_GRACE`] so the completion handler can
/// settle first and deliver the open or reopen event before the helper exits.
fn wait_for_completion_until(
    rx: std::sync::mpsc::Receiver<CompletionResult>,
    reconciliation: Reconciliation,
    deadline: Instant,
) -> Result<Retained<NSRunningApplication>, LaunchError> {
    wait_for_launch_signal(
        rx,
        deadline,
        COMPLETION_POLL_INTERVAL,
        reconciliation.grace(),
        || reconciliation.running_application(),
    )
}

fn wait_for_launch_signal<T>(
    rx: std::sync::mpsc::Receiver<Result<T, LaunchError>>,
    deadline: Instant,
    poll_interval: Duration,
    reconcile_grace: Duration,
    mut reconcile: impl FnMut() -> Option<T>,
) -> Result<T, LaunchError> {
    let started = Instant::now();
    let reconcile_at = clamped_phase_deadline(started, reconcile_grace, deadline);
    let mut callback_disconnected = false;

    loop {
        if !callback_disconnected {
            match rx.try_recv() {
                Ok(result) => return result,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    callback_disconnected = true;
                }
            }
        }

        let mut now = Instant::now();
        if now >= reconcile_at {
            if let Some(running) = reconcile() {
                return Ok(running);
            }
            now = Instant::now();
        }

        if now >= deadline {
            return Err(LaunchError::Timeout);
        }
        let wait = if now < reconcile_at {
            reconcile_at.saturating_duration_since(now)
        } else {
            poll_interval.min(deadline.saturating_duration_since(now))
        };

        if callback_disconnected {
            std::thread::sleep(wait);
            continue;
        }

        match rx.recv_timeout(wait) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                callback_disconnected = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        application_event, clamped_phase_deadline, cold_reopen_bundle_id,
        cold_reopen_finish_timeout, launch_deadline, open_in_this_process_until,
        reconciliation_grace, reconciliation_pid, remaining_budget, run_cold_launch_reopen,
        should_send_cold_reopen, wait_for_cold_launch_window, wait_for_launch_signal,
        ApplicationEvent, ColdLaunchProbe, ColdLaunchReopenBudgets, ColdLaunchWindowOutcome,
        LaunchError, LaunchRequest, Reconciliation, COLD_LAUNCH_FINISH_TIMEOUT, COLD_WINDOW_SETTLE,
        COMPLETION_TIMEOUT, EXISTING_TARGET_GRACE, K_AE_OPEN_APPLICATION, K_AE_REOPEN_APPLICATION,
    };
    use std::collections::BTreeMap;
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn missing_callback_reconciles_registered_process() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut polls = 0;
        let result = wait_for_launch_signal(
            rx,
            Instant::now() + Duration::from_millis(100),
            Duration::from_millis(1),
            Duration::ZERO,
            || {
                polls += 1;
                (polls == 3).then_some(4242)
            },
        );

        assert_eq!(result.unwrap(), 4242);
    }

    #[test]
    fn queued_callback_error_wins_over_process_reconciliation() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Err(LaunchError::Cocoa("denied".to_owned())))
            .unwrap();

        let result = wait_for_launch_signal(
            rx,
            Instant::now() + Duration::from_millis(100),
            Duration::from_millis(1),
            Duration::ZERO,
            || Some(4242),
        );

        assert!(matches!(result, Err(LaunchError::Cocoa(message)) if message == "denied"));
    }

    #[test]
    fn no_callback_or_process_returns_precise_bounded_timeout() {
        let (_tx, rx) = mpsc::sync_channel::<Result<i32, LaunchError>>(1);
        let result = wait_for_launch_signal(
            rx,
            Instant::now() + Duration::from_millis(5),
            Duration::from_millis(1),
            Duration::ZERO,
            || None,
        );

        assert!(matches!(result, Err(LaunchError::Timeout)));
    }

    #[test]
    fn new_instance_reconciliation_rejects_preexisting_pid() {
        let before = HashSet::from([100]);
        assert_eq!(
            reconciliation_pid(&HashSet::from([100]), &before, true),
            None
        );
        assert_eq!(
            reconciliation_pid(&HashSet::from([100, 200]), &before, true),
            Some(200)
        );
        assert_eq!(
            reconciliation_pid(&HashSet::from([100]), &before, false),
            Some(100)
        );
    }

    #[test]
    fn existing_target_reconciliation_uses_grace_only_when_reusing_running_app() {
        let existing = Reconciliation {
            bundle_id: Some("com.example.App".to_owned()),
            pids_before_request: HashSet::from([100]),
            require_new_pid: false,
        };
        let cold = Reconciliation {
            bundle_id: Some("com.example.App".to_owned()),
            pids_before_request: HashSet::new(),
            require_new_pid: false,
        };
        let new_instance = Reconciliation {
            bundle_id: Some("com.example.App".to_owned()),
            pids_before_request: HashSet::from([100]),
            require_new_pid: true,
        };

        assert!(!EXISTING_TARGET_GRACE.is_zero());
        assert_eq!(existing.grace(), EXISTING_TARGET_GRACE);
        assert_eq!(cold.grace(), Duration::ZERO);
        assert_eq!(new_instance.grace(), Duration::ZERO);
    }

    #[test]
    fn reconciliation_waits_for_grace_window_before_settling() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let grace = Duration::from_millis(40);
        let started = Instant::now();
        let mut polls = 0;

        let result = wait_for_launch_signal(
            rx,
            started + Duration::from_secs(5),
            Duration::from_millis(5),
            grace,
            || {
                polls += 1;
                Some(100)
            },
        );

        let elapsed = started.elapsed();
        assert_eq!(result.unwrap(), 100);
        assert_eq!(polls, 1);
        assert!(elapsed >= grace);
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn cold_launch_and_new_instance_reconcile_without_grace_delay() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut polls = 0;
        let cold = wait_for_launch_signal(
            rx,
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(50),
            reconciliation_grace(false, false),
            || {
                polls += 1;
                Some(100)
            },
        );
        assert_eq!(cold.unwrap(), 100);
        assert_eq!(polls, 1);

        let (_tx, rx) = mpsc::sync_channel(1);
        let before = HashSet::from([100]);
        let mut polls = 0;
        let new_instance = wait_for_launch_signal(
            rx,
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(1),
            reconciliation_grace(true, true),
            || {
                polls += 1;
                let current = if polls == 1 {
                    HashSet::from([100])
                } else {
                    HashSet::from([100, 200])
                };
                reconciliation_pid(&current, &before, true)
            },
        );
        assert_eq!(new_instance.unwrap(), 200);
        assert_eq!(polls, 2);
    }

    #[test]
    fn callback_arriving_during_grace_window_wins_immediately() {
        let (tx, rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            tx.send(Ok(200)).unwrap();
        });
        let mut polls = 0;

        let result = wait_for_launch_signal(
            rx,
            started + Duration::from_secs(10),
            Duration::from_millis(50),
            EXISTING_TARGET_GRACE,
            || {
                polls += 1;
                Some(100)
            },
        );
        sender.join().unwrap();

        assert_eq!(result.unwrap(), 200);
        assert_eq!(polls, 0);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn callback_error_arriving_during_grace_window_wins_over_existing_pid() {
        let (tx, rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            tx.send(Err(LaunchError::Cocoa("denied".to_owned())))
                .unwrap();
        });
        let mut polls = 0;

        let result = wait_for_launch_signal(
            rx,
            started + Duration::from_secs(10),
            Duration::from_millis(50),
            EXISTING_TARGET_GRACE,
            || {
                polls += 1;
                Some(100)
            },
        );
        sender.join().unwrap();

        assert!(matches!(result, Err(LaunchError::Cocoa(message)) if message == "denied"));
        assert_eq!(polls, 0);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn grace_window_clamps_to_shorter_timeout() {
        let timeout = Duration::from_millis(40);

        let (_tx, rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        let mut polls = 0;
        let running = wait_for_launch_signal(
            rx,
            started + timeout,
            Duration::from_millis(5),
            EXISTING_TARGET_GRACE,
            || {
                polls += 1;
                Some(100)
            },
        );
        let elapsed = started.elapsed();
        assert_eq!(running.unwrap(), 100);
        assert_eq!(polls, 1);
        assert!(elapsed >= timeout);
        assert!(elapsed < Duration::from_secs(2));

        let (_tx, rx) = mpsc::sync_channel::<Result<i32, LaunchError>>(1);
        let started = Instant::now();
        let mut polls = 0;
        let timed_out = wait_for_launch_signal(
            rx,
            started + timeout,
            Duration::from_millis(5),
            EXISTING_TARGET_GRACE,
            || {
                polls += 1;
                None
            },
        );
        let elapsed = started.elapsed();
        assert!(matches!(timed_out, Err(LaunchError::Timeout)));
        assert_eq!(polls, 1);
        assert!(elapsed >= timeout);
        assert!(elapsed < Duration::from_secs(2));

        let (_tx, rx) = mpsc::sync_channel(1);
        let mut polls = 0;
        let immediate = wait_for_launch_signal(
            rx,
            Instant::now(),
            Duration::from_millis(5),
            EXISTING_TARGET_GRACE,
            || {
                polls += 1;
                Some(100)
            },
        );
        assert_eq!(immediate.unwrap(), 100);
        assert_eq!(polls, 1);
    }

    #[test]
    fn disconnected_callback_still_waits_for_grace_window() {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(tx);
        let grace = Duration::from_millis(40);
        let started = Instant::now();
        let mut polls = 0;

        let result = wait_for_launch_signal(
            rx,
            started + Duration::from_secs(5),
            Duration::from_millis(5),
            grace,
            || {
                polls += 1;
                Some(100)
            },
        );

        let elapsed = started.elapsed();
        assert_eq!(result.unwrap(), 100);
        assert_eq!(polls, 1);
        assert!(elapsed >= grace);
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn running_existing_app_uses_reopen_event() {
        let event = application_event(true, false);
        assert_eq!(event, ApplicationEvent::Reopen);
        assert_eq!(event.code(), K_AE_REOPEN_APPLICATION);
    }

    #[test]
    fn not_running_app_uses_open_event() {
        let event = application_event(false, false);
        assert_eq!(event, ApplicationEvent::Open);
        assert_eq!(event.code(), K_AE_OPEN_APPLICATION);
    }

    #[test]
    fn new_instance_uses_open_event_even_when_app_is_running() {
        let event = application_event(true, true);
        assert_eq!(event, ApplicationEvent::Open);
        assert_eq!(event.code(), K_AE_OPEN_APPLICATION);
    }

    #[test]
    fn cold_reopen_requires_non_empty_bundle_id_and_single_instance_mode() {
        assert_eq!(
            cold_reopen_bundle_id(Some("com.apple.TextEdit"), false),
            Some("com.apple.TextEdit")
        );
        assert_eq!(
            cold_reopen_bundle_id(Some("com.apple.TextEdit"), true),
            None
        );
        assert_eq!(cold_reopen_bundle_id(Some(""), false), None);
        assert_eq!(cold_reopen_bundle_id(None, false), None);
    }

    #[test]
    fn cold_reopen_targets_only_sole_live_launched_pid() {
        assert!(should_send_cold_reopen(42, &HashSet::from([42])));
        assert!(!should_send_cold_reopen(42, &HashSet::new()));
        assert!(!should_send_cold_reopen(42, &HashSet::from([42, 99])));
        assert!(!should_send_cold_reopen(42, &HashSet::from([99])));
        assert!(!should_send_cold_reopen(0, &HashSet::from([0])));
        assert!(!should_send_cold_reopen(-1, &HashSet::from([-1])));
    }

    #[test]
    fn cold_reopen_finish_timeout_reserves_settle_window_within_remaining_budget() {
        assert_eq!(cold_reopen_finish_timeout(Duration::ZERO), None);
        assert_eq!(cold_reopen_finish_timeout(COLD_WINDOW_SETTLE), None);
        assert_eq!(
            cold_reopen_finish_timeout(COLD_WINDOW_SETTLE + Duration::from_millis(100)),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            cold_reopen_finish_timeout(Duration::from_secs(30)),
            Some(COLD_LAUNCH_FINISH_TIMEOUT)
        );
    }

    #[test]
    fn cold_launch_reopens_after_regular_app_finishes_and_settles_windowless() {
        let mut polls = 0;
        let settle = Duration::from_millis(25);
        let started = Instant::now();
        let outcome = wait_for_cold_launch_window(
            started + Duration::from_secs(10),
            Duration::from_secs(2),
            settle,
            Duration::from_millis(5),
            || {
                polls += 1;
                if polls < 3 {
                    ColdLaunchProbe::Launching
                } else {
                    ColdLaunchProbe::FinishedRegularWindowless
                }
            },
        );
        assert_eq!(outcome, ColdLaunchWindowOutcome::NeedsReopen);
        assert!(started.elapsed() >= settle);
        assert!(polls >= 3);
    }

    #[test]
    fn cold_launch_skips_reopen_when_window_appears_during_settle_or_launch() {
        let mut polls = 0;
        let during_launch = wait_for_cold_launch_window(
            Instant::now() + Duration::from_secs(10),
            Duration::from_secs(2),
            Duration::from_millis(50),
            Duration::from_millis(5),
            || {
                polls += 1;
                if polls == 1 {
                    ColdLaunchProbe::Launching
                } else {
                    ColdLaunchProbe::WindowVisible
                }
            },
        );
        assert_eq!(during_launch, ColdLaunchWindowOutcome::ReadyOrSkip);
        assert_eq!(polls, 2);

        let mut polls = 0;
        let during_settle = wait_for_cold_launch_window(
            Instant::now() + Duration::from_secs(10),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                polls += 1;
                if polls < 3 {
                    ColdLaunchProbe::FinishedRegularWindowless
                } else {
                    ColdLaunchProbe::WindowVisible
                }
            },
        );
        assert_eq!(during_settle, ColdLaunchWindowOutcome::ReadyOrSkip);
        assert_eq!(polls, 3);
    }

    #[test]
    fn cold_launch_skips_reopen_for_exited_background_or_still_launching_apps() {
        for terminal in [ColdLaunchProbe::Exited, ColdLaunchProbe::FinishedBackground] {
            let mut polls = 0;
            let outcome = wait_for_cold_launch_window(
                Instant::now() + Duration::from_secs(10),
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_millis(5),
                || {
                    polls += 1;
                    terminal
                },
            );
            assert_eq!(outcome, ColdLaunchWindowOutcome::ReadyOrSkip);
            assert_eq!(polls, 1);
        }

        let finish = Duration::from_millis(25);
        let started = Instant::now();
        let still_launching = wait_for_cold_launch_window(
            started + Duration::from_secs(10),
            finish,
            Duration::from_secs(2),
            Duration::from_millis(5),
            || ColdLaunchProbe::Launching,
        );
        assert_eq!(still_launching, ColdLaunchWindowOutcome::ReadyOrSkip);
        assert!(started.elapsed() >= finish);
    }

    #[test]
    fn launch_deadline_uses_completion_timeout_or_smaller_caller_limit() {
        assert_eq!(COMPLETION_TIMEOUT, Duration::from_secs(30));

        let started = Instant::now();
        assert_eq!(launch_deadline(started, None), started + COMPLETION_TIMEOUT);
        assert_eq!(
            launch_deadline(started, Some(Duration::from_secs(5))),
            started + Duration::from_secs(5)
        );
        assert_eq!(
            launch_deadline(started, Some(Duration::from_secs(90))),
            started + COMPLETION_TIMEOUT
        );

        let overall = started + Duration::from_millis(100);
        assert_eq!(
            clamped_phase_deadline(started, Duration::from_millis(40), overall),
            started + Duration::from_millis(40)
        );
        assert_eq!(
            clamped_phase_deadline(started, Duration::from_secs(5), overall),
            overall
        );
        assert_eq!(
            clamped_phase_deadline(started, Duration::MAX, overall),
            overall
        );
        assert_eq!(
            clamped_phase_deadline(
                overall + Duration::from_millis(20),
                Duration::from_secs(5),
                overall,
            ),
            overall
        );
        assert_eq!(
            remaining_budget(overall, overall + Duration::from_millis(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn cold_launch_sub_phase_budgets_clamp_to_shared_deadline() {
        let started = Instant::now();
        let total_budget = Duration::from_millis(120);
        let overall_deadline = started + total_budget;
        let budgets = ColdLaunchReopenBudgets {
            finish: COLD_LAUNCH_FINISH_TIMEOUT,
            settle_after_finish: Duration::from_millis(20),
            poll_interval: Duration::from_millis(5),
            reopen: EXISTING_TARGET_GRACE,
        };
        let mut polls = 0;
        let mut observed_reopen_deadline = None;

        let result = run_cold_launch_reopen(
            overall_deadline,
            budgets,
            || {
                polls += 1;
                if polls == 1 {
                    ColdLaunchProbe::Launching
                } else {
                    ColdLaunchProbe::FinishedRegularWindowless
                }
            },
            || Some(42),
            |pid, reopen_deadline| {
                observed_reopen_deadline = Some(reopen_deadline);
                let (_tx, rx) = mpsc::sync_channel::<Result<i32, LaunchError>>(1);
                wait_for_launch_signal(
                    rx,
                    reopen_deadline,
                    Duration::from_millis(5),
                    EXISTING_TARGET_GRACE,
                    || Some(pid),
                )
            },
        );

        let elapsed = started.elapsed();
        assert_eq!(result.unwrap().unwrap(), 42);
        assert_eq!(observed_reopen_deadline, Some(overall_deadline));
        assert!(elapsed >= total_budget);
        assert!(elapsed < Duration::from_secs(2));

        // If a slow probe leaves less than the settle window before the shared
        // deadline, skip settling instead of sleeping past overall_deadline.
        let slow_started = Instant::now();
        let slow_deadline = slow_started + Duration::from_millis(80);
        let mut slow_polls = 0;
        let outcome = wait_for_cold_launch_window(
            slow_deadline,
            Duration::from_secs(2),
            Duration::from_millis(50),
            Duration::from_millis(5),
            || {
                slow_polls += 1;
                std::thread::sleep(Duration::from_millis(45));
                ColdLaunchProbe::FinishedRegularWindowless
            },
        );
        assert_eq!(outcome, ColdLaunchWindowOutcome::ReadyOrSkip);
        assert_eq!(slow_polls, 1);
        assert!(slow_started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn exhausted_deadline_after_phase_one_skips_reopen_and_settle_without_waiting() {
        let started = Instant::now();
        let phase_one_budget = Duration::from_millis(30);
        let overall_deadline = started + phase_one_budget;

        let (_tx, rx) = mpsc::sync_channel::<Result<i32, LaunchError>>(1);
        let pid = wait_for_launch_signal(
            rx,
            overall_deadline,
            Duration::from_millis(5),
            EXISTING_TARGET_GRACE,
            || Some(42),
        )
        .unwrap();
        assert_eq!(pid, 42);

        let after_phase_one = Instant::now();
        let mut probe_calls = 0;
        let mut prepare_calls = 0;
        let mut dispatch_calls = 0;
        let reopened = run_cold_launch_reopen(
            overall_deadline,
            ColdLaunchReopenBudgets {
                finish: Duration::from_secs(5),
                settle_after_finish: Duration::from_secs(5),
                poll_interval: Duration::from_millis(5),
                reopen: Duration::from_secs(5),
            },
            || {
                probe_calls += 1;
                ColdLaunchProbe::FinishedRegularWindowless
            },
            || {
                prepare_calls += 1;
                Some(pid)
            },
            |_, _| {
                dispatch_calls += 1;
            },
        );
        assert_eq!(reopened, None);
        assert_eq!(probe_calls, 0);
        assert_eq!(prepare_calls, 0);
        assert_eq!(dispatch_calls, 0);
        assert!(after_phase_one.elapsed() < Duration::from_millis(200));

        // Exhausting the deadline while preparing reopen also skips dispatch.
        let prep_deadline = Instant::now() + Duration::from_millis(60);
        let mut prep_dispatch_calls = 0;
        let prep_reopened = run_cold_launch_reopen(
            prep_deadline,
            ColdLaunchReopenBudgets {
                finish: Duration::from_secs(2),
                settle_after_finish: Duration::from_millis(10),
                poll_interval: Duration::from_millis(5),
                reopen: Duration::from_secs(5),
            },
            || ColdLaunchProbe::FinishedRegularWindowless,
            || {
                std::thread::sleep(Duration::from_millis(70));
                Some(pid)
            },
            |_, _| {
                prep_dispatch_calls += 1;
            },
        );
        assert_eq!(prep_reopened, None);
        assert_eq!(prep_dispatch_calls, 0);

        // open_in_this_process_until fails immediately when already expired.
        let request = LaunchRequest {
            app: "com.example.App".to_owned(),
            urls: Vec::new(),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            creates_new_instance: false,
            apple_event_bundle_id: None,
            timeout_ms: None,
        };
        assert!(matches!(
            open_in_this_process_until(&request, Instant::now()),
            Err(LaunchError::Timeout)
        ));
    }

    #[test]
    fn normal_cold_launch_with_ample_deadline_runs_full_reopen_and_settle_flow() {
        let started = Instant::now();
        let overall_deadline = launch_deadline(started, None);
        let settle = Duration::from_millis(25);
        let reopen_limit = Duration::from_millis(40);
        let mut probe_calls = 0;
        let mut prepared = false;
        let mut dispatched = false;
        let mut reopen_budget_seen = Duration::ZERO;

        let result = run_cold_launch_reopen(
            overall_deadline,
            ColdLaunchReopenBudgets {
                finish: Duration::from_secs(2),
                settle_after_finish: settle,
                poll_interval: Duration::from_millis(5),
                reopen: reopen_limit,
            },
            || {
                probe_calls += 1;
                if probe_calls < 3 {
                    ColdLaunchProbe::Launching
                } else {
                    ColdLaunchProbe::FinishedRegularWindowless
                }
            },
            || {
                prepared = true;
                Some(77)
            },
            |pid, reopen_deadline| {
                dispatched = true;
                assert!(reopen_deadline < overall_deadline);
                reopen_budget_seen = remaining_budget(reopen_deadline, Instant::now());
                let (tx, rx) = mpsc::sync_channel(1);
                tx.send(Ok(pid)).unwrap();
                wait_for_launch_signal(
                    rx,
                    reopen_deadline,
                    Duration::from_millis(5),
                    EXISTING_TARGET_GRACE,
                    || None,
                )
            },
        );

        let elapsed = started.elapsed();
        assert_eq!(result.unwrap().unwrap(), 77);
        assert!(probe_calls >= 3);
        assert!(prepared);
        assert!(dispatched);
        assert!(reopen_budget_seen > Duration::ZERO);
        assert!(reopen_budget_seen <= reopen_limit);
        assert!(elapsed >= settle);
        assert!(elapsed < Duration::from_secs(2));
    }

    fn test_window(
        pid: i32,
        layer: i32,
        is_on_screen: bool,
        width: f64,
        height: f64,
    ) -> crate::windows::WindowDescription {
        let mut window =
            crate::windows::fixture((pid as u32) * 10 + 1, pid, layer, [0.0, 0.0, width, height]);
        window.is_on_screen = is_on_screen;
        window
    }

    #[test]
    fn visible_layer0_window_predicate_filters_offscreen_tiny_and_non_layer0() {
        assert!(super::is_visible_layer0_window(&test_window(
            10, 0, true, 800.0, 600.0
        )));
        assert!(!super::is_visible_layer0_window(&test_window(
            10, 0, false, 800.0, 600.0
        )));
        assert!(!super::is_visible_layer0_window(&test_window(
            10, 8, true, 800.0, 600.0
        )));
        assert!(!super::is_visible_layer0_window(&test_window(
            10, 0, true, 1.0, 600.0
        )));
        assert!(!super::is_visible_layer0_window(&test_window(
            10, 0, true, 800.0, 1.0
        )));
    }

    #[test]
    fn already_running_visible_window_no_handoff_reuses_without_spawning_helper() {
        let cfg = super::OpenConfig {
            apple_event_bundle_id: Some("com.example.App".to_owned()),
            ..Default::default()
        };
        let mut probed_windows = 0;
        let mut unhidden = Vec::new();
        let mut helper_calls = 0;
        let started = Instant::now();
        let outcome = super::open_application_outcome_with(
            "com.example.App",
            &cfg,
            |_| vec![300, 100, 200],
            |sorted| {
                // Sorted ascending, deduplicated; skips windowless 100 and picks 200.
                assert_eq!(sorted, &[100, 200, 300]);
                super::try_reuse_running_with(
                    sorted,
                    |_| {
                        probed_windows += 1;
                        vec![
                            test_window(100, 0, false, 800.0, 600.0),
                            test_window(200, 0, true, 640.0, 480.0),
                            test_window(300, 0, true, 640.0, 480.0),
                        ]
                    },
                    |pid| pid == 200,
                    |pid| unhidden.push(pid),
                )
            },
            || panic!("fallback_pre_pids should not run on bundle fast path"),
            |_| {
                helper_calls += 1;
                Ok(999)
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            super::OpenOutcome {
                pid: 200,
                reused_running: true,
                cold_launched: false,
            }
        );
        assert_eq!(probed_windows, 1);
        assert_eq!(unhidden, vec![200]);
        assert_eq!(helper_calls, 0);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn already_running_windowless_or_offscreen_app_falls_back_to_helper_reopen() {
        let cfg = super::OpenConfig {
            apple_event_bundle_id: Some("com.example.App".to_owned()),
            ..Default::default()
        };
        let mut helper_requests = Vec::new();
        let outcome = super::open_application_outcome_with(
            "com.example.App",
            &cfg,
            |_| vec![100],
            |sorted| {
                super::try_reuse_running_with(
                    sorted,
                    |_| vec![test_window(100, 0, false, 800.0, 600.0)],
                    |_| true,
                    |_| panic!("must not unhide without a visible layer-0 window"),
                )
            },
            || panic!("fallback_pre_pids should not run"),
            |req| {
                helper_requests.push(req.clone());
                Ok(100)
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            super::OpenOutcome {
                pid: 100,
                reused_running: false,
                cold_launched: false,
            }
        );
        assert_eq!(helper_requests.len(), 1);
        assert_eq!(
            helper_requests[0].apple_event_bundle_id.as_deref(),
            Some("com.example.App")
        );
        assert_eq!(application_event(true, false), ApplicationEvent::Reopen);
    }

    #[test]
    fn cold_launch_skips_window_probe_spawns_helper_and_strips_driver_env() {
        let cfg = super::OpenConfig {
            apple_event_bundle_id: Some("com.example.Cold".to_owned()),
            ..Default::default()
        };
        let mut captured = None;
        let outcome = super::open_application_outcome_with(
            "com.example.Cold",
            &cfg,
            |_| Vec::new(),
            |sorted| {
                super::try_reuse_running_with(
                    sorted,
                    |_| panic!("must not query windows when no process is running"),
                    |_| panic!("must not check liveness when no process is running"),
                    |_| panic!("must not unhide when no process is running"),
                )
            },
            || panic!("fallback_pre_pids should not run"),
            |req| {
                captured = Some(req.clone());
                Ok(4242)
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            super::OpenOutcome {
                pid: 4242,
                reused_running: false,
                cold_launched: true,
            }
        );
        let req = captured.expect("helper must be called on cold launch");
        // LaunchRequest carries only the clean user account environment (no
        // driver/CI secrets leaked from the parent process).
        let expected: std::collections::BTreeMap<String, String> =
            super::super::launch_env::current_user_launch_environment(&cfg.environment)
                .into_iter()
                .collect();
        assert_eq!(req.environment, expected);
        if std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
            assert!(!req.environment.contains_key("CARGO_MANIFEST_DIR"));
        }
        assert_eq!(application_event(false, false), ApplicationEvent::Open);
    }

    #[test]
    fn handoff_options_or_exiting_pid_bypass_reuse_fast_path() {
        let with_args = super::OpenConfig {
            arguments: vec!["--flag".to_owned()],
            apple_event_bundle_id: Some("com.example.App".to_owned()),
            ..Default::default()
        };
        let mut with_env = super::OpenConfig {
            apple_event_bundle_id: Some("com.example.App".to_owned()),
            ..Default::default()
        };
        with_env.environment.insert("K".to_owned(), "V".to_owned());
        let new_instance = super::OpenConfig {
            creates_new_instance: true,
            apple_event_bundle_id: Some("com.example.App".to_owned()),
            ..Default::default()
        };
        let no_bundle = super::OpenConfig::default();

        for (cfg, expected_cold) in [
            (with_args, false),
            (with_env, false),
            (new_instance, true),
            (no_bundle, false),
        ] {
            let mut helper_calls = 0;
            let outcome = super::open_application_outcome_with(
                "com.example.App",
                &cfg,
                |_| panic!("must not probe running bundle pids when fast path is ineligible"),
                |_| panic!("must not reuse when fast path is ineligible"),
                || HashSet::from([100]),
                |_| {
                    helper_calls += 1;
                    Ok(100)
                },
            )
            .unwrap();
            assert_eq!(helper_calls, 1);
            assert!(!outcome.reused_running);
            assert_eq!(outcome.cold_launched, expected_cold);
        }

        // A candidate that exits between window lookup and reuse falls back to the helper.
        let cfg = super::OpenConfig {
            apple_event_bundle_id: Some("com.example.App".to_owned()),
            ..Default::default()
        };
        let mut helper_calls = 0;
        let outcome = super::open_application_outcome_with(
            "com.example.App",
            &cfg,
            |_| vec![100],
            |sorted| {
                super::try_reuse_running_with(
                    sorted,
                    |_| vec![test_window(100, 0, true, 800.0, 600.0)],
                    |_| false,
                    |_| panic!("must not unhide an exited process"),
                )
            },
            HashSet::new,
            |_| {
                helper_calls += 1;
                Ok(200)
            },
        )
        .unwrap();
        assert_eq!(helper_calls, 1);
        assert_eq!(
            outcome,
            super::OpenOutcome {
                pid: 200,
                reused_running: false,
                cold_launched: true,
            }
        );
    }
}

/// Hand-rolled binding for
/// `-[NSAppleEventDescriptor initWithEventClass:eventID:targetDescriptor:returnID:transactionID:]`
/// (and the associated application event constructor) — the selector
/// is not exposed by `objc2-foundation 0.2.2`.
mod apple_event {
    use super::{
        NSAppleEventDescriptor, NSString, Retained, K_ANY_TRANSACTION_ID,
        K_AUTO_GENERATE_RETURN_ID, K_CORE_EVENT_CLASS,
    };
    use objc2::msg_send_id;
    use objc2::rc::Allocated;
    use objc2::ClassType;

    /// Build an `aevt/oapp` or `aevt/rapp` AppleEvent addressed to `bid`.
    pub fn application_event(bid: &str, event_id: u32) -> Retained<NSAppleEventDescriptor> {
        let target_string = NSString::from_str(bid);
        let target: Retained<NSAppleEventDescriptor> =
            unsafe { NSAppleEventDescriptor::descriptorWithBundleIdentifier(&target_string) };

        unsafe {
            let alloc: Allocated<NSAppleEventDescriptor> = NSAppleEventDescriptor::alloc();
            // initWithEventClass:eventID:targetDescriptor:returnID:transactionID:
            let event: Retained<NSAppleEventDescriptor> = msg_send_id![
                alloc,
                initWithEventClass: K_CORE_EVENT_CLASS,
                eventID: event_id,
                targetDescriptor: &*target,
                returnID: K_AUTO_GENERATE_RETURN_ID,
                transactionID: K_ANY_TRANSACTION_ID,
            ];
            event
        }
    }
}
