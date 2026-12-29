// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    apps::{self, nsworkspace::LaunchError, AppInfo, AppLocator, OpenRequest},
    focus::undo::SuppressionLease,
    key_focus_guard::KEY_FOCUS,
};
use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking, UndoWatch},
    os::{is_protected_host, Launch, Launched, Refusal, RefusalCode, WindowRecord},
};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

const WINDOW_WAIT_TIMEOUT: Duration = Duration::from_millis(400);
const WINDOW_WAIT_POLL: Duration = Duration::from_millis(100);

pub(crate) async fn launch(launch: Launch) -> Result<Launched, Refusal> {
    let deadline = apps::nsworkspace::launch_deadline(Instant::now(), None);
    // Every lease and demotion below belongs to this launch: a driver
    // activation after this point is not undone.
    let watch = UndoWatch::arm();
    let (app, bundle_id) = locate(&launch)?;
    let request = open_request(&launch);
    // Opening files can trigger a second activation after startup.
    let slow = !request.is_plain();

    // Guards activations before LaunchServices reports the pid; Finder needs one to open a folder.
    let prior = KEY_FOCUS.prior();
    check_background_urls(
        &request,
        bundle_id.as_deref(),
        prior,
        apps::nsworkspace::running_pids_for_bundle,
    )?;
    let finder = bundle_id
        .as_deref()
        .is_some_and(|id| request.opens_folders_in_finder(id));
    if apps::nsworkspace::remaining_budget(deadline, Instant::now()).is_zero() {
        return Err(failed(&anyhow::Error::new(LaunchError::Timeout)));
    }
    let early = prior
        .filter(|_| !finder)
        .and_then(|prior| KEY_FOCUS.suppress(None, None, prior, "launch_app.pre", watch.clone()));

    let (pid, app, windows) = spawn_blocking(move || {
        let pid = apps::open(app, &request, deadline)?;
        let windows = await_windows(pid, deadline);
        let app = apps::list_running_apps().into_iter().find(|a| a.pid == pid);
        Ok::<_, anyhow::Error>((pid, app, windows))
    })
    .await
    .map_err(Refusal::task)?
    .map_err(|error| failed(&error))?;

    if let Some(prior) = prior.filter(|prior| pid != *prior && watch.is_armed()) {
        keep_in_background(pid, prior, watch, early, slow, deadline).await;
    }
    let inspector = |port| format!("WebKit inspector available on port {port}.");
    let (name, bundle_id) = identity(app.as_ref(), bundle_id.as_deref(), launch.name.as_deref());
    Ok(Launched {
        name,
        bundle_id: Some(bundle_id),
        pid: u32::try_from(pid).ok(),
        // It can exit while its windows or the focus are waited for.
        running: Some(apps::process_exists(pid).is_ok()),
        windows,
        app_pid: None,
        notes: launch
            .webkit_inspector_port
            .map(inspector)
            .into_iter()
            .collect(),
    })
}

fn check_background_urls(
    request: &OpenRequest,
    bundle_id: Option<&str>,
    prior: Option<i32>,
    running_pids: impl FnOnce(&str) -> HashSet<i32>,
) -> Result<(), Refusal> {
    let (Some(id), Some(front)) = (bundle_id, prior) else {
        return Ok(());
    };
    if request.urls.is_empty()
        || request.new_instance
        || !(super::text::is_chromium_identity(id)
            || id.eq_ignore_ascii_case("company.thebrowser.Browser"))
    {
        return Ok(());
    }
    let running = running_pids(id);
    if !running.is_empty() && !running.contains(&front) {
        return Err(Refusal::background(
            "The browser is already running behind another app and activates itself when LaunchServices opens URLs. Navigate in its existing window, use foreground delivery, or request a new instance.",
        ).reason("open_url_would_activate_running_browser"));
    }
    Ok(())
}

fn locate(launch: &Launch) -> Result<(AppLocator, Option<String>), Refusal> {
    let refused =
        |reason, detail| Refusal::new(RefusalCode::OperationFailed, detail).reason(reason);
    if let Some(id) = &launch.bundle_id {
        let app = apps::resolve_bundle_id_to_locator(id).ok_or_else(|| {
            refused(
                "app_not_installed",
                format!("no app with bundle_id '{id}' is installed"),
            )
        })?;
        return Ok((app, Some(id.clone())));
    }
    let name = launch.name.clone().unwrap_or_default();
    let app = apps::locate_by_name(&name).map_err(|miss| {
        let near = miss.suggestions.join(", ");
        match miss.ambiguous {
            true => refused(
                "app_name_ambiguous",
                format!("'{name}' names several apps: {near}"),
            ),
            false if near.is_empty() => refused(
                "app_not_installed",
                format!("no app named '{name}' is installed"),
            ),
            false => refused(
                "app_not_installed",
                format!("no app named '{name}' is installed; the closest are {near}"),
            ),
        }
    })?;
    let id = app.bundle_id();
    match id.as_deref().is_some_and(is_protected_host) {
        true => Err(refused(
            "protected_host",
            "the driver's own host app can't be launched through it".into(),
        )),
        false => Ok((app, id)),
    }
}

fn open_request(launch: &Launch) -> OpenRequest {
    let mut env = HashMap::new();
    if let Some(port) = launch.webkit_inspector_port {
        let server = format!("127.0.0.1:{port}");
        env.insert("WEBKIT_INSPECTOR_SERVER".to_owned(), server);
        env.insert("TAURI_WEBVIEW_AUTOMATION".to_owned(), "1".to_owned());
    }
    OpenRequest {
        urls: launch.urls.clone(),
        arguments: launch.additional_arguments.clone(),
        env,
        new_instance: launch.creates_new_instance,
    }
}

fn background_settle_budget(deadline: Instant, now: Instant, slow: bool) -> Duration {
    let limit = Duration::from_millis(if slow { 2500 } else { 500 });
    apps::nsworkspace::remaining_budget(deadline, now).min(limit)
}

/// Keep the app behind `prior`, whose front it is, while it starts.
async fn keep_in_background(
    pid: i32,
    prior: i32,
    watch: UndoWatch,
    early: Option<SuppressionLease>,
    slow: bool,
    deadline: Instant,
) {
    let lease = |why| KEY_FOCUS.suppress(Some(pid), None, prior, why, watch.clone());
    let in_front = || apps::frontmost_pid_fresh() == Some(pid);
    // Overlap the leases so no notification slips between them.
    let held = lease("launch_app.post");
    drop(early);
    // Electron may raise again 700-2000 ms after an open-file event.
    let settle = background_settle_budget(deadline, Instant::now(), slow);
    if !settle.is_zero() {
        tokio::time::sleep(settle).await;
    }
    drop(held);
    for _ in 0..5 {
        if !watch.is_armed()
            || !in_front()
            || !watch.may_undo(crate::hid_activity::user_switched_recently)
        {
            break;
        }
        apps::reactivate_app(prior);
        let step_budget = apps::nsworkspace::remaining_budget(deadline, Instant::now())
            .min(Duration::from_millis(200));
        if step_budget.is_zero() {
            break;
        }
        // Until the front moved back; the focus change wakes the read.
        let step_deadline = tokio::time::Instant::now() + step_budget;
        loop {
            let before = desktop().snapshot();
            let left = step_deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() || !in_front() {
                break;
            }
            let tick = left.min(Duration::from_millis(50));
            desktop().changed_since(before, tick).await;
        }
    }
    if slow && watch.is_armed() {
        tokio::spawn(async move {
            let _lease =
                KEY_FOCUS.suppress(Some(pid), None, prior, "launch_app.watchdog", watch.clone());
            let period = Duration::from_millis(250);
            watch
                .watch_launch(
                    period,
                    period,
                    Duration::from_secs(8),
                    || apps::frontmost_pid_fresh() == Some(pid),
                    crate::hid_activity::user_switched_recently,
                    || {
                        apps::reactivate_app(prior);
                        false
                    },
                )
                .await;
        });
    }
}

/// LaunchServices answers before WindowServer has the new windows. Those with
/// a title come first: the others are chrome strips more often than not.
fn await_windows(pid: i32, deadline: Instant) -> Vec<WindowRecord> {
    let mut windows = await_windows_with(deadline, WINDOW_WAIT_TIMEOUT, WINDOW_WAIT_POLL, || {
        let mut found = crate::windows::listed_windows(Some(pid), false).windows;
        found.retain(|w| w.bounds.width > 1.0 && w.bounds.height > 1.0);
        crate::windows::prefer_layer0(&mut found);
        (!found.is_empty()).then_some(found)
    });
    windows.sort_by_key(|window| window.title.trim().is_empty());
    windows.iter().map(Into::into).collect()
}

fn await_windows_with<T>(
    deadline: Instant,
    wait_limit: Duration,
    poll_interval: Duration,
    read: impl FnMut() -> Option<Vec<T>>,
) -> Vec<T> {
    let now = Instant::now();
    if now >= deadline {
        return Vec::new();
    }
    let poll_deadline = apps::nsworkspace::clamped_phase_deadline(now, wait_limit, deadline);
    desktop()
        .poll(poll_deadline, poll_interval, read)
        .unwrap_or_default()
}

/// The app's name and bundle id, as it says itself or as the call named it.
fn identity(app: Option<&AppInfo>, id: Option<&str>, name: Option<&str>) -> (String, String) {
    let known = |value: Option<&str>| value.filter(|v| !v.is_empty()).map(str::to_owned);
    let asked = |name: &str| {
        let file = std::path::Path::new(name).file_name();
        let file = file.and_then(|file| file.to_str()).unwrap_or(name);
        file.strip_suffix(".app").unwrap_or(file).to_owned()
    };
    let own_id = known(app.and_then(|app| app.bundle_id.as_deref()));
    let own_name = known(app.map(|app| app.name.as_str()));
    let named = || {
        name.filter(|name| Some(*name) != id)
            .map(asked)
            .or_else(|| known(id.and_then(|id| id.rsplit('.').next())))
    };
    let unknown = || "?".to_owned();
    (
        own_name.or_else(named).unwrap_or_else(unknown),
        own_id
            .or_else(|| id.map(str::to_owned))
            .unwrap_or_else(unknown),
    )
}

/// LaunchServices may still start an app it did not answer for in time.
fn failed(error: &anyhow::Error) -> Refusal {
    let detail = format!("the launch failed: {error:#}");
    let (refusal, reason) = match error.downcast_ref() {
        Some(LaunchError::Cocoa(_)) => (Refusal::failed(detail), "launch_rejected"),
        Some(LaunchError::NoApp) => (Refusal::uncertain(detail), "launch_result_missing"),
        Some(LaunchError::Timeout) => (Refusal::uncertain(detail), "launch_callback_timeout"),
        Some(LaunchError::BadUrl(_)) => (Refusal::failed(detail), "app_url_invalid"),
        Some(LaunchError::Helper(_)) => (Refusal::failed(detail), "launch_helper_failed"),
        None => (Refusal::failed(detail), "launch_failed"),
    };
    refusal.reason(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url_request() -> OpenRequest {
        OpenRequest {
            urls: vec!["https://example.com".into()],
            arguments: Vec::new(),
            env: HashMap::new(),
            new_instance: false,
        }
    }

    #[test]
    fn opening_urls_refuses_only_running_background_chromium_browsers() {
        let request = url_request();
        for id in [
            "com.google.Chrome",
            "org.chromium.Chromium",
            "com.microsoft.edgemac",
            "com.brave.Browser",
            "company.thebrowser.Browser",
            "com.vivaldi.Vivaldi",
        ] {
            let check =
                |prior, running| check_background_urls(&request, Some(id), prior, |_| running);
            let refused = check(Some(1), HashSet::from([2])).unwrap_err();
            let fault = refused.fault().unwrap();
            assert_eq!(fault.code, RefusalCode::BackgroundUnavailable);
            assert_eq!(
                fault.reason,
                Some("open_url_would_activate_running_browser")
            );
            assert!(check(Some(1), HashSet::new()).is_ok());
            assert!(check(Some(1), HashSet::from([1])).is_ok());
            assert!(check(None, HashSet::from([2])).is_ok());
        }
    }

    #[test]
    fn other_launches_do_not_probe_running_browsers() {
        let mut request = url_request();
        let check = |request: &OpenRequest, id| {
            check_background_urls(request, Some(id), Some(1), |_| {
                panic!("unexpected running app lookup")
            })
        };
        for id in [
            "com.apple.finder",
            "com.apple.TextEdit",
            "com.apple.Preview",
            "com.github.Electron",
            "com.microsoft.VSCode",
        ] {
            assert!(check(&request, id).is_ok());
        }
        request.new_instance = true;
        assert!(check(&request, "com.google.Chrome").is_ok());
        request.new_instance = false;
        request.urls.clear();
        assert!(check(&request, "com.google.Chrome").is_ok());
    }

    #[test]
    fn an_app_that_does_not_say_its_name_goes_by_the_one_it_was_launched_by() {
        let named = |id, name| identity(None, id, name);
        assert_eq!(
            named(Some("com.apple.Safari"), None),
            ("Safari".to_owned(), "com.apple.Safari".to_owned())
        );
        assert_eq!(
            named(
                Some("com.example.Editor"),
                Some("/Applications/Example Editor.app")
            ),
            ("Example Editor".to_owned(), "com.example.Editor".to_owned())
        );
        assert_eq!(named(None, None), ("?".to_owned(), "?".to_owned()));
    }

    #[test]
    fn a_launch_services_error_keeps_its_step_under_context() {
        let error = anyhow::Error::new(LaunchError::Timeout).context("Failed to launch a.b");
        let refusal = failed(&error);
        let fault = refusal.fault().unwrap();
        assert_eq!(fault.reason, Some("launch_callback_timeout"));
        assert!(fault.detail.contains("Failed to launch a.b: "), "{refusal}");
    }

    #[test]
    fn await_windows_skips_when_deadline_exhausted_and_clamps_remaining_budget() {
        let mut calls = 0;
        let skipped = await_windows_with(
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(5),
            || {
                calls += 1;
                Some(vec![1])
            },
        );
        assert!(skipped.is_empty());
        assert_eq!(calls, 0);

        let started = Instant::now();
        let budget = Duration::from_millis(60);
        let clamped: Vec<u32> = await_windows_with(
            started + budget,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || None,
        );
        let elapsed = started.elapsed();
        assert!(clamped.is_empty());
        assert!(elapsed >= budget);
        assert!(elapsed < Duration::from_secs(2));

        let mut ready_calls = 0;
        let found = await_windows_with(
            Instant::now() + Duration::from_secs(5),
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                ready_calls += 1;
                (ready_calls >= 2).then_some(vec![7])
            },
        );
        assert_eq!(found, vec![7]);
        assert_eq!(ready_calls, 2);
    }

    #[test]
    fn background_settle_budget_clamps_to_shared_deadline() {
        let now = Instant::now();
        let ample = now + Duration::from_secs(10);
        assert_eq!(
            background_settle_budget(ample, now, false),
            Duration::from_millis(500)
        );
        assert_eq!(
            background_settle_budget(ample, now, true),
            Duration::from_millis(2500)
        );

        let tight = now + Duration::from_millis(120);
        assert_eq!(
            background_settle_budget(tight, now, false),
            Duration::from_millis(120)
        );
        assert_eq!(
            background_settle_budget(tight, now, true),
            Duration::from_millis(120)
        );

        assert_eq!(background_settle_budget(now, now, true), Duration::ZERO);
    }
}
