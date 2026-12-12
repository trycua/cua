// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::path::PathBuf;

pub struct LaunchAppTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "launch_app".into(),
        description:
            "Launch a macOS app in the background — the target does NOT come to the foreground.\n\n\
             Provide either `bundle_id` (preferred — unambiguous, e.g. `com.apple.calculator`) \
             or `name` (e.g. \"Calculator\", or the absolute `.app` path from `list_apps` \
             `launch_path`). If both are given, bundle_id wins.\n\n\
             Optional `urls` are handed to the app as open targets — for Finder, pass a folder \
             path to open a backgrounded Finder window there.\n\n\
             Browser DevTools setup belongs to `browser_prepare`, which can prove that a \
             separate isolated profile is driver-owned before enabling CDP.\n\n\
             Optional `webkit_inspector_port`: opens a WebKit inspector server on the specified \
             port (sets WEBKIT_INSPECTOR_SERVER=127.0.0.1:N + TAURI_WEBVIEW_AUTOMATION=1). \
             Use this for Tauri/WebKit-based apps.\n\n\
             Optional `creates_new_application_instance`: when true, forces a new app instance \
             even if one is already running (passes -n to open). Reach for this when another \
             agent or session may drive the SAME app concurrently — it returns a fresh pid + \
             window so each session acts on its own isolated window instead of clobbering one \
             shared instance. Without it, single-instance apps (Calculator, many utilities) hand \
             every caller the same window, so two sessions fight over it.\n\n\
             Optional `additional_arguments`: extra argv strings appended after --args.\n\n\
             Optional `chromium_background_flags` (default false): for a Chromium-based browser \
             or Electron app, adds `--force-renderer-accessibility` and \
             `--disable-backgrounding-occluded-windows` to the launch arguments so a window \
             that opens off the current Space or occluded keeps painting and exposes its full \
             web accessibility tree. Launch flags reach only a fresh process: when the app is \
             already running, macOS hands the request to the running process and the flags are \
             not applied. The response then reports `chromium_background_flags.applied: false` \
             with `reason: \"already_running\"`; quit the app and launch it again, or use \
             `browser_prepare` for a separate isolated profile.\n\n\
             Returns the launched app's pid, bundle_id, name, and a `windows` array \
             (same shape as `list_windows`) so callers can skip an extra round-trip before \
             `get_window_state(pid, window_id)`. `launch_state` distinguishes whether the \
             request was sent, the process is running, and a window is ready. When the \
             focus-steal belt-and-braces \
             demotion check ran (target pid ≠ prior frontmost), the response also includes \
             `self_activation_suppressed: bool` — true if focus stayed with the prior \
             frontmost, false if the launched app held focus despite the re-demote attempt."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "bundle_id": {
                    "type": "string",
                    "description": "App bundle identifier, e.g. com.apple.calculator. Preferred over name."
                },
                "name": {
                    "type": "string",
                    "description": "App display name, or absolute path to a .app bundle (e.g. launch_path from list_apps). Used only when bundle_id is absent."
                },
                "urls": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional file paths or URLs to open with the app (e.g. a folder path for Finder)."
                },
                "webkit_inspector_port": {
                    "type": "integer",
                    "description": "Open a WebKit inspector server on this port (sets WEBKIT_INSPECTOR_SERVER env var)."
                },
                "creates_new_application_instance": {
                    "type": "boolean",
                    "description": "When true, force a new app instance even if already running (open -n). Use for concurrent multi-agent/multi-session work so each session gets an isolated instance + window instead of sharing one — on single-instance apps (e.g. Calculator) every caller otherwise gets the same window and the sessions clobber each other."
                },
                "additional_arguments": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Extra arguments appended after --args when launching."
                },
                "chromium_background_flags": {
                    "type": "boolean",
                    "description": "When true, add --force-renderer-accessibility and --disable-backgrounding-occluded-windows for a Chromium-based browser or Electron app, so a background or off-Space window keeps painting and exposing its web accessibility tree. Applies only when the launch starts a fresh process; an already-running app keeps the flags it started with. Default false."
                }
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: true,
    })
}

#[async_trait]
impl Tool for LaunchAppTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        crate::focus_arbiter::note_intentional();
        // Every lease and demotion below belongs to this launch: a driver
        // activation after this point is not undone.
        let watch = crate::focus_arbiter::UndoWatch::arm();
        let bundle_id = args.opt_str("bundle_id");
        let name = args.opt_str("name");
        let mut located = None;
        let mut response_bundle_id = bundle_id.clone();
        let response_requested_name = name.clone();
        let urls: Vec<String> = args
            .str_array("urls")
            .into_iter()
            .map(normalize_launch_url)
            .collect();
        if args.get("cdp_debugging_port").is_some() {
            return ToolResult::error(
                "cdp_debugging_port moved to browser_prepare so DevTools is never enabled on an unproven user profile",
            );
        }
        let webkit_inspector_port = args.opt_u64("webkit_inspector_port").map(|v| v as u16);
        let creates_new_instance = args.bool_or("creates_new_application_instance", false);
        let mut additional_arguments: Vec<String> = args.str_array("additional_arguments");
        let chromium_background_flags = args.bool_or("chromium_background_flags", false);
        if additional_arguments
            .iter()
            .any(|argument| argument == super::check_permissions::PERMISSIONS_HOST_REQUEST_ARG)
        {
            return protected_host_launch_refusal();
        }
        if additional_arguments
            .iter()
            .any(|argument| cua_driver_core::launch_guard::contains_remote_debugging_flag(argument))
        {
            return ToolResult::error(
                cua_driver_core::launch_guard::REMOTE_DEBUGGING_LAUNCH_REFUSAL,
            );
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

        // Launch flags reach only a fresh process, so note when the launch
        // began: a launch that resolves to a process started before it handed
        // the request to a running app that keeps its original argv.
        let launch_started = chromium_background_flags.then(|| {
            add_chromium_background_flags(&mut additional_arguments);
            now_stamp()
        });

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

        // ── Layer-3 focus-steal suppression (3-phase wrap) ───────────────
        //
        // Captures the prior frontmost pid, arms a wildcard suppression
        // BEFORE the launch (covers self-activations the target fires
        // synchronously during `open()`), then upgrades to a targeted
        // suppression keyed to the actual launched pid. Briefly holds
        // BOTH leases so a self-activation arriving in the wildcard→
        // targeted gap is still caught — that race is what hoang17's
        // Swift PR #1521 explicitly fixes; we do not regress it here.
        //
        // After 500ms (enough for `applicationDidFinishLaunching` +
        // any reflex `NSApp.activate(...)` to fire and get suppressed)
        // both leases are dropped. The belt-and-braces step at the end
        // re-activates the prior frontmost if the target is still
        // frontmost — handles the intra-`open()` synchronous activation
        // that fired before we could arm with the real pid.
        let prior_frontmost = crate::apps::frontmost_pid();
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
            .map(|prior| {
                crate::focus_steal::FocusStealPreventer::begin_suppression_for(
                    None,
                    prior,
                    "LaunchAppTool.pre",
                    watch.clone(),
                )
            });

        // Predicate captured BEFORE moving inputs into spawn_blocking.
        // Same condition that selects the `openURLs:withApplicationAtURL:`
        // chain over the simpler `openApplicationAtURL:` path. Used after
        // the spawn returns to size the suppression window — the slow
        // path triggers a SECOND activation when the file-open delivers,
        // which lands AFTER the bundle-only-launch activation window.
        let slow_launch_path = !urls.is_empty()
            || !additional_arguments.is_empty()
            || !env.is_empty()
            || creates_new_instance;

        // Move the launch closure inputs into spawn_blocking. The
        // blocking task returns (pid, app_info, windows). Suppression
        // upgrade happens AFTER the blocking call returns (back on the
        // async runtime), then we sleep holding the targeted lease.
        let launch_result = tokio::task::spawn_blocking(move || {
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

        // Upgrade to targeted suppression now that we know the real pid.
        // Keep the wildcard lease alive until immediately AFTER we've
        // armed the targeted one — that's the PR #1521 overlap window.
        //
        // `self_activation_suppressed` is the outcome of the belt-and-
        // braces demotion check: `None` when the check didn't run
        // (no prior frontmost / launch failed / pid == prior), `Some(true)`
        // when the target was NOT frontmost after the suppression window
        // (or we successfully re-demoted it), `Some(false)` when the
        // re-demote failed and the target is still stealing focus.
        // Surfaced in the structured response so callers can observe
        // whether focus-steal prevention actually held.
        let mut self_activation_suppressed: Option<bool> = None;
        if let Ok(Ok((pid, _, _))) = &launch_result {
            if let Some(prior) = prior_frontmost {
                if *pid != prior {
                    let targeted_lease =
                        crate::focus_steal::FocusStealPreventer::begin_suppression_for(
                            Some(*pid),
                            prior,
                            "LaunchAppTool.post",
                            watch.clone(),
                        );
                    // Now safe to drop the wildcard — targeted is armed.
                    drop(wildcard_lease);
                    // Hold the targeted lease long enough to cover the
                    // ENTIRE post-launch activation window.
                    //
                    // - Fast path (bundle-only launch, no urls/args/env):
                    //   500ms covers `applicationDidFinishLaunching` plus
                    //   any reflex `NSApp.activate(...)`. Matches Swift
                    //   LaunchAppTool.swift exactly.
                    //
                    // - Slow path (urls / additional_arguments / env /
                    //   creates_new_instance): 2500ms. The slow-path
                    //   `openURLs:withApplicationAtURL:` chain triggers a
                    //   second activation when the file-open delivers to
                    //   the just-launched app — Electron apps (VSCode,
                    //   Cursor, Slack) re-`app.focus()` from inside their
                    //   `open-file` JS handler, AFTER our 500ms window
                    //   would have already closed. Empirically VSCode's
                    //   late activation can land anywhere from ~700ms to
                    //   ~2000ms after the openURLs return. The observer-
                    //   based lease catches any activation that lands
                    //   WHILE held, so widening the window converts the
                    //   late activation from a contract violation into
                    //   another auto-demote.
                    let window_ms: u64 = if slow_launch_path { 2500 } else { 500 };
                    tokio::time::sleep(std::time::Duration::from_millis(window_ms)).await;
                    drop(targeted_lease);

                    // Belt-and-braces LOOP: if the target ever pops back
                    // to the foreground after the lease drops (rare —
                    // observer already covered the suppression window —
                    // but happens when the activation fires literally on
                    // the same tokio tick the lease dropped), demote it.
                    // Loop 5x200ms = 1s of post-window coverage. Each
                    // iteration is cheap (one frontmost_pid + maybe one
                    // reactivate_app call) so this stays well under the
                    // RPC budget even when the demote keeps working.
                    let mut demotion_succeeded = true;
                    for _ in 0..5 {
                        let frontmost_now = crate::apps::frontmost_pid();
                        if frontmost_now != Some(*pid) {
                            // Not frontmost — nothing to do this tick.
                            continue;
                        }
                        // The driver or the user fronted it: stand down.
                        if watch.decide() == crate::focus_arbiter::Decision::Leave {
                            break;
                        }
                        let activated = crate::apps::reactivate_app(prior);
                        let still_frontmost = crate::apps::frontmost_pid() == Some(*pid);
                        if still_frontmost {
                            tracing::warn!(
                                target: "platform_macos::tools::launch_app",
                                launched_pid = *pid,
                                prior_pid = prior,
                                activate_pid_returned = activated,
                                "belt-and-braces demotion iteration failed: \
                                 launched app remained frontmost after \
                                 re-activating prior — will retry"
                            );
                            demotion_succeeded = false;
                        } else {
                            demotion_succeeded = true;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    // Final in-call state determines the structured response.
                    let final_frontmost = crate::apps::frontmost_pid();
                    self_activation_suppressed =
                        Some(final_frontmost != Some(*pid) && demotion_succeeded);

                    // Detached late-activation watchdog (slow path only).
                    //
                    // Why: Electron apps with no workspace open (cold-
                    // launched VSCode / Cursor / Slack with a file URL)
                    // re-activate AGAIN when their Welcome window
                    // finishes loading — empirically 4-8 seconds after
                    // the `openURLs:withApplicationAtURL:` call returns.
                    // That's well past the in-call suppression window
                    // and any reasonable extension of it that an agent
                    // workflow would tolerate as caller latency.
                    //
                    // Solution: hold a fresh observer-backed lease in
                    // the background for ~8s, demoting if the launched
                    // pid pops back. The caller doesn't wait — the tool
                    // already returned its honest `self_activation_
                    // suppressed` for the in-call window. The detached
                    // task just keeps the no-foreground-steal contract
                    // honored past the RPC boundary.
                    //
                    // Note on process lifecycle: this watchdog only runs
                    // when the tokio runtime stays alive — i.e. in the
                    // long-running `cua-driver mcp` / `cua-driver serve`
                    // daemon modes. The one-shot `cua-driver call` mode
                    // exits as soon as the tool returns, taking the
                    // detached task with it. Acceptable because the
                    // contract is "no foreground steal during a session
                    // the agent is driving" — `cua-driver call` doesn't
                    // have a session that outlives the call.
                    //
                    // Tradeoffs:
                    // - Caller latency unchanged (~2.5s for slow path).
                    // - Total observer coverage: ~10.5s post-launch.
                    // - CPU: the observer fires per activation event,
                    //   not per poll; the 250ms tick is just for the
                    //   manual belt-and-braces demote. Cheap.
                    // - If a legitimate user click activates Code while
                    //   the watchdog is alive, we'll demote them. Worst
                    //   case ~10s of "I clicked Code and it didn't come
                    //   forward" — acceptable trade for an automation
                    //   scenario where the agent just launched it.
                    if slow_launch_path {
                        let launched_pid = *pid;
                        let prior_pid = prior;
                        tokio::spawn(async move {
                            let _lease =
                                crate::focus_steal::FocusStealPreventer::begin_suppression_for(
                                    Some(launched_pid),
                                    prior_pid,
                                    "LaunchAppTool.watchdog",
                                    watch.clone(),
                                );
                            let mut late_activations = 0u32;
                            for _ in 0..32 {
                                // 32 × 250ms = 8s
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                if crate::apps::frontmost_pid() != Some(launched_pid) {
                                    continue;
                                }
                                // The driver activated an app since, or the
                                // user just switched to it: stand down.
                                if watch.decide() == crate::focus_arbiter::Decision::Leave {
                                    break;
                                }
                                late_activations += 1;
                                let _ = crate::apps::reactivate_app(prior_pid);
                            }
                            if late_activations > 0 {
                                tracing::warn!(
                                    target: "platform_macos::tools::launch_app",
                                    launched_pid,
                                    prior_pid,
                                    late_activations,
                                    "watchdog demoted post-RPC late activations \
                                     — slow-path window may need tuning"
                                );
                            }
                        });
                    }
                } else {
                    // pid == prior frontmost (re-launch of an already-
                    // frontmost app). Just drop the wildcard.
                    drop(wildcard_lease);
                }
            }
        } else {
            // Launch failed; just drop the lease.
            drop(wildcard_lease);
        }

        match launch_result {
            Ok(Ok((pid, app_info, windows))) => {
                let (app_name, bid) = response_identity(
                    app_info.as_ref(),
                    response_bundle_id.as_deref(),
                    response_requested_name.as_deref(),
                );

                let mut summary =
                    format!("Launched {app_name} (pid {pid}) in background.{port_summary}");
                let chromium_flags = launch_started.map(|started| {
                    chromium_background_flags_outcome(
                        crate::ax::enablement::process_start_stamp(pid),
                        started,
                    )
                });
                if let Some(outcome) = &chromium_flags {
                    if outcome["applied"].is_null() {
                        summary.push_str(
                            "\nCould not confirm that the Chromium background flags were \
                             applied: the launched process's start time is unreadable.",
                        );
                    } else if outcome["applied"] == Value::Bool(false) {
                        summary.push_str(&format!(
                            "\nChromium background flags were not applied: {app_name} was \
                             already running (pid {pid}), and launch flags reach only a fresh \
                             process. Quit it and launch it again, or use browser_prepare for \
                             a separate isolated profile."
                        ));
                    }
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
                    "launch_state": launch_state(true, true, !windows.is_empty()),
                });
                // Only emit `self_activation_suppressed` when the
                // belt-and-braces demotion check actually ran. `None`
                // means the launch didn't enter the focus-steal path
                // (no prior frontmost, or pid == prior) — surfacing
                // a stale `false` would be misleading.
                if let Some(suppressed) = self_activation_suppressed {
                    structured["self_activation_suppressed"] = serde_json::Value::Bool(suppressed);
                }
                if let Some(outcome) = chromium_flags {
                    structured["chromium_background_flags"] = outcome;
                }
                ToolResult::text(summary).with_structured(structured)
            }
            Ok(Err(e)) => structured_launch_failure(&e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

/// Chromium switches that keep a background-launched window rendering
/// (#7453). Off the current Space or occluded, Chromium stops painting and
/// stops updating the web accessibility tree, so `get_window_state` sees only
/// the browser frame. `--force-renderer-accessibility` keeps the renderer's
/// accessibility tree on; `--disable-backgrounding-occluded-windows` keeps an
/// occluded window from being treated as hidden.
const CHROMIUM_BACKGROUND_FLAGS: &[&str] = &[
    "--force-renderer-accessibility",
    "--disable-backgrounding-occluded-windows",
];

/// Put each Chromium background flag in front of the caller's arguments,
/// unless the caller already passed it (with or without a `=value`).
fn add_chromium_background_flags(arguments: &mut Vec<String>) {
    let missing: Vec<String> = CHROMIUM_BACKGROUND_FLAGS
        .iter()
        .filter(|flag| {
            !arguments.iter().any(|argument| {
                argument == *flag
                    || argument
                        .strip_prefix(**flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
        })
        .map(|flag| (*flag).to_owned())
        .collect();
    arguments.splice(0..0, missing);
}

/// Wall-clock time in the `(seconds, microseconds)` form of a process start
/// stamp.
fn now_stamp() -> crate::ax::enablement::ProcessStartStamp {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_secs(), u64::from(now.subsec_micros()))
}

/// Whether the requested Chromium background flags reached the launched
/// process: they did not when that process started before the launch began,
/// because the launch was handed to an app that was already running, and it
/// is unknown when that process's start time cannot be read.
fn chromium_background_flags_outcome(
    process_started: Option<crate::ax::enablement::ProcessStartStamp>,
    launch_started: crate::ax::enablement::ProcessStartStamp,
) -> Value {
    match process_started {
        Some(started) if started < launch_started => serde_json::json!({
            "requested": true,
            "applied": false,
            "reason": "already_running",
        }),
        Some(_) => serde_json::json!({
            "requested": true,
            "applied": true,
        }),
        // A process whose start time cannot be read gives no evidence either
        // way, so the outcome stays unknown rather than claimed.
        None => serde_json::json!({
            "requested": true,
            "applied": null,
            "reason": "start_time_unavailable",
        }),
    }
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

fn resolve_windows_for_pid(pid: i32) -> Vec<crate::windows::WindowInfo> {
    for attempt in 0..5 {
        let mut found = crate::windows::pid_windows_with_space_snapshot(pid, false).windows;
        found.retain(|w| w.bounds.width > 1.0 && w.bounds.height > 1.0);
        crate::windows::prefer_layer0(&mut found);
        if !found.is_empty() {
            rank_launch_windows(&mut found);
            return found;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    vec![]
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
        add_chromium_background_flags, chromium_background_flags_outcome, is_cua_driver_bundle_id,
        local_file_target, name_miss_refusal, normalize_launch_url, preflight_file_urls,
        rank_launch_windows, response_identity, structured_launch_failure, LaunchAppTool,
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
    fn chromium_background_flags_go_first_without_duplicating_caller_flags() {
        let mut arguments = vec!["--new-window".to_owned(), "https://example.com".to_owned()];
        add_chromium_background_flags(&mut arguments);
        assert_eq!(
            arguments,
            [
                "--force-renderer-accessibility",
                "--disable-backgrounding-occluded-windows",
                "--new-window",
                "https://example.com",
            ]
        );

        let mut arguments = vec![
            "--force-renderer-accessibility=complete".to_owned(),
            "--disable-backgrounding-occluded-windows".to_owned(),
        ];
        add_chromium_background_flags(&mut arguments);
        assert_eq!(
            arguments,
            [
                "--force-renderer-accessibility=complete",
                "--disable-backgrounding-occluded-windows",
            ]
        );

        let mut arguments = vec!["--force-renderer-accessibility-extra".to_owned()];
        add_chromium_background_flags(&mut arguments);
        assert_eq!(arguments.len(), 3);
        assert_eq!(arguments[0], "--force-renderer-accessibility");
    }

    #[test]
    fn chromium_background_flags_report_a_process_started_before_launch_as_not_applied() {
        assert_eq!(
            chromium_background_flags_outcome(Some((100, 5)), (100, 6)),
            serde_json::json!({
                "requested": true,
                "applied": false,
                "reason": "already_running",
            })
        );
        assert_eq!(
            chromium_background_flags_outcome(Some((100, 6)), (100, 6)),
            serde_json::json!({ "requested": true, "applied": true })
        );
        assert_eq!(
            chromium_background_flags_outcome(None, (100, 6)),
            serde_json::json!({
                "requested": true,
                "applied": null,
                "reason": "start_time_unavailable",
            })
        );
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
        let result = LaunchAppTool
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

        let result = LaunchAppTool
            .invoke(json!({ "bundle_id": "com.trycua.driver" }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["error"],
            "PROTECTED_HOST_ENTRYPOINT"
        );
    }
}
