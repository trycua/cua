// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answers of `launch_app`.

use super::{answer, quoted_title, window_records};
use crate::{
    engine::launch::{
        LaunchDetail, LaunchFault, LaunchRoute, LaunchStep, Launched, ShellLookupFault,
    },
    os_backend::{FocusGuardReport, WindowRecord},
    protocol::ToolResult,
};
use cua_driver_contract::Platform;
use serde_json::{json, Value};

/// The process runs and has no window yet. Launching again would start a
/// second instance.
const WITHOUT_WINDOW: &str = " No window is ready yet. Call list_windows for this pid; after a \
     few empty reads check list_apps, since the app may have no windows or use another pid. Do \
     not launch it again.";

/// The process is gone (#10334).
const EXITED: &str = "It may have failed to start, or handed over to a process that was already \
     running: check list_apps before launching it again.";

pub(crate) fn launched(launched: Launched) -> ToolResult {
    let Launched {
        name,
        bundle_id,
        pid,
        running,
        mut windows,
        native,
    } = launched;
    let runs = running == Some(true);
    let shown = pid.map_or(-1, i64::from);
    let mut facts = json!({"pid": pid, "bundle_id": bundle_id, "name": name});
    let text = match native {
        LaunchDetail::Macos {
            inspector_port,
            self_activation_suppressed,
        } => {
            if !runs {
                windows.clear();
            }
            facts["pid"] = json!(shown);
            facts["launch_state"] = launch_state(true, runs, !windows.is_empty());
            // Absent when nothing had to be kept from the front.
            if let Some(suppressed) = self_activation_suppressed {
                facts["self_activation_suppressed"] = json!(suppressed);
            }
            if runs {
                let inspector = inspector_port.map_or_else(String::new, |port| {
                    format!("\nWebKit inspector available on port {port}.")
                });
                format!("Launched {name} (pid {shown}) in background.{inspector}")
            } else {
                format!("Launched {name}, but its process has already exited. {EXITED}")
            }
        }
        LaunchDetail::Windows { .. } => {
            facts["running"] = json!(runs);
            // It is shown without being activated.
            facts["active"] = json!(false);
            if runs {
                format!("✅ Launched {name} (pid {shown}) in background.")
            } else {
                format!(
                    "Launched {name}, but its process (pid {shown}) has already exited. {EXITED}"
                )
            }
        }
        LaunchDetail::Linux { route, focus } => {
            facts["running"] = json!(running);
            facts["active"] = json!(false);
            facts["windows"] = window_records(&windows);
            return linux(&name, route, focus.as_ref(), windows.is_empty(), facts);
        }
    };
    facts["windows"] = window_records(&windows);
    let mut text = text;
    if windows.is_empty() {
        if runs {
            text.push_str(WITHOUT_WINDOW);
        }
    } else {
        text.push_str(&window_list(shown, &windows));
    }
    if let LaunchDetail::Windows { app_pid: Some(app) } = native {
        facts["app_pid"] = json!(app);
        text.push_str(&format!("\nApp process: pid {app}."));
    }
    answer(text, facts)
}

fn window_list(pid: i64, windows: &[WindowRecord]) -> String {
    let mut text = String::from("\n\nWindows:");
    for window in windows {
        let title = quoted_title(&window.title);
        text.push_str(&format!("\n- {title} [window_id: {}]", window.id.0));
    }
    text.push_str(&format!(
        "\n→ Call get_window_state(pid: {pid}, window_id) to inspect."
    ));
    text
}

fn linux(
    name: &str,
    route: LaunchRoute,
    focus: Option<&FocusGuardReport>,
    no_window: bool,
    mut facts: Value,
) -> ToolResult {
    let pid = facts["pid"].as_u64();
    let text = match route {
        LaunchRoute::Urls(count) => format!("Opened {count} URL(s) via xdg-open."),
        LaunchRoute::Opened => format!("Opened '{name}' via xdg-open."),
        LaunchRoute::Command {
            launcher,
            entry,
            handed_off,
        } => {
            facts["launcher_pid"] = json!(launcher);
            let mut text = match entry {
                Some((command, asked)) => format!(
                    "✅ Launched {name} (`{command}`, pid {launcher}) in background — resolved \
                     '{asked}' via its desktop entry."
                ),
                None => format!("✅ Launched {name} (pid {launcher}) in background."),
            };
            match pid {
                Some(pid) if handed_off => {
                    facts["handoff"] = json!("dbus_activation");
                    text.push_str(&format!(
                        " The launcher handed the request to another process (a wrapper or D-Bus \
                         activation); the window belongs to pid {pid}."
                    ));
                }
                Some(_) if no_window => text.push_str(WITHOUT_WINDOW),
                _ => {}
            }
            text
        }
    };
    let (note, facts) = with_focus(facts, focus);
    let mut result = answer(text, facts);
    result.content.extend(note);
    result
}

/// Say what the launch did to the user's focus.
fn with_focus(
    mut facts: Value,
    focus: Option<&FocusGuardReport>,
) -> (Option<crate::protocol::Content>, Value) {
    let Some(report) = focus else {
        return (None, facts);
    };
    if facts.is_null() {
        facts = json!({});
    }
    report.add_to(&mut facts);
    let note = report.summary().trim().to_owned();
    let note = (!note.is_empty()).then(|| crate::protocol::Content::text(note));
    (note, facts)
}

fn launch_state(requested: bool, process_running: bool, window_ready: bool) -> Value {
    json!({
        "requested": requested,
        "process_running": process_running,
        "window_ready": window_ready,
    })
}

/// An error mentions the focus only when it moved or a popup holds it.
pub(crate) fn launch_refused(fault: &LaunchFault, focus: Option<&FocusGuardReport>) -> ToolResult {
    let (message, facts) = launch_fault(fault);
    let focus = focus.filter(|report| report.changed || report.grab_held_by.is_some());
    let (note, facts) = with_focus(facts, focus);
    let mut result = ToolResult::error(message);
    if !facts.is_null() {
        result = result.with_structured(facts);
    }
    result.content.extend(note);
    result
}

pub(crate) fn launch_fault(fault: &LaunchFault) -> (String, Value) {
    match fault {
        LaunchFault::NoTarget(platform) => {
            let needed = match platform {
                Platform::Macos => {
                    "Provide either bundle_id or name to identify the app to launch."
                }
                Platform::Linux => "Provide at least one of: launch_path, name, or urls.",
                Platform::Windows => {
                    "Provide one of: bundle_id, name, aumid, path, launch_path, or urls to \
                     identify the app to launch."
                }
            };
            (needed.to_owned(), Value::Null)
        }
        LaunchFault::ProtectedHost => (
            "launch_app cannot launch Cua Driver's protected host; operating-system permission UI \
             must originate outside the agent tool stream"
                .to_owned(),
            json!({"error": "PROTECTED_HOST_ENTRYPOINT"}),
        ),
        LaunchFault::NotInstalled(id) => (
            format!("No installed macOS app found for bundle_id '{id}'."),
            json!({"error": "APP_NOT_INSTALLED", "bundle_id": id}),
        ),
        LaunchFault::NameMissed { name, miss } => {
            let listed = miss.suggestions.join(", ");
            let (code, message) = if miss.ambiguous {
                (
                    "APP_NAME_AMBIGUOUS",
                    format!(
                        "The name '{name}' matches several installed macOS apps: {listed}. Pass \
                         one of these names or a bundle_id."
                    ),
                )
            } else {
                let mut message = format!("No installed macOS app found for name '{name}'.");
                if !listed.is_empty() {
                    message.push_str(&format!(" Closest names: {listed}."));
                }
                ("APP_NOT_INSTALLED", message)
            };
            let facts = json!({"error": code, "name": name, "suggestions": miss.suggestions});
            (message, facts)
        }
        LaunchFault::NoSuchFile { url, path } => {
            let path = path.display().to_string();
            (
                format!("Local launch_app url target does not exist: {path}"),
                json!({"error": "FILE_NOT_FOUND", "url": url, "path": path}),
            )
        }
        LaunchFault::LaunchServices { step, error } => {
            let (code, requested) = match step {
                LaunchStep::Rejected => ("NSWORKSPACE_LAUNCH_FAILED", true),
                LaunchStep::NoApp => ("LAUNCH_RESULT_MISSING", true),
                LaunchStep::TimedOut => ("LAUNCH_CALLBACK_TIMEOUT", true),
                LaunchStep::BadUrl => ("APP_URL_INVALID", false),
                LaunchStep::Helper => ("LAUNCH_HELPER_FAILED", false),
                LaunchStep::Other => ("LAUNCH_FAILED", false),
            };
            (
                format!("Launch failed: {error}"),
                json!({"error": code, "launch_state": launch_state(requested, false, false)}),
            )
        }
        LaunchFault::HandoffTimedOut {
            name,
            launcher,
            waited_secs,
        } => (
            format!(
                "'{name}' was handed off for D-Bus activation but no new window appeared within \
                 {waited_secs}s; the launch could not be confirmed. Call list_windows to check \
                 whether it started anyway, or retry."
            ),
            json!({
                "code": "launch_handoff_timeout",
                "effect": "refused",
                "handoff": "dbus_activation",
                "name": name,
                "launcher_pid": launcher,
                "pid": Value::Null,
                "running": Value::Null,
                "waited_secs": waited_secs,
            }),
        ),
        LaunchFault::ForegroundLockDenied => (
            "Background minimized launch is unavailable because Windows did not grant the \
             foreground lock required to prevent the new process from activating. No process was \
             started. Launch without start_minimized only when a foreground change is acceptable."
                .to_owned(),
            json!({
                "code": "background_unavailable",
                "delivery_mode": "background",
                "event_kind": "app_launch",
            }),
        ),
        LaunchFault::ShellLookup { name, fault } => {
            let why = match fault {
                ShellLookupFault::TimedOut { secs } => format!(
                    "temporarily unavailable: Windows did not respond to the shell:AppsFolder \
                     query within {secs}s. No app was launched; retry after the shell recovers, \
                     or pass"
                ),
                ShellLookupFault::Busy => "temporarily unavailable because a prior Windows shell \
                     lookup is still running or cooling down. No app was launched; retry later, \
                     or pass"
                    .to_owned(),
                ShellLookupFault::Broken => "unavailable because the Windows shell lookup worker \
                     failed. No app was launched; pass"
                    .to_owned(),
            };
            (
                format!("App name lookup for {name:?} is {why} an explicit path or aumid."),
                Value::Null,
            )
        }
        LaunchFault::ShellTimedOut {
            target,
            waited_secs,
        } => (
            format!(
                "Launch of {target:?} timed out after {waited_secs}s — the target likely has no \
                 registered handler and a blocking shell dialog appeared on the session desktop; \
                 aborted to keep the daemon responsive."
            ),
            Value::Null,
        ),
        LaunchFault::Failed(error) => (error.clone(), Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        accessibility::Frame,
        app_names::NameMiss,
        os_backend::{Pid, WindowDetail, WindowId},
    };

    fn window() -> WindowRecord {
        WindowRecord {
            id: WindowId(7),
            pid: Some(Pid(42)),
            app: "App".into(),
            title: String::new(),
            frame: Frame::Pixels(0, 0, 1, 1),
            on_screen: true,
            z_index: None,
            native: WindowDetail::Windows { minimized: false },
        }
    }

    fn told(running: bool, windows: Vec<WindowRecord>, native: LaunchDetail) -> (String, Value) {
        parts(launched(Launched {
            name: "App".into(),
            bundle_id: Some("a.b".into()),
            pid: Some(42),
            running: Some(running),
            windows,
            native,
        }))
    }

    fn parts(result: ToolResult) -> (String, Value) {
        let raw = serde_json::to_value(result).unwrap();
        let texts = raw["content"].as_array().unwrap().iter();
        let text = texts.map(|text| text["text"].as_str().unwrap());
        (
            text.collect::<Vec<_>>().join("|"),
            raw["structuredContent"].clone(),
        )
    }

    const MAC: LaunchDetail = LaunchDetail::Macos {
        inspector_port: None,
        self_activation_suppressed: None,
    };

    #[test]
    fn an_app_that_has_exited_is_not_reported_running() {
        // #10334: LaunchServices still gives its pid, and its last window.
        let (text, facts) = told(false, vec![window()], MAC);
        assert!(text.contains("already exited"), "{text}");
        assert_eq!(facts["windows"], json!([]));
        assert_eq!(facts["launch_state"], launch_state(true, false, false));

        let (text, facts) = told(true, Vec::new(), MAC);
        assert!(text.contains("list_windows"), "{text}");
        assert_eq!(facts["launch_state"], launch_state(true, true, false));
        assert!(facts.get("self_activation_suppressed").is_none());

        let exited = LaunchDetail::Windows { app_pid: None };
        let (text, facts) = told(false, Vec::new(), exited);
        assert!(text.contains("(pid 42) has already exited"), "{text}");
        assert_eq!(facts["running"], false);
    }

    #[test]
    fn a_launch_lists_the_windows_a_client_can_use_next() {
        let framed = LaunchDetail::Windows { app_pid: Some(9) };
        let (text, facts) = told(true, vec![window()], framed);
        assert_eq!(
            text,
            "✅ Launched App (pid 42) in background.\n\nWindows:\n- (no title) [window_id: 7]\n→ \
             Call get_window_state(pid: 42, window_id) to inspect.\nApp process: pid 9."
        );
        assert_eq!(facts["app_pid"], 9);
        assert_eq!(facts["windows"][0]["window_id"], 7);
    }

    #[test]
    fn a_linux_launch_says_what_it_did_to_the_focus() {
        let launch = |focus| {
            let route = LaunchRoute::Command {
                launcher: 5,
                entry: None,
                handed_off: true,
            };
            told(true, vec![window()], LaunchDetail::Linux { route, focus })
        };
        let (text, facts) = launch(None);
        assert!(text.ends_with("the window belongs to pid 42."), "{text}");
        assert_eq!(facts["handoff"], "dbus_activation");
        assert!(facts.get("focus_changed").is_none());

        let (text, facts) = launch(Some(FocusGuardReport::default()));
        assert!(!text.contains('|'));
        assert_eq!(facts["focus_changed"], false);

        let moved = FocusGuardReport {
            changed: true,
            restored: true,
            ..Default::default()
        };
        let (text, facts) = launch(Some(moved.clone()));
        assert!(text.contains("|The application moved"), "{text}");
        assert_eq!(facts["focus_outcome"], "restored");

        // A plain failure stays plain until the focus moved.
        let failed = LaunchFault::Failed("Failed to launch: boom".into());
        let refused = |report: &FocusGuardReport| parts(launch_refused(&failed, Some(report)));
        let quiet = refused(&FocusGuardReport::default());
        assert_eq!(quiet, ("Failed to launch: boom".into(), Value::Null));
        assert_eq!(refused(&moved).1["focus_restored"], true);
    }

    #[test]
    fn a_fault_says_whether_a_launch_was_requested() {
        for (step, code, requested) in [
            (LaunchStep::TimedOut, "LAUNCH_CALLBACK_TIMEOUT", true),
            (LaunchStep::BadUrl, "APP_URL_INVALID", false),
            (LaunchStep::Helper, "LAUNCH_HELPER_FAILED", false),
        ] {
            let error = "why".to_owned();
            let (_, facts) = launch_fault(&LaunchFault::LaunchServices { step, error });
            assert_eq!(facts["error"], code);
            assert_eq!(facts["launch_state"], launch_state(requested, false, false));
        }
        let missed = |ambiguous, suggestions: &[&str]| {
            let miss = NameMiss {
                ambiguous,
                suggestions: suggestions.iter().map(|s| s.to_string()).collect(),
            };
            let name = "note".to_owned();
            launch_fault(&LaunchFault::NameMissed { name, miss })
        };
        let (text, facts) = missed(true, &["Notes", "Notes 2"]);
        assert!(text.contains("several installed macOS apps: Notes, Notes 2"));
        assert_eq!(facts["error"], "APP_NAME_AMBIGUOUS");
        let (text, facts) = missed(false, &["Keynote"]);
        assert!(text.ends_with("Closest names: Keynote."), "{text}");
        assert_eq!(facts["suggestions"], json!(["Keynote"]));
        let handoff = LaunchFault::HandoffTimedOut {
            name: "Nautilus".into(),
            launcher: 4242,
            waited_secs: 8,
        };
        let (_, facts) = launch_fault(&handoff);
        assert_eq!(facts["code"], "launch_handoff_timeout");
        assert_eq!(
            (&facts["pid"], &facts["effect"]),
            (&Value::Null, &json!("refused"))
        );
    }
}
