// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::desktop_state::desktop;
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;
use std::path::PathBuf;

pub(super) async fn launch(launch: cua_driver_core::os_backend::Launch) -> ToolResult {
    // Every lease and demotion below belongs to this launch: a driver
    // activation after this point is not undone.
    let watch = cua_driver_core::desktop_state::UndoWatch::arm();
    let cua_driver_core::os_backend::Launch {
        bundle_id,
        name,
        urls,
        webkit_inspector_port,
        creates_new_instance,
        additional_arguments,
        ..
    } = launch;
    let mut located = None;
    let mut response_bundle_id = bundle_id.clone();
    let response_requested_name = name.clone();
    let urls: Vec<_> = urls.into_iter().map(normalize_launch_url).collect();
    if additional_arguments
        .iter()
        .any(|argument| argument == super::check_permissions::PERMISSIONS_HOST_REQUEST_ARG)
    {
        return protected_host_launch_refusal();
    }
    if bundle_id.is_none() && name.is_none() {
        return ToolResult::error(
            "Provide either bundle_id or name to identify the app to launch.",
        );
    }
    if bundle_id.as_deref().is_some_and(is_cua_driver_bundle_id) {
        return protected_host_launch_refusal();
    }
    if let Some(ref bid) = bundle_id {
        if crate::apps::resolve_bundle_id_to_locator(bid).is_none() {
            return structured_launch_error(
                "APP_NOT_INSTALLED",
                format!("No installed macOS app found for bundle_id '{bid}'."),
                serde_json::json!({ "bundle_id": bid }),
            );
        }
    } else if let Some(n) = name.as_deref() {
        let locator = match crate::apps::locate_by_name(n) {
            Ok(locator) => locator,
            Err(miss) => return name_miss_refusal(n, &miss),
        };
        response_bundle_id = locator.bundle_id();
        if response_bundle_id
            .as_deref()
            .is_some_and(is_cua_driver_bundle_id)
        {
            return protected_host_launch_refusal();
        }
        located = Some(locator);
    }
    if let Some(err) = preflight_file_urls(&urls) {
        return err;
    }

    // Build env dict for webkit inspector.
    let mut env: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(port) = webkit_inspector_port {
        env.insert(
            "WEBKIT_INSPECTOR_SERVER".to_string(),
            format!("127.0.0.1:{port}"),
        );
        env.insert("TAURI_WEBVIEW_AUTOMATION".to_string(), "1".to_string());
    }

    let port_summary = {
        let mut s = String::new();
        if let Some(port) = webkit_inspector_port {
            s.push_str(&format!("\nWebKit inspector available on port {port}."));
        }
        s
    };

    // Guard synchronous activations before LaunchServices reports the pid.
    let prior_frontmost = crate::key_focus_guard::KEY_FOCUS.prior();
    let finder_folder_handoff = response_bundle_id.as_deref().is_some_and(|bundle_id| {
        additional_arguments.is_empty()
            && env.is_empty()
            && !creates_new_instance
            && crate::apps::finder_folder_handoff(bundle_id, &urls)
    });

    // Finder's synchronous folder-open selector must be allowed to activate
    // long enough to perform the request. Use the ordinary targeted
    // post-launch guard to restore the prior foreground app immediately.
    let wildcard_lease = prior_frontmost
        .filter(|_| !finder_folder_handoff)
        .and_then(|prior| {
            crate::key_focus_guard::KEY_FOCUS.suppress(
                None,
                None,
                prior,
                "launch_app.pre",
                watch.clone(),
            )
        });

    // Opening files can trigger a second activation after startup.
    let slow_launch_path = !urls.is_empty()
        || !additional_arguments.is_empty()
        || !env.is_empty()
        || creates_new_instance;

    // Move the launch closure inputs into spawn_blocking. The
    // blocking task returns (pid, app_info, windows). Suppression
    // upgrade happens AFTER the blocking call returns (back on the
    // async runtime), then we sleep holding the targeted lease.
    let launch_result = cua_driver_core::desktop_state::spawn_blocking(move || {
        let pid = if let Some(ref bid) = bundle_id {
            if urls.is_empty()
                && additional_arguments.is_empty()
                && env.is_empty()
                && !creates_new_instance
            {
                crate::apps::launch_app(bid)?
            } else {
                crate::apps::launch_with_urls_by_bundle(
                    bid,
                    &urls,
                    &additional_arguments,
                    &env,
                    creates_new_instance,
                )?
            }
        } else {
            let located = located.expect("a name resolves before launch");
            if urls.is_empty()
                && additional_arguments.is_empty()
                && env.is_empty()
                && !creates_new_instance
            {
                crate::apps::launch_located(located)?
            } else {
                crate::apps::launch_with_urls_located(
                    located,
                    &urls,
                    &additional_arguments,
                    &env,
                    creates_new_instance,
                )?
            }
        };

        // Retry loop: LaunchServices returns before WindowServer has
        // registered the new windows. Poll up to 5x100ms.
        let windows = resolve_windows_for_pid(pid);

        let app_info: Option<crate::apps::AppInfo> = {
            let apps = crate::apps::list_running_apps();
            apps.into_iter().find(|a| a.pid == pid)
        };

        Ok::<_, anyhow::Error>((pid, app_info, windows))
    })
    .await;

    let self_activation_suppressed = match (&launch_result, prior_frontmost) {
        (Ok(Ok((pid, _, _))), Some(prior)) if *pid != prior && watch.is_armed() => {
            Some(protect_launch(*pid, prior, watch, wildcard_lease, slow_launch_path).await)
        }
        _ => None,
    };

    match launch_result {
        Ok(Ok((pid, app_info, windows))) => {
            let (app_name, bid) = response_identity(
                app_info.as_ref(),
                response_bundle_id.as_deref(),
                response_requested_name.as_deref(),
            );

            // The app can exit during the window poll or the focus guard.
            launched(Launched {
                pid,
                running: crate::apps::process_exists(pid).is_ok(),
                app_name,
                bundle_id: bid,
                port_summary,
                windows,
                self_activation_suppressed,
            })
        }
        Ok(Err(e)) => structured_launch_failure(&e),
        Err(e) => ToolResult::error(format!("Task error: {e}")),
    }
}

/// What a launch LaunchServices accepted came to.
struct Launched {
    pid: i32,
    running: bool,
    app_name: String,
    bundle_id: String,
    port_summary: String,
    windows: Vec<crate::windows::WindowInfo>,
    self_activation_suppressed: Option<bool>,
}

fn launched(launched: Launched) -> ToolResult {
    let Launched {
        pid,
        running,
        app_name,
        bundle_id: bid,
        port_summary,
        mut windows,
        self_activation_suppressed,
    } = launched;
    let mut summary = format!("Launched {app_name} (pid {pid}) in background.{port_summary}");
    if !running {
        windows.clear();
        summary = format!(
            "Launched {app_name}, but its process has already exited. {}",
            cua_driver_core::os_backend::LAUNCH_EXITED
        );
    } else if windows.is_empty() {
        summary.push(' ');
        summary.push_str(cua_driver_core::os_backend::LAUNCH_WITHOUT_WINDOW);
    }

    if !windows.is_empty() {
        summary.push_str("\n\nWindows:");
        for w in &windows {
            let title = if w.title.is_empty() {
                "(no title)".to_owned()
            } else {
                format!("\"{}\"", w.title)
            };
            summary.push_str(&format!("\n- {title} [window_id: {}]", w.window_id));
        }
        summary.push_str(&format!(
            "\n→ Call get_window_state(pid: {pid}, window_id) to inspect."
        ));
    }

    let windows_json: Vec<Value> = windows
        .iter()
        .map(super::list_windows::window_record_json)
        .collect();

    let mut structured = serde_json::json!({
        "pid": pid,
        "bundle_id": bid,
        "name": app_name,
        "windows": windows_json,
        "launch_state": launch_state(true, running, !windows.is_empty()),
    });
    // Only emit `self_activation_suppressed` when the
    // belt-and-braces demotion check actually ran. `None`
    // means the launch didn't enter the focus-steal path
    // (no prior frontmost, or pid == prior) — surfacing
    // a stale `false` would be misleading.
    if let Some(suppressed) = self_activation_suppressed {
        structured["self_activation_suppressed"] = serde_json::Value::Bool(suppressed);
    }
    ToolResult::text(summary).with_structured(structured)
}

fn is_cua_driver_bundle_id(bundle_id: &str) -> bool {
    matches!(bundle_id, "com.trycua.driver" | "com.trycua.driver.local")
}

fn protected_host_launch_refusal() -> ToolResult {
    structured_launch_error(
        "PROTECTED_HOST_ENTRYPOINT",
        "launch_app cannot launch Cua Driver's protected host; operating-system permission UI must originate outside the agent tool stream".to_owned(),
        serde_json::json!({}),
    )
}

// ── Blocking helpers ──────────────────────────────────────────────────────────

async fn protect_launch(
    pid: i32,
    prior: i32,
    watch: cua_driver_core::desktop_state::UndoWatch,
    wildcard: Option<crate::focus::undo::SuppressionLease>,
    slow: bool,
) -> bool {
    use std::time::Duration;
    // Overlap the leases so no notification slips between them.
    let lease = crate::key_focus_guard::KEY_FOCUS.suppress(
        Some(pid),
        None,
        prior,
        "launch_app.post",
        watch.clone(),
    );
    drop(wildcard);
    // Electron may raise again 700–2000 ms after an open-file event.
    tokio::time::sleep(Duration::from_millis(if slow { 2500 } else { 500 })).await;
    drop(lease);
    for _ in 0..5 {
        if !watch.is_armed()
            || crate::apps::frontmost_pid_fresh() != Some(pid)
            || !watch.may_undo(crate::hid_activity::user_switched_recently)
        {
            break;
        }
        crate::apps::reactivate_app(prior);
        // Until the front moved back; the focus change wakes the read.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        loop {
            let before = desktop().snapshot();
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() || crate::apps::frontmost_pid_fresh() != Some(pid) {
                break;
            }
            let tick = left.min(Duration::from_millis(50));
            desktop().changed_since(before, tick).await;
        }
    }
    let suppressed = crate::apps::frontmost_pid_fresh() != Some(pid);
    if slow && watch.is_armed() {
        tokio::spawn(async move {
            let _lease = crate::key_focus_guard::KEY_FOCUS.suppress(
                Some(pid),
                None,
                prior,
                "launch_app.watchdog",
                watch.clone(),
            );
            let period = Duration::from_millis(250);
            watch
                .watch_launch(
                    period,
                    period,
                    Duration::from_secs(8),
                    || crate::apps::frontmost_pid_fresh() == Some(pid),
                    crate::hid_activity::user_switched_recently,
                    || {
                        crate::apps::reactivate_app(prior);
                        false
                    },
                )
                .await;
        });
    }
    suppressed
}

fn resolve_windows_for_pid(pid: i32) -> Vec<crate::windows::WindowInfo> {
    use std::time::Duration;
    let deadline = std::time::Instant::now() + Duration::from_millis(400);
    let listed = desktop().poll(deadline, Duration::from_millis(100), || {
        let mut found = crate::windows::pid_windows_with_space_snapshot(pid, false).windows;
        found.retain(|w| w.bounds.width > 1.0 && w.bounds.height > 1.0);
        crate::windows::prefer_layer0(&mut found);
        (!found.is_empty()).then_some(found)
    });
    let mut windows = listed.unwrap_or_default();
    rank_launch_windows(&mut windows);
    windows
}

fn rank_launch_windows(windows: &mut [crate::windows::WindowInfo]) {
    windows.sort_by_key(|window| std::cmp::Reverse(!window.title.trim().is_empty()));
}

/// A name that resolves to no app is `APP_NOT_INSTALLED`, one that fits
/// several equally well `APP_NAME_AMBIGUOUS`; both carry the closest names.
fn name_miss_refusal(name: &str, miss: &cua_driver_core::app_names::NameMiss) -> ToolResult {
    structured_launch_error(
        if miss.ambiguous {
            "APP_NAME_AMBIGUOUS"
        } else {
            "APP_NOT_INSTALLED"
        },
        crate::apps::name_miss_message(name, miss),
        serde_json::json!({ "name": name, "suggestions": miss.suggestions }),
    )
}

fn structured_launch_error(code: &str, message: String, details: serde_json::Value) -> ToolResult {
    let mut payload = serde_json::json!({
        "error": code,
    });

    match details {
        serde_json::Value::Object(details) => {
            if let serde_json::Value::Object(payload) = &mut payload {
                payload.extend(details);
            }
        }
        details => {
            if let serde_json::Value::Object(payload) = &mut payload {
                payload.insert("details".to_string(), details);
            }
        }
    }

    ToolResult::error(message).with_structured(payload)
}

fn launch_state(requested: bool, process_running: bool, window_ready: bool) -> serde_json::Value {
    serde_json::json!({
        "requested": requested,
        "process_running": process_running,
        "window_ready": window_ready,
    })
}

fn response_identity(
    app_info: Option<&crate::apps::AppInfo>,
    requested_bundle_id: Option<&str>,
    requested_name: Option<&str>,
) -> (String, String) {
    let bundle_id = app_info
        .and_then(|app| app.bundle_id.as_deref())
        .filter(|value| !value.is_empty())
        .or(requested_bundle_id)
        .unwrap_or("?")
        .to_owned();

    let name = app_info
        .map(|app| app.name.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| requested_app_name(requested_name, requested_bundle_id));

    (name, bundle_id)
}

fn requested_app_name(requested_name: Option<&str>, requested_bundle_id: Option<&str>) -> String {
    if let Some(name) = requested_name.filter(|name| Some(*name) != requested_bundle_id) {
        let file_name = std::path::Path::new(name)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(name);
        return file_name
            .strip_suffix(".app")
            .unwrap_or(file_name)
            .to_owned();
    }

    requested_bundle_id
        .and_then(|bundle_id| bundle_id.rsplit('.').next())
        .filter(|name| !name.is_empty())
        .unwrap_or("?")
        .to_owned()
}

fn structured_launch_failure(error: &anyhow::Error) -> ToolResult {
    use crate::apps::nsworkspace::LaunchError;

    let (code, requested) = if let Some(launch_error) = error.downcast_ref::<LaunchError>() {
        match launch_error {
            LaunchError::Cocoa(_) => ("NSWORKSPACE_LAUNCH_FAILED", true),
            LaunchError::NoApp => ("LAUNCH_RESULT_MISSING", true),
            LaunchError::Timeout => ("LAUNCH_CALLBACK_TIMEOUT", true),
            LaunchError::BadUrl(_) => ("APP_URL_INVALID", false),
            // The clean launch process did not start or did not answer, so
            // no launch is known to have been requested.
            LaunchError::Helper(_) => ("LAUNCH_HELPER_FAILED", false),
        }
    } else {
        ("LAUNCH_FAILED", false)
    };

    structured_launch_error(
        code,
        format!("Launch failed: {error:#}"),
        serde_json::json!({
            "launch_state": launch_state(requested, false, false),
        }),
    )
}

fn preflight_file_urls(urls: &[String]) -> Option<ToolResult> {
    for raw in urls {
        let Some(path) = local_file_target(raw) else {
            continue;
        };
        if !path.exists() {
            return Some(structured_launch_error(
                "FILE_NOT_FOUND",
                format!(
                    "Local launch_app url target does not exist: {}",
                    path.display()
                ),
                serde_json::json!({
                    "url": raw,
                    "path": path.display().to_string(),
                }),
            ));
        }
    }
    None
}

fn normalize_launch_url(raw: String) -> String {
    local_file_target(&raw)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or(raw)
}

fn local_file_target(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return Some(PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("file://") {
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode_path(path);
        return Some(expand_tilde(&decoded));
    }
    let looks_like_url = raw.contains(':') && !raw.starts_with('/') && !raw.starts_with('~');
    if looks_like_url {
        return None;
    }
    Some(expand_tilde(raw))
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

fn percent_decode_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                decoded.push((high << 4) | low);
                i += 3;
                continue;
            }
        }

        decoded.push(bytes[i]);
        i += 1;
    }

    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_cua_driver_bundle_id, launched, local_file_target, name_miss_refusal,
        normalize_launch_url, preflight_file_urls, rank_launch_windows, response_identity,
        structured_launch_failure, Launched,
    };
    use cua_driver_core::app_names::NameMiss;
    use cua_driver_core::tool::Tool;
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn a_name_two_apps_answer_to_is_refused_with_both() {
        let result = name_miss_refusal(
            "Adobe InDesign",
            &NameMiss {
                ambiguous: true,
                suggestions: vec!["Adobe InDesign 2025".into(), "Adobe InDesign 2026".into()],
            },
        );
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured error");
        assert_eq!(structured["error"], "APP_NAME_AMBIGUOUS");
        assert_eq!(
            structured["suggestions"],
            json!(["Adobe InDesign 2025", "Adobe InDesign 2026"])
        );

        let result = name_miss_refusal(
            "note",
            &NameMiss {
                ambiguous: false,
                suggestions: vec!["Keynote".into()],
            },
        );
        let structured = result.structured_content.expect("structured error");
        assert_eq!(structured["error"], "APP_NOT_INSTALLED");
        assert_eq!(structured["suggestions"], json!(["Keynote"]));
    }

    /// #10334: `process_running` comes from the process, not from the launch
    /// request having been accepted.
    #[test]
    fn an_app_that_has_exited_is_not_reported_running() {
        let report = |pid, windows| {
            launched(Launched {
                pid,
                running: crate::apps::process_exists(pid).is_ok(),
                app_name: "ExitNow".into(),
                bundle_id: "com.example.ExitNow".into(),
                port_summary: String::new(),
                windows,
                self_activation_suppressed: None,
            })
        };
        // Gone before the call returned: LaunchServices still gives its pid.
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let exited = child.id() as i32;
        child.wait().unwrap();
        // Gone before LaunchServices answered: it reports -1.
        for pid in [-1, exited] {
            let result = report(pid, vec![window(7, "Gone", 300., 200.)]);
            let text = format!("{:?}", result.content);
            assert!(text.contains("already exited"), "{text}");
            let data = result.structured_content.unwrap();
            assert_eq!(data["launch_state"]["process_running"], false, "{pid}");
            assert_eq!(data["launch_state"]["window_ready"], false, "{pid}");
            assert_eq!(data["windows"], json!([]), "{pid}");
        }
        let alive = report(std::process::id() as i32, vec![]);
        let text = format!("{:?}", alive.content);
        assert!(text.contains("list_windows"), "{text}");
        let data = alive.structured_content.unwrap();
        assert_eq!(data["launch_state"]["process_running"], true);
        assert_eq!(data["launch_state"]["window_ready"], false);
    }

    fn window(window_id: u32, title: &str, width: f64, height: f64) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid: 42,
            app_name: "Calculator".to_owned(),
            title: title.to_owned(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width,
                height,
            },
            layer: 0,
            z_index: Some(window_id as usize),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        }
    }

    #[test]
    fn launch_windows_prefer_titled_document_windows_over_chrome_strips() {
        let mut windows = vec![
            window(10174, "", 1470.0, 33.0),
            window(10169, "", 1920.0, 30.0),
            window(10166, "Calculator", 674.0, 408.0),
        ];

        rank_launch_windows(&mut windows);

        assert_eq!(
            windows
                .iter()
                .map(|window| window.window_id)
                .collect::<Vec<_>>(),
            vec![10166, 10174, 10169]
        );
    }

    #[test]
    fn launch_window_ranking_preserves_window_server_order_within_groups() {
        let mut windows = vec![
            window(3, "New small document", 300.0, 200.0),
            window(2, "Old large document", 1200.0, 900.0),
            window(1, "", 1920.0, 30.0),
        ];

        rank_launch_windows(&mut windows);

        assert_eq!(
            windows
                .iter()
                .map(|window| window.window_id)
                .collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
    }

    #[test]
    fn local_file_target_treats_plain_paths_as_files() {
        assert_eq!(
            local_file_target("/tmp/does-not-exist.md"),
            Some(PathBuf::from("/tmp/does-not-exist.md"))
        );
        assert_eq!(
            local_file_target("relative/path.md"),
            Some(PathBuf::from("relative/path.md"))
        );
    }

    #[test]
    fn launch_url_normalization_expands_home_relative_paths() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set for macOS"));

        assert_eq!(
            PathBuf::from(normalize_launch_url("~/Desktop/BenchInbox".to_owned())),
            home.join("Desktop/BenchInbox")
        );
        assert_eq!(
            normalize_launch_url("https://example.com".to_owned()),
            "https://example.com"
        );
    }

    #[test]
    fn local_file_target_skips_remote_and_custom_schemes() {
        assert_eq!(local_file_target("https://example.com"), None);
        assert_eq!(local_file_target("about:blank"), None);
        assert_eq!(local_file_target("myapp://open/item"), None);
    }

    #[test]
    fn preflight_file_urls_returns_structured_file_not_found() {
        let missing = "/tmp/cua-driver-definitely-missing-file-for-test.md".to_string();
        let result = preflight_file_urls(&[missing]).expect("missing file should error");
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured error");
        assert_eq!(structured["error"], "FILE_NOT_FOUND");
        assert_eq!(
            structured["path"],
            "/tmp/cua-driver-definitely-missing-file-for-test.md"
        );
        assert!(structured.get("details").is_none());
    }

    #[test]
    fn local_file_target_percent_decodes_file_urls_before_path_checks() {
        assert_eq!(
            local_file_target("file:///tmp/My%20Doc.txt"),
            Some(PathBuf::from("/tmp/My Doc.txt"))
        );
        assert_eq!(
            local_file_target("file://localhost/tmp/%E2%9C%93.txt"),
            Some(PathBuf::from("/tmp/✓.txt"))
        );
    }

    #[test]
    fn recognizes_release_and_local_protected_host_bundle_ids() {
        assert!(is_cua_driver_bundle_id("com.trycua.driver"));
        assert!(is_cua_driver_bundle_id("com.trycua.driver.local"));
        assert!(!is_cua_driver_bundle_id("com.trycua.harness.tauri"));
    }

    #[test]
    fn launch_timeout_reports_requested_without_process_or_window() {
        let error = anyhow::Error::new(crate::apps::nsworkspace::LaunchError::Timeout)
            .context("Failed to launch com.example.App");
        let result = structured_launch_failure(&error);
        let structured = result.structured_content.expect("structured error");

        assert_eq!(result.is_error, Some(true));
        assert_eq!(structured["error"], "LAUNCH_CALLBACK_TIMEOUT");
        assert_eq!(structured["launch_state"]["requested"], true);
        assert_eq!(structured["launch_state"]["process_running"], false);
        assert_eq!(structured["launch_state"]["window_ready"], false);
    }

    #[test]
    fn invalid_url_reports_request_was_not_sent() {
        let error = anyhow::Error::new(crate::apps::nsworkspace::LaunchError::BadUrl(
            "bad url".to_owned(),
        ))
        .context("Failed to launch com.example.App");
        let result = structured_launch_failure(&error);
        let structured = result.structured_content.expect("structured error");

        assert_eq!(structured["error"], "APP_URL_INVALID");
        assert_eq!(structured["launch_state"]["requested"], false);
        assert_eq!(structured["launch_state"]["process_running"], false);
        assert_eq!(structured["launch_state"]["window_ready"], false);
    }

    #[test]
    fn launch_helper_failure_reports_request_was_not_sent() {
        let error = anyhow::Error::new(crate::apps::nsworkspace::LaunchError::Helper(
            "cannot start launch helper".to_owned(),
        ))
        .context("Failed to launch com.example.App");
        let result = structured_launch_failure(&error);
        let structured = result.structured_content.expect("structured error");

        assert_eq!(structured["error"], "LAUNCH_HELPER_FAILED");
        assert_eq!(structured["launch_state"]["requested"], false);
    }

    #[test]
    fn process_only_response_falls_back_to_requested_identity() {
        assert_eq!(
            response_identity(None, Some("com.apple.Safari"), None),
            ("Safari".to_owned(), "com.apple.Safari".to_owned())
        );
        assert_eq!(
            response_identity(
                None,
                Some("com.example.Editor"),
                Some("/Applications/Example Editor.app"),
            ),
            ("Example Editor".to_owned(), "com.example.Editor".to_owned())
        );
    }

    #[tokio::test]
    async fn launch_app_cannot_reach_private_permission_host_entrypoint() {
        let result = std::sync::Arc::new(crate::tools::ToolState::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Launch)
            .invoke(json!({
                "bundle_id": "com.example.not-installed",
                "additional_arguments": [
                    "__permissions-host-request",
                    "--result-file",
                    "/tmp/cua-driver-permissions-forged.json"
                ]
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["error"],
            "PROTECTED_HOST_ENTRYPOINT"
        );

        let result = std::sync::Arc::new(crate::tools::ToolState::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Launch)
            .invoke(json!({ "bundle_id": "com.trycua.driver" }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["error"],
            "PROTECTED_HOST_ENTRYPOINT"
        );
    }
}
