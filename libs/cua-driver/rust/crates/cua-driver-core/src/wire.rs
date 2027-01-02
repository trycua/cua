// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The wording and the JSON of every answer. Native code and the workflows
//! speak in the types of [`crate::os`]; only this module turns them
//! into what a client reads.

use crate::{
    accessibility::Frame,
    os::{
        AppList, CursorAnswer, Display, Monitor, Pid, Pointer, PointerSource, Terminated,
        WindowDetail, WindowInventory, WindowRecord,
    },
    protocol::ToolResult,
};
use cua_driver_contract::{AgentOverlayCapture, WindowKind};
use serde_json::{json, Value};

mod activate;
pub(crate) mod decode;
mod desktop;
pub use desktop::Operation;
pub(crate) mod extra;
mod headless;
mod input;
mod refusal;
pub(crate) use decode::decode;
pub use decode::TestOperation;
pub use input::invalid_pointer_arguments;
mod delivered;
mod launch;
pub(crate) mod observe;
pub(crate) use activate::activation;
pub(crate) use delivered::delivered;
pub(crate) use launch::launched;
pub(crate) use observe::{
    closing, desktop_image, focused_row, shot_code, silent_tree, window_facts, ResponseParts,
    Shortfall, Timings, TIMED_OUT,
};

/// Existing text-only clients and structured clients see the same redaction.
pub(crate) fn ambient(result: impl serde::Serialize) -> crate::protocol::ToolResult {
    let data = serde_json::to_value(result).expect("ambient metadata serializes");
    crate::protocol::ToolResult::text(data.to_string()).with_structured(data)
}

fn answer(text: impl Into<String>, facts: Value) -> ToolResult {
    ToolResult::text(text).with_structured(facts)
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

fn window_line(window: &WindowRecord) -> String {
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
    let [x, y, w, h] = whole(&window.frame);
    format!(
        "- {} (pid {}) {} [window_id: {}] {w}x{h}+{x}+{y}{shown}{kind}",
        window.app,
        pid_text(window.pid),
        quoted_title(&window.title),
        window.id.0
    )
}

pub(crate) fn window_list(inventory: WindowInventory) -> ToolResult {
    let WindowInventory {
        windows,
        current_space,
        mut notes,
    } = inventory;
    let mut lines = vec![format!("Found {} window(s).", windows.len())];
    lines.extend(windows.iter().map(window_line));
    lines.append(&mut notes);
    let facts = json!({
        "windows": window_records(&windows),
        "current_space_id": current_space,
    });
    ToolResult::text(lines.join("\n")).with_structured(facts)
}

/// The windows a desktop screenshot shows, in its own pixels: the pid and
/// window id every other tool takes, so that no first action guesses them.
pub(crate) fn desktop_windows(
    windows: &[WindowRecord],
    frame: crate::region::Region,
    size: (u32, u32),
) -> String {
    if windows.is_empty() {
        return "\nVisible windows: none (use list_windows / launch_app).".to_owned();
    }
    let mut text =
        String::from("\nVisible windows (use these pid + window_id values in every tool call):");
    for window in windows {
        let [x, y, w, h] = whole(&window.frame).map(|n| n as f64);
        let (sx, sy) = (size.0 as f64 / frame.width, size.1 as f64 / frame.height);
        let [x, y, w, h] =
            [(x - frame.x) * sx, (y - frame.y) * sy, w * sx, h * sy].map(|n| n.round() as i64);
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

pub(crate) fn app_discovery(apps: Option<AppList>, defaults: crate::DefaultApps) -> ToolResult {
    let Some(apps) = apps else {
        return answer(
            json!({"default_apps":defaults}).to_string(),
            json!({"apps":[], "processes":[], "default_apps":defaults}),
        );
    };
    render_apps(apps, Some(defaults))
}

pub(crate) fn app_list(apps: AppList) -> ToolResult {
    render_apps(apps, None)
}

fn render_apps(apps: AppList, defaults: Option<crate::DefaultApps>) -> ToolResult {
    let total = apps.len();
    let mut lines = Vec::new();
    let mut processes = Vec::new();
    let mut rows = Vec::with_capacity(total);
    for (app, windows) in apps {
        if app.running {
            let bundle = app.bundle_id.as_ref();
            let bundle = bundle.map(|id| format!(" [{id}]")).unwrap_or_default();
            lines.push(format!("- {} (pid {}){bundle}", app.name, app.pid));
            processes.push(json!({"pid": app.pid, "name": app.name}));
        }
        let mut row = json!(app);
        // Clients expect explicit nulls.
        for field in ["bundle_id", "kind", "last_used", "launch_path"] {
            if row.get(field).is_none() {
                row[field] = Value::Null;
            }
        }
        if let Some(windows) = windows {
            row["windows"] = window_records(&windows);
        }
        rows.push(row);
    }
    let count = lines.len();
    let installed = total - count;
    lines.insert(
        0,
        format!("✅ Found {total} app(s): {count} running, {installed} installed-not-running."),
    );
    let mut data = json!({"apps": rows, "processes": processes});
    if let Some(defaults) = defaults {
        data["default_apps"] = json!(defaults);
        if defaults != crate::DefaultApps::default() {
            lines.insert(1, format!("default_apps: {}", data["default_apps"]));
        }
    }
    ToolResult::text(lines.join("\n")).with_structured(data)
}

pub(crate) fn pointer(pointer: Option<Pointer>) -> ToolResult {
    let Some(Pointer { x, y, source }) = pointer else {
        return answer(
            "The pointer's position is unknown: this session does not report it, and this \
             process has not moved it yet.",
            json!({"source": "synthetic", "available": false}),
        );
    };
    let (said, source) = match source {
        PointerSource::Os => ("", None),
        PointerSource::X11 => ("", Some("x11")),
        PointerSource::Compositor => (" in the desktop frame", Some("compositor")),
        PointerSource::LastSent => (", where this process last put it", Some("synthetic")),
    };
    let mut facts = json!({"x": x, "y": y});
    if let Some(source) = source {
        facts["source"] = source.into();
    }
    answer(format!("✅ Cursor at ({x}, {y}){said}"), facts)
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
    let inside = |monitor: &Monitor| match (monitor.size, monitor.frame_origin) {
        (Some((width, height)), Some((x, y))) if monitor.powered => {
            let (x, y) = (i64::from(x), i64::from(y));
            x >= 0 && y >= 0 && x + i64::from(width) <= w && y + i64::from(height) <= h
        }
        _ => true,
    };
    // The default desktop can be one physical display or an entire session.
    let spans_all = monitors.outputs.iter().all(inside);
    let (mut text, within) = if spans_all {
        let text = format!(
            "✅ Desktop frame: {w}x{h} {unit} @ {scale}x, spanning every monitor that is on.\n"
        );
        (text, " in the desktop frame")
    } else {
        let text = format!(
            "✅ Main display: {w}x{h} {unit} @ {scale}x (default capture covers the main display \
             only).\n"
        );
        (text, "")
    };
    // Which monitors are on: the desktop frame covers those only, and changes
    // as they turn on or off.
    let line = |monitor: &Monitor| match (monitor.size, monitor.frame_origin) {
        (Some((w, h)), Some((x, y))) if monitor.powered => {
            format!("{} {w}x{h} on, at ({x},{y}){within}", monitor.name)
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
                "display_id": m.name,
                "primary": m.primary,
                "width": m.size.map(|size| size.0),
                "height": m.size.map(|size| size.1),
                "scale": m.scale,
                "powered": m.powered,
                "frame_origin": m.frame_origin.map(|(x,y)| json!({"x":x,"y":y})),
                "frame_x": m.frame_origin.map(|at| at.0),
                "frame_y": m.frame_origin.map(|at| at.1),
            })
        })
        .collect();
    answer(text, facts)
}

pub(crate) fn terminated(pid: u32, how: Terminated) -> ToolResult {
    let (did, seen) = match how {
        Terminated::Requested => ("Asked the system to end", None),
        Terminated::Ended => ("Ended", None),
        Terminated::Observed(sign) => ("Ended", Some(sign)),
    };
    let effect = seen.map_or("unverifiable", |_| "confirmed");
    let seen_text = seen
        .map(|sign| format!(" (seen: {sign})"))
        .unwrap_or_default();
    answer(
        format!("✅ {did} pid {pid}{seen_text}."),
        json!({
            "status": "terminated",
            "effect": effect,
            "pid": pid,
            "terminated": how != Terminated::Requested,
            "observation": seen,
        }),
    )
}

/// What a capture of a session shows when only its X11 clients can be read.
pub const X11_WINDOWS_ONLY: &str = "X11 windows only: the X server cannot read its root window \
     (rootless Xwayland) and no compositor capture route answered, so native Wayland windows are \
     missing from it and X11 windows under them show through";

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
    use crate::os::{Monitors, WindowId};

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
        let (text, facts) = wire(window_list(inventory));
        assert!(text.contains("pid 7") && text.contains("\"Notepad.exe\" (pid 9)"));
        assert_eq!(facts["windows"], json!([]));
    }

    #[test]
    fn a_desktop_screenshot_names_its_windows_in_its_own_pixels() {
        let windows = [listed(WindowDetail::Linux)];
        let text = desktop_windows(
            &windows,
            crate::region::Region::full((1920, 1080)),
            (1280, 720),
        );
        assert!(text.contains("pid=4321 window_id=48234499 \"Untitled 1\" 1280x702 at (0,18)"));
        assert!(text.contains("app=libreoffice"));
        let crop = crate::region::Region {
            x: 12.,
            y: 7.,
            width: 400.,
            height: 200.,
        };
        assert!(desktop_windows(&windows, crop, (200, 100)).contains("at (-6,10)"));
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
            primary: false,
            size: Some((1920, 1080)),
            scale: 1.0,
            powered: frame_origin.is_some(),
            frame_origin,
        };
        shown.width = 3840;
        shown.monitors = Some(Monitors {
            origin: (-1920, 0),
            all_displays: false,
            outputs: vec![monitor("DP-1", Some((1920, 0))), monitor("DP-2", None)],
        });
        let (text, facts) = wire(display(shown));
        assert!(text.starts_with(
            "✅ Desktop frame: 3840x1080 pixels @ 1.5x, spanning every monitor that is on.\n"
        ));
        assert!(text.contains("DP-1 1920x1080 on, at (1920,0) in the desktop frame"));
        assert!(text.contains("DP-2 off (standby), not in the desktop frame"));
        assert_eq!(facts["frame_origin"], json!({"x": -1920, "y": 0}));
        assert_eq!(facts["monitors"][1]["frame_x"], Value::Null);
    }

    #[test]
    fn a_main_display_is_not_said_to_span_the_monitors_beside_it() {
        let text = |at: (i32, i32)| {
            let monitor = |name: &str, size, scale, at| Monitor {
                name: name.into(),
                primary: false,
                size: Some(size),
                scale,
                powered: true,
                frame_origin: Some(at),
            };
            let shown = Display {
                width: 1728,
                height: 1117,
                unit: "points",
                scale: 2.0,
                monitors: Some(Monitors {
                    origin: (0, 0),
                    all_displays: false,
                    outputs: vec![
                        monitor("display-1", (1728, 1117), 2.0, (0, 0)),
                        monitor("display-7", (1000, 1000), 1.0, at),
                    ],
                }),
            };
            wire(display(shown)).0
        };
        // Left, above, right and below, then across the right and lower edges.
        let beside = [(-1000, 0), (0, -1000), (1728, 0), (0, 1117)];
        for (x, y) in beside.into_iter().chain([(729, 0), (0, 118)]) {
            assert_eq!(
                text((x, y)),
                format!(
                    "✅ Main display: 1728x1117 points @ 2x (default capture covers the main \
                     display only).\n\
                     display-1 1728x1117 on, at (0,0)\n\
                     display-7 1000x1000 on, at ({x},{y})"
                )
            );
        }
        // Up to both edges is still inside.
        assert!(text((728, 117)).starts_with("✅ Desktop frame: "));
        // No corner is far enough out to wrap around.
        assert!(text((i32::MAX, i32::MAX)).starts_with("✅ Main display: "));
    }

    #[test]
    fn a_pointer_nobody_reports_is_not_a_position() {
        let at = |source| Some(Pointer { x: 4, y: 5, source });
        let (text, facts) = wire(pointer(at(PointerSource::Os)));
        assert_eq!(
            (text.as_str(), facts),
            ("✅ Cursor at (4, 5)", json!({"x": 4, "y": 5}))
        );
        let (_, facts) = wire(pointer(at(PointerSource::LastSent)));
        assert_eq!(facts["source"], "synthetic");
        assert_eq!(wire(pointer(None)).1["available"], false);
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

mod delegation;
pub use delegation::*;
mod reply;
pub use reply::*;
mod schema;
pub use schema::*;
mod runtime;
pub use runtime::*;
mod dispatch;
pub(crate) use dispatch::*;
mod consent;
pub use consent::*;
mod inventory;
pub use inventory::*;
mod sessions;
pub use crate::lanes::{DesktopCall, DesktopLease};
pub use sessions::*;

pub(crate) fn health_result(report: &crate::health_report::Report) -> ToolResult {
    let facts = serde_json::to_value(report)
        .unwrap_or_else(|_| json!({"schema_version":"1","error":"serialize_failed"}));
    ToolResult::text(crate::health_report::text_summary(report)).with_structured(facts)
}
