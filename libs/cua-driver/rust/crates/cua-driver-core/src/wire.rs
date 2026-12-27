// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The wording and the JSON of every answer. Native code and the workflows
//! speak in the types of [`crate::os_backend`]; only this module turns them
//! into what a client reads.

use crate::{
    accessibility::Frame,
    os_backend::{
        AppList, CursorAnswer, Display, Distorted, KillFault, Monitor, Pid, Pointer, PointerSource,
        Terminated, WindowDetail, WindowInventory, WindowRecord,
    },
    protocol::ToolResult,
};
use cua_driver_contract::{AgentOverlayCapture, Platform, WindowKind};
use serde_json::{json, Value};

mod activate;
mod delivered;
mod focus_guard;
mod frame;
mod input_fault;
mod launch;
mod observe;
mod permissions;
pub(crate) use activate::{activate_fault, activation};
pub(crate) use delivered::delivered;
pub use focus_guard::{FocusGuardReport, SameAppWindow};
pub(crate) use frame::frame_fault;
pub(crate) use input_fault::{blocked, input_fault, withheld};
pub(crate) use launch::{launch_fault, launch_refused, launched};
pub use observe::non_ax_escalation;
#[cfg(test)]
pub(crate) use observe::page_pending;
pub(crate) use observe::{
    closing, desktop_failed, desktop_image, focused_row, nothing_read, pixel_frame_fault,
    shot_failure, silent_tree, unanswered_walk, window_facts, window_fault, FrameFailure,
    ResponseParts, Shortfall, Timings,
};

pub use permissions::permissions;

fn answer(text: impl Into<String>, facts: Value) -> ToolResult {
    let result = ToolResult::text(text);
    if facts.is_null() {
        result
    } else {
        result.with_structured(facts)
    }
}

/// The window's browser took no DevTools connection in the background.
pub(crate) fn browser_not_prepared(refusal: &crate::browser::BrowserRefusal) -> ToolResult {
    let text = format!("browser_prepare refused: {}", refusal.message);
    let facts = json!({
        "code": refusal.code.as_str(),
        "effect": "refused",
        "status": "refused",
        "refusal": refusal,
        "escalation": {"recommended": "foreground", "reason": refusal.message},
        "suggestion": "Not blocked: use get_window_state on this window and act through the \
                       accessibility tree (set_value, click by element token). Use \
                       delivery_mode:\"foreground\" only if that fails and nobody is using the \
                       screen.",
    });
    ToolResult::error(text).with_structured(facts)
}

/// What a cursor control changed or found.
pub(crate) fn cursor(answered: CursorAnswer) -> ToolResult {
    match answered {
        CursorAnswer::Updated {
            session,
            label,
            enabled,
        } => {
            let mut facts = json!({"session": session});
            if let Some(label) = label {
                facts["badge"] = json!({"show_session_label": label});
            }
            if let Some(enabled) = enabled {
                facts["enabled"] = json!(enabled);
            }
            answer(format!("Updated cursor for session '{session}'."), facts)
        }
        CursorAnswer::State {
            session,
            enabled,
            label,
            position,
        } => {
            let facts = json!({
                "session": session,
                "enabled": enabled,
                "position": position.map(|(x, y)| json!({"x": x, "y": y})),
                "badge": {"show_session_label": label},
            });
            let text = format!("Agent cursor state for session '{session}'.");
            answer(text, facts)
        }
    }
}

pub(crate) fn frame(frame: &Frame) -> Value {
    match *frame {
        Frame::Pixels(x, y, w, h) => json!({"x": x, "y": y, "width": w, "height": h}),
        Frame::Points([x, y, w, h]) => json!({"x": x, "y": y, "width": w, "height": h}),
    }
}

/// The record of one window, wherever a tool lists it.
pub(crate) fn window(window: &WindowRecord) -> Value {
    let mut record = json!({
        "window_id": window.id.0,
        "pid": window.pid.map(|pid| pid.0),
        "app_name": window.app,
        "title": window.title,
        "bounds": frame(&window.frame),
        "z_index": window.z_index,
        "is_on_screen": window.on_screen,
    });
    match &window.native {
        WindowDetail::Linux => {
            // Callers from before `bounds` read the frame from the record.
            for (side, value) in frame(&window.frame).as_object().into_iter().flatten() {
                record[side] = value.clone();
            }
        }
        WindowDetail::Windows { minimized } => {
            record["layer"] = json!(0);
            record["minimized"] = json!(minimized);
        }
        WindowDetail::Macos {
            layer,
            current_space,
            on_current_space,
            spaces,
            kind,
        } => {
            record["layer"] = json!(layer);
            record["current_space_id"] = json!(current_space);
            record["on_current_space"] = json!(on_current_space);
            record["space_ids"] = json!(spaces);
            if let Some(tag) = kind.tag() {
                record["kind"] = tag.into();
            }
        }
    }
    record
}

pub(crate) fn window_records(windows: &[WindowRecord]) -> Value {
    windows.iter().map(window).collect()
}

fn quoted_title(title: &str) -> String {
    if title.is_empty() {
        "(no title)".to_owned()
    } else {
        format!("\"{title}\"")
    }
}

fn pid_text(pid: Option<Pid>) -> String {
    pid.map_or_else(|| "?".to_owned(), |pid| pid.0.to_string())
}

fn named_app(app: &str) -> String {
    if app.is_empty() {
        String::new()
    } else {
        format!(" app={app}")
    }
}

/// The frame as whole numbers, for text.
fn whole(frame: &Frame) -> [i64; 4] {
    match *frame {
        Frame::Pixels(x, y, w, h) => [x.into(), y.into(), w.into(), h.into()],
        Frame::Points(sides) => sides.map(|side| side.round() as i64),
    }
}

/// The app in front when a `pid` filter found no window.
pub(crate) fn no_window_of(pid: u32, front: Option<(Pid, String)>) -> String {
    let (front, name) = front.unwrap_or((Pid(0), "?".to_owned()));
    format!(
        "⚠️ No windows found for pid {pid}. The pid may be wrong or the app may not have created \
         a window yet. The current frontmost app appears to be \"{name}\" (pid {}).",
        front.0
    )
}

fn window_line(platform: Platform, window: &WindowRecord) -> String {
    let (id, app, pid) = (window.id.0, &window.app, pid_text(window.pid));
    if platform == Platform::Linux {
        let [x, y, w, h] = whole(&window.frame);
        return format!(
            "  window_id={id} pid={pid} \"{}\" {w}x{h}+{x}+{y}{}",
            window.title,
            named_app(app)
        );
    }
    let shown = if window.on_screen {
        ""
    } else {
        " [off-screen]"
    };
    let kind = match window.native {
        WindowDetail::Macos {
            kind: WindowKind::SharingIndicator,
            ..
        } => " [window-sharing indicator]",
        WindowDetail::Macos {
            kind: WindowKind::TransientPopup,
            ..
        } => " [passive popup]",
        _ => "",
    };
    let title = quoted_title(&window.title);
    format!("- {app} (pid {pid}) {title} [window_id: {id}]{shown}{kind}")
}

pub(crate) fn window_list(platform: Platform, inventory: WindowInventory) -> ToolResult {
    let WindowInventory {
        windows,
        current_space,
        mut notes,
    } = inventory;
    let total = windows.len();
    let mut lines = vec![match platform {
        Platform::Linux => format!("Found {total} windows:"),
        Platform::Macos => format!("Found {total} window(s)."),
        Platform::Windows => {
            let pids: std::collections::HashSet<_> = windows.iter().map(|w| w.pid).collect();
            let shown = windows.iter().filter(|w| w.on_screen).count();
            format!(
                "✅ Found {total} window(s) across {} app(s); {shown} on-screen. (SkyLight Space \
                 SPIs unavailable — on_current_space / space_ids omitted.)",
                pids.len()
            )
        }
    }];
    if platform == Platform::Windows {
        lines.append(&mut notes);
    }
    lines.extend(windows.iter().map(|window| window_line(platform, window)));
    lines.append(&mut notes);
    let mut facts = json!({"windows": window_records(&windows)});
    if platform != Platform::Linux {
        facts["current_space_id"] = json!(current_space);
    }
    if platform == Platform::Windows {
        facts["_legacy_windows"] = windows
            .iter()
            .map(|listed| {
                let record = window(listed);
                let mut flat = record["bounds"].clone();
                for key in ["window_id", "pid", "title", "is_on_screen", "minimized"] {
                    flat[key] = record[key].clone();
                }
                flat
            })
            .collect();
    }
    ToolResult::text(lines.join("\n")).with_structured(facts)
}

/// The windows a desktop screenshot shows, in its own pixels: the pid and
/// window id every other tool takes, so that no first action guesses them.
pub(crate) fn desktop_windows(windows: &[WindowRecord], frame_scale: f64) -> String {
    if windows.is_empty() {
        return "\nVisible windows: none (use list_windows / launch_app).".to_owned();
    }
    let mut text =
        String::from("\nVisible windows (use these pid + window_id values in every tool call):");
    for window in windows {
        let [x, y, w, h] =
            whole(&window.frame).map(|side| (side as f64 / frame_scale).round() as i64);
        text.push_str(&format!(
            "\n- pid={} window_id={} {} {w}x{h} at ({x},{y}){}",
            pid_text(window.pid),
            window.id.0,
            quoted_title(&window.title),
            named_app(&window.app)
        ));
    }
    text.push_str(
        "\n→ get_window_state(pid, window_id) lists clickable elements; click/type_text take the \
         same pid (+ window_id for x,y).",
    );
    text
}

pub(crate) fn app_list(platform: Platform, apps: AppList) -> ToolResult {
    let total = apps.len();
    let mac = platform == Platform::Macos;
    let mut lines = Vec::new();
    let mut processes = Vec::new();
    let mut rows = Vec::with_capacity(total);
    for (app, windows) in apps {
        if app.running {
            let bundle = app
                .bundle_id
                .as_deref()
                .filter(|_| mac)
                .map(|b| format!(" [{b}]"))
                .unwrap_or_default();
            lines.push(format!("- {} (pid {}){bundle}", app.name, app.pid));
            if !mac {
                processes.push(json!({"pid":app.pid,"name":app.name}));
            }
        }
        let mut row = json!(app);
        if !mac {
            // Earlier clients expect explicit nulls and a window array.
            for field in ["bundle_id", "kind", "last_used", "launch_path"] {
                if row.get(field).is_none() {
                    row[field] = Value::Null;
                }
            }
            row["windows"] = window_records(&windows);
        }
        rows.push(row);
    }
    let count = lines.len();
    lines.insert(
        0,
        format!(
            "✅ Found {total} app(s): {count} running, {} installed-not-running.",
            total - count
        ),
    );
    let mut data = json!({"apps": rows});
    if !mac {
        data["processes"] = Value::Array(processes);
    }
    ToolResult::text(lines.join("\n")).with_structured(data)
}

pub(crate) fn pointer(platform: Platform, pointer: Option<Pointer>) -> ToolResult {
    let Some(Pointer { x, y, source }) = pointer else {
        return answer(
            "Cursor position unknown on Wayland — no pointer move has been issued in this process \
             yet.",
            json!({"source": "synthetic", "available": false}),
        );
    };
    let (said, source) = match source {
        PointerSource::Os => ("", None),
        PointerSource::X11 => ("", Some("x11")),
        PointerSource::Compositor => (" in the desktop frame", Some("compositor")),
        PointerSource::LastSent => (
            " (synthetic — last pointer move in this process)",
            Some("synthetic"),
        ),
    };
    let mark = if platform == Platform::Macos {
        ""
    } else {
        "✅ "
    };
    let mut facts = json!({"x": x, "y": y});
    if let Some(source) = source {
        facts["source"] = source.into();
    }
    answer(format!("{mark}Cursor at ({x}, {y}){said}"), facts)
}

pub(crate) fn display(display: Display) -> ToolResult {
    let Display {
        width: w,
        height: h,
        unit,
        scale,
        monitors,
    } = display;
    let mut facts = json!({"width": w, "height": h, "scale_factor": scale});
    let Some(monitors) = monitors else {
        return answer(format!("✅ Main display: {w}x{h} {unit} @ {scale}x"), facts);
    };
    // Which monitors are on: the desktop frame covers those only, and changes
    // as they turn on or off.
    let mut text = format!(
        "✅ Desktop frame: {w}x{h} {unit} @ {scale}x, spanning every monitor that is on.\n"
    );
    let line = |monitor: &Monitor| match (monitor.size, monitor.frame_origin) {
        (Some((w, h)), Some((x, y))) if monitor.powered => {
            format!(
                "{} {w}x{h} on, at ({x},{y}) in the desktop frame",
                monitor.name
            )
        }
        _ => format!("{} off (standby), not in the desktop frame", monitor.name),
    };
    let lines: Vec<_> = monitors.outputs.iter().map(line).collect();
    text.push_str(&lines.join("\n"));
    facts["frame_origin"] = json!({"x": monitors.origin.0, "y": monitors.origin.1});
    facts["monitors"] = monitors
        .outputs
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "width": m.size.map(|size| size.0),
                "height": m.size.map(|size| size.1),
                "scale": m.scale,
                "powered": m.powered,
                "frame_x": m.frame_origin.map(|at| at.0),
                "frame_y": m.frame_origin.map(|at| at.1),
            })
        })
        .collect();
    answer(text, facts)
}

pub(crate) fn terminated(pid: u32, how: Terminated) -> ToolResult {
    match how {
        Terminated::Requested => answer(format!("✅ Sent SIGKILL to pid {pid}."), Value::Null),
        Terminated::Ended => answer(format!("✅ Terminated pid {pid}."), Value::Null),
        Terminated::Observed(sign) => answer(
            format!("✅ Terminated pid {pid} with SIGKILL (confirmed: {sign})."),
            json!({
                "status": "terminated",
                "effect": "confirmed",
                "pid": pid,
                "terminated": true,
                "observation": sign,
            }),
        ),
    }
}

pub(crate) fn kill_fault(pid: u32, fault: &KillFault) -> (String, Value) {
    let (code, message) = match fault {
        KillFault::NotFound => (
            "process_not_found",
            format!("kill_app: pid {pid} does not exist; no signal was sent."),
        ),
        KillFault::Unverifiable(error) => (
            "process_identity_unavailable",
            format!(
                "kill_app: cannot read the identity of pid {pid} to verify termination: {error}; \
                 no signal was sent."
            ),
        ),
        KillFault::Rejected(error) => (
            "signal_failed",
            format!(
                "kill_app: ending pid {pid} failed: {error}. The process may not exist, or the \
                 daemon lacks permission to end it (another user's and protected processes)."
            ),
        ),
        KillFault::StillRunning(waited) => (
            "termination_unconfirmed",
            format!(
                "kill_app: SIGKILL was accepted for pid {pid}, but the same process was still \
                 alive {} ms later.",
                waited.as_millis()
            ),
        ),
    };
    let mut fields = json!({
        "code": code,
        "status": "failed",
        "pid": pid,
        "terminated": false,
        "message": message,
    });
    if matches!(fault, KillFault::StillRunning(_)) {
        fields["effect"] = json!("suspected_noop");
    }
    (message, fields)
}

/// What a capture of a session shows when only its X11 clients can be read.
pub const X11_WINDOWS_ONLY: &str = "X11 windows only: the X server cannot read its root window \
     (rootless Xwayland) and no compositor capture route answered, so native Wayland windows are \
     missing from it and X11 windows under them show through";

pub(crate) fn distorted(distorted: &Distorted) -> String {
    format!(
        "; {} captures rotated output {} distorted: this screenshot does not match the screen \
         there, and desktop input there is refused",
        distorted.by,
        distorted.outputs.join(", ")
    )
}

/// Append the one-line caveat an agent reading only the text content needs:
/// nothing for a clean capture, the reason when overlay pixels may be present.
pub fn append_overlay_note(summary: &mut String, report: &AgentOverlayCapture) {
    if report.is_clean() {
        return;
    }
    summary.push_str("; the Driver's agent cursor overlay may appear in this image");
    if let Some(reason) = &report.reason {
        summary.push_str(" (");
        summary.push_str(reason);
        summary.push(')');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os_backend::{Monitors, Refusal, WindowId};

    fn listed(native: WindowDetail) -> WindowRecord {
        WindowRecord {
            id: WindowId(48234499),
            pid: Some(Pid(4321)),
            app: "libreoffice".into(),
            title: "Untitled 1".into(),
            frame: Frame::Pixels(0, 27, 1920, 1053),
            on_screen: true,
            z_index: Some(3),
            native,
        }
    }

    fn wire(result: impl Into<ToolResult>) -> (String, Value) {
        let result = serde_json::to_value(result.into()).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap().to_owned();
        (text, result["structuredContent"].clone())
    }

    #[test]
    fn a_window_record_has_bounds_everywhere_and_each_os_its_own_fields() {
        let bounds = json!({"x": 0, "y": 27, "width": 1920, "height": 1053});
        let linux = window(&listed(WindowDetail::Linux));
        assert_eq!((&linux["bounds"], &linux["width"]), (&bounds, &json!(1920)));
        assert_eq!(
            (&linux["window_id"], &linux["pid"]),
            (&json!(48234499), &json!(4321))
        );
        let windows = window(&listed(WindowDetail::Windows { minimized: true }));
        assert_eq!(
            (&windows["layer"], &windows["minimized"]),
            (&json!(0), &json!(true))
        );
        let mac = |kind| {
            window(&listed(WindowDetail::Macos {
                layer: 0,
                current_space: Some(3),
                on_current_space: Some(true),
                spaces: Some(vec![3]),
                kind,
            }))
        };
        assert_eq!(mac(WindowKind::TransientPopup)["kind"], "passive_popup");
        assert_eq!(mac(WindowKind::Normal)["space_ids"], json!([3]));
        assert!(mac(WindowKind::Normal).get("kind").is_none());
    }

    #[test]
    fn an_empty_list_for_a_pid_names_the_app_in_front() {
        let inventory = WindowInventory {
            notes: vec![no_window_of(7, Some((Pid(9), "Notepad.exe".into())))],
            ..Default::default()
        };
        let (text, facts) = wire(window_list(Platform::Windows, inventory));
        assert!(text.contains("pid 7") && text.contains("\"Notepad.exe\" (pid 9)"));
        assert_eq!(facts["_legacy_windows"], json!([]));
    }

    #[test]
    fn a_desktop_screenshot_names_its_windows_in_its_own_pixels() {
        let windows = [listed(WindowDetail::Linux)];
        let text = desktop_windows(&windows, 1.5);
        assert!(text.contains("pid=4321 window_id=48234499 \"Untitled 1\" 1280x702 at (0,18)"));
        assert!(text.contains("app=libreoffice"));
    }

    #[test]
    fn a_display_names_its_unit_and_a_session_its_monitors() {
        let mut shown = Display {
            width: 1920,
            height: 1080,
            unit: "pixels",
            scale: 1.5,
            monitors: None,
        };
        let (text, facts) = wire(display(shown.clone()));
        assert_eq!(text, "✅ Main display: 1920x1080 pixels @ 1.5x");
        assert_eq!(
            facts,
            json!({"width": 1920, "height": 1080, "scale_factor": 1.5})
        );
        let monitor = |name: &str, frame_origin: Option<(i32, i32)>| Monitor {
            name: name.into(),
            size: Some((1920, 1080)),
            scale: 1.0,
            powered: frame_origin.is_some(),
            frame_origin,
        };
        shown.monitors = Some(Monitors {
            origin: (-1920, 0),
            outputs: vec![monitor("DP-1", Some((1920, 0))), monitor("DP-2", None)],
        });
        let (text, facts) = wire(display(shown));
        assert!(text.contains("DP-1 1920x1080 on, at (1920,0) in the desktop frame"));
        assert!(text.contains("DP-2 off (standby), not in the desktop frame"));
        assert_eq!(facts["frame_origin"], json!({"x": -1920, "y": 0}));
        assert_eq!(facts["monitors"][1]["frame_x"], Value::Null);
    }

    #[test]
    fn a_pointer_nobody_reports_is_not_a_position() {
        let at = |source| Some(Pointer { x: 4, y: 5, source });
        let (text, facts) = wire(pointer(Platform::Macos, at(PointerSource::Os)));
        assert_eq!(
            (text.as_str(), facts),
            ("Cursor at (4, 5)", json!({"x": 4, "y": 5}))
        );
        let (_, facts) = wire(pointer(Platform::Linux, at(PointerSource::LastSent)));
        assert_eq!(facts["source"], "synthetic");
        assert_eq!(wire(pointer(Platform::Linux, None)).1["available"], false);
    }

    #[test]
    fn a_process_that_did_not_end_is_a_failure_with_its_code() {
        let failed = |fault| wire(Refusal::Kill { pid: 7, fault }).1;
        for (fault, code) in [
            (KillFault::NotFound, "process_not_found"),
            (KillFault::Rejected("EPERM".into()), "signal_failed"),
            (
                KillFault::Unverifiable("EIO".into()),
                "process_identity_unavailable",
            ),
        ] {
            let facts = failed(fault);
            assert_eq!(
                (&facts["code"], &facts["terminated"]),
                (&json!(code), &json!(false))
            );
            assert!(facts.get("effect").is_none());
        }
        let survived = failed(KillFault::StillRunning(std::time::Duration::from_secs(2)));
        assert_eq!(survived["code"], "termination_unconfirmed");
        assert_eq!(survived["effect"], "suspected_noop");
    }

    #[test]
    fn a_display_that_stays_off_is_a_typed_refusal() {
        let (text, facts) = wire(Refusal::Withheld(
            crate::os_backend::Withheld::DisplayAsleep("display_asleep: off".into()),
        ));
        assert_eq!(
            (&facts["code"], &facts["status"]),
            (&json!("display_asleep"), &json!("refused"))
        );
        assert_eq!(facts["refusal"]["message"], text);
    }

    #[test]
    fn overlay_pixels_that_may_remain_are_named() {
        let noted = |report: AgentOverlayCapture| {
            let mut summary = String::from("desktop screenshot");
            append_overlay_note(&mut summary, &report);
            summary
        };
        assert_eq!(
            noted(AgentOverlayCapture::excluded("m")),
            "desktop screenshot"
        );
        assert_eq!(
            noted(AgentOverlayCapture::not_present()),
            "desktop screenshot"
        );
        assert_eq!(
            noted(AgentOverlayCapture::not_excluded("no API")),
            "desktop screenshot; the Driver's agent cursor overlay may appear in this image (no API)"
        );
    }
}
