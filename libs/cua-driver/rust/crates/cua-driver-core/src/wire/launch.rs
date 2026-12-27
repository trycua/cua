// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answer of `launch_app`.

use super::{answer, quoted_title, window_records};
use crate::{os_backend::Launched, protocol::ToolResult};
use serde_json::json;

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
        app_pid,
        notes,
    } = launched;
    // The OS can still list the last window of a process that has exited.
    if running == Some(false) {
        windows.clear();
    }
    let process = pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
    let mut text = match running {
        Some(false) => format!("Launched {name}{process}, but it has already exited. {EXITED}"),
        _ => format!("✅ Launched {name}{process} in the background."),
    };
    if !windows.is_empty() {
        text.push_str("\n\nWindows:");
        for window in &windows {
            let title = quoted_title(&window.title);
            text.push_str(&format!("\n- {title} [window_id: {}]", window.id.0));
        }
        text.push_str("\n→ Call get_window_state with this pid and a window_id to inspect.");
    } else if running == Some(true) {
        text.push_str(WITHOUT_WINDOW);
    }
    for note in &notes {
        text.push_str(&format!("\n{note}"));
    }
    let facts = json!({
        "pid": pid,
        "app_pid": app_pid,
        "bundle_id": bundle_id,
        "name": name,
        // It is shown without being activated.
        "active": false,
        "running": running,
        "launch_state": {
            "requested": true,
            "process_running": running,
            "window_ready": !windows.is_empty(),
        },
        "windows": window_records(&windows),
    });
    answer(text, facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        accessibility::Frame,
        os_backend::{Pid, WindowDetail, WindowId, WindowRecord},
    };
    use serde_json::Value;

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

    fn told(running: Option<bool>, windows: Vec<WindowRecord>) -> (String, Value) {
        let result = launched(Launched {
            name: "App".into(),
            pid: Some(42),
            running,
            windows,
            app_pid: Some(9),
            notes: vec!["The page inspector listens on port 9.".into()],
            ..Launched::default()
        });
        let raw = serde_json::to_value(result).unwrap();
        let text = raw["content"][0]["text"].as_str().unwrap().to_owned();
        (text, raw["structuredContent"].clone())
    }

    #[test]
    fn an_app_that_has_exited_is_not_reported_running() {
        // #10334: LaunchServices still gives its pid, and its last window.
        let (text, facts) = told(Some(false), vec![window()]);
        assert!(text.contains("already exited"), "{text}");
        assert_eq!(facts["windows"], json!([]));
        assert_eq!(facts["launch_state"]["process_running"], false);

        let (text, facts) = told(Some(true), Vec::new());
        assert!(text.contains("list_windows"), "{text}");
        assert_eq!(facts["launch_state"]["window_ready"], false);
        // The OS did not say, which is no sign of either.
        let (text, facts) = told(None, Vec::new());
        assert!(!text.contains("exited") && facts["running"].is_null());
    }

    #[test]
    fn a_launch_lists_the_windows_a_client_can_use_next() {
        let (text, facts) = told(Some(true), vec![window()]);
        assert!(text.contains("- (no title) [window_id: 7]"), "{text}");
        assert!(text.ends_with("listens on port 9."), "{text}");
        assert_eq!(
            (&facts["app_pid"], &facts["active"]),
            (&json!(9), &json!(false))
        );
        assert_eq!(facts["windows"][0]["window_id"], 7);
    }
}
