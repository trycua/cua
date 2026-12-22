// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::input::focus_guard::X as X11;
use async_trait::async_trait;
use cua_driver_core::{
    image_utils::ScreenshotEncoding,
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    window_target::{
        describe_candidates, resolve_pid_window_target, PidWindowTargetResolution,
        WindowTargetCandidate,
    },
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    framed_elements_first, non_ax_escalation, popup_menu_elements, rects_intersect, ToolState,
    WindowOverlays,
};
use crate::routes::LinuxCapture as _;

// ── get_window_state ─────────────────────────────────────────────────────────

/// The largest window screenshot delivered as-is. The Anthropic API downsizes
/// any image above ~1.15 megapixels before the model sees it, so a 1568x861
/// PNG reached the model as ~1447x795 while the driver still mapped its x/y
/// as 1568x861: every pixel click landed a uniform 0.94x short. Capping here
/// keeps "pixels of THIS screenshot" true for the image the model reads.
const WINDOW_SCREENSHOT_MAX_PIXELS: u64 = 1_150_000;

/// The long edge a `w`x`h` image must shrink to so that it holds at most
/// `max_pixels` pixels; `None` when it already fits.
fn megapixel_long_edge_cap(w: u32, h: u32, max_pixels: u64) -> Option<u32> {
    let pixels = u64::from(w) * u64::from(h);
    if w == 0 || h == 0 || pixels <= max_pixels {
        return None;
    }
    let long = w.max(h) as f64;
    let short = w.min(h) as f64;
    let mut edge = (long * (max_pixels as f64 / pixels as f64).sqrt()).floor() as u32;
    // The resizer rounds both sides; step down until the rounded image fits.
    while edge > 1 {
        let scale = edge as f64 / long;
        let fits = ((long * scale).round() as u64) * ((short * scale).round() as u64) <= max_pixels;
        if fits {
            break;
        }
        edge -= 1;
    }
    Some(edge)
}

/// The pid's topmost window when the KWin adapter listed it. Other compositors,
/// and a KWin that doesn't let this executable enumerate, keep the existing choice.
fn kwin_topmost_window(pid: u32) -> Option<u64> {
    if !crate::session::is_wayland() || !crate::wayland::kwin_capture::may_be_session() {
        return None;
    }
    super::impl_::pid_fallback_window_resolver()(i64::from(pid))
        .filter(|window| crate::wayland::kwin_capture::knows_window(*window))
}

/// The window a pid-only read means when the input resolver chose none.
#[derive(Debug, PartialEq)]
enum PidRead {
    Window(u64),
    Ambiguous(Vec<WindowTargetCandidate>),
    NotFound,
}

/// A pid's one listed window is read even off-screen, as `list_windows` shows
/// it. Several with no focus or stacking to choose by are the caller's choice.
fn listed_pid_window(candidates: Vec<WindowTargetCandidate>) -> PidRead {
    match resolve_pid_window_target(candidates) {
        PidWindowTargetResolution::NotFound => PidRead::NotFound,
        PidWindowTargetResolution::Resolved(candidate) => PidRead::Window(candidate.window_id),
        PidWindowTargetResolution::Ambiguous(candidates) => PidRead::Ambiguous(candidates),
    }
}

fn ambiguous_pid_read(pid: u32, candidates: Vec<WindowTargetCandidate>) -> ToolResult {
    ToolResult::error(format!(
        "pid {pid} owns more than one window and none is known to be in use: {}. Provide \
         window_id.",
        describe_candidates(&candidates)
    ))
    .with_structured(json!({
        "code": "ambiguous_window_target",
        "effect": "refused",
        "pid": pid,
        "candidates": candidates
    }))
}

#[cfg(test)]
mod pid_read_tests {
    use super::{listed_pid_window, PidRead, WindowTargetCandidate};

    fn candidate(window_id: u64, is_on_screen: bool) -> WindowTargetCandidate {
        WindowTargetCandidate {
            window_id,
            transient_for: None,
            title: format!("w{window_id}"),
            app_name: None,
            is_on_screen,
        }
    }

    #[test]
    fn a_pid_s_only_listed_window_is_read_even_off_screen() {
        assert_eq!(
            listed_pid_window(vec![candidate(5, false)]),
            PidRead::Window(5)
        );
        assert_eq!(listed_pid_window(Vec::new()), PidRead::NotFound);
        let several = vec![candidate(5, false), candidate(6, true)];
        assert_eq!(
            listed_pid_window(several.clone()),
            PidRead::Ambiguous(several)
        );
    }
}

#[cfg(test)]
mod megapixel_cap_tests {
    use super::{megapixel_long_edge_cap, WINDOW_SCREENSHOT_MAX_PIXELS};

    #[test]
    fn a_window_shot_above_the_api_threshold_is_capped_below_it() {
        let edge =
            megapixel_long_edge_cap(1568, 861, WINDOW_SCREENSHOT_MAX_PIXELS).expect("capped");
        let scale = edge as f64 / 1568.0;
        let (w, h) = (
            (1568.0 * scale).round() as u64,
            (861.0 * scale).round() as u64,
        );
        assert!(w * h <= WINDOW_SCREENSHOT_MAX_PIXELS, "{w}x{h}");
        assert!((1440..1568).contains(&edge), "{edge}");
    }

    #[test]
    fn a_shot_within_the_threshold_is_left_alone() {
        assert_eq!(
            megapixel_long_edge_cap(1280, 800, WINDOW_SCREENSHOT_MAX_PIXELS),
            None
        );
        assert_eq!(
            megapixel_long_edge_cap(0, 800, WINDOW_SCREENSHOT_MAX_PIXELS),
            None
        );
    }
}

/// Append ` @(cx,cy) WxH` to each markdown row whose `[N]` has a
/// `screenshot_frame`: the element's centre and size in the window screenshot's
/// pixels, the space `move_cursor` / `click` x,y use. `None` when no row has
/// one (nothing changes). Rows keep their order and indices.
fn annotate_markdown_with_frames(
    markdown: &str,
    elements: &[Value],
    display_frames: &[Option<(i64, i64, i64, i64)>],
) -> Option<String> {
    let mut frames: std::collections::HashMap<u64, (i64, i64, i64, i64)> =
        std::collections::HashMap::new();
    for entry in elements {
        let (Some(index), Some(frame)) = (
            entry["element_index"].as_u64(),
            entry.get("screenshot_frame").filter(|f| f.is_object()),
        ) else {
            continue;
        };
        let get = |k: &str| frame[k].as_f64().map(|v| v.round() as i64);
        if let (Some(x), Some(y), Some(w), Some(h)) = (get("x"), get("y"), get("w"), get("h")) {
            if w > 0 && h > 0 {
                frames.insert(index, (x, y, w, h));
            }
        }
    }
    // Display-only rows are the unindexed lines, in the order the walk saw
    // them; align only when the counts agree (a filtered read does not).
    let unindexed = |line: &str| {
        let rest = line
            .trim_end_matches('\n')
            .trim_start_matches([' ', '-', '+', '~']);
        !rest.starts_with('[') && !rest.is_empty()
    };
    let display_aligned = !display_frames.is_empty()
        && markdown.lines().filter(|l| unindexed(l)).count() == display_frames.len();
    if frames.is_empty() && !display_aligned {
        return None;
    }
    let mut next_display = 0usize;
    let mut changed = false;
    let mut out = String::with_capacity(markdown.len() + frames.len() * 18);
    for line in markdown.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let rest = body.trim_start_matches([' ', '-', '+', '~']);
        let frame = rest
            .strip_prefix('[')
            .and_then(|r| r.split_once(']'))
            .and_then(|(n, _)| n.parse::<u64>().ok())
            .and_then(|n| frames.get(&n));
        match frame {
            Some((x, y, w, h)) => {
                out.push_str(body);
                out.push_str(&format!(" @({},{}) {w}x{h}", x + w / 2, y + h / 2));
                out.push_str(&line[body.len()..]);
                changed = true;
            }
            None if display_aligned && unindexed(line) => {
                let slot = display_frames.get(next_display).copied().flatten();
                next_display += 1;
                match slot.filter(|(_, _, w, h)| *w > 0 && *h > 0) {
                    Some((x, y, w, h)) => {
                        out.push_str(body);
                        out.push_str(&format!(" @({},{}) {w}x{h}", x + w / 2, y + h / 2));
                        out.push_str(&line[body.len()..]);
                        changed = true;
                    }
                    None => out.push_str(line),
                }
            }
            None => out.push_str(line),
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod row_bounds_tests {
    use super::annotate_markdown_with_frames;
    use serde_json::json;

    #[test]
    fn rows_gain_centre_and_size_from_screenshot_frames() {
        let md =
            "- [0] frame \"A\"\n  - [1] push button \"Share\" [actions=[click]]\n  - label \"x\"\n";
        let elements = vec![
            json!({"element_index": 1, "screenshot_frame": {"x": 100, "y": 40, "w": 60, "h": 20}}),
            json!({"element_index": 7}),
        ];
        let out = annotate_markdown_with_frames(md, &elements, &[]).unwrap();
        assert!(
            out.contains("[1] push button \"Share\" [actions=[click]] @(130,50) 60x20\n"),
            "{out}"
        );
        assert!(out.contains("- [0] frame \"A\"\n"), "{out}");
        assert!(out.contains("  - label \"x\"\n"), "{out}");
    }

    #[test]
    fn display_rows_take_frames_in_walk_order_when_counts_agree() {
        let md = "- frame = \"W\"\n  - label = \"Hover here\"\n    - [0] push button \"Go\"\n";
        let display = vec![None, Some((10, 20, 100, 30))];
        let out = annotate_markdown_with_frames(md, &[], &display).unwrap();
        assert!(
            out.contains("label = \"Hover here\" @(60,35) 100x30\n"),
            "{out}"
        );
        assert!(out.contains("- frame = \"W\"\n"), "{out}");
        // A filtered read has fewer rows than the walk: nothing is guessed.
        assert_eq!(
            annotate_markdown_with_frames("  - label = \"x\"\n", &[], &display),
            None
        );
    }

    #[test]
    fn no_frames_leaves_the_tree_unchanged() {
        assert_eq!(
            annotate_markdown_with_frames("- [1] a\n", &[json!({"element_index": 1})], &[]),
            None
        );
    }
}

/// Build a single structured element entry for `get_window_state`.
/// Returns `None` when the node has no `element_index` (non-actionable rows).
fn build_element_entry(
    n: &crate::atspi::AtspiNode,
    snapshot_id: Option<u32>,
    bounds: Option<(i32, i32, u32, u32)>,
) -> Option<serde_json::Value> {
    let idx = n.element_index?;
    // `label` mirrors what a human reading the markdown row would call this
    // element: its name, else its description (Qt keeps a button's tooltip
    // there: "Play"/"Pause"). Never its value: four spin buttons all labelled
    // "0.0" cannot be told apart — such a control is `unlabelled` instead,
    // with its place among its siblings in `description`.
    let unlabelled = n.name.is_none()
        && n.description
            .as_deref()
            .is_some_and(|d| d.starts_with(crate::atspi::native::UNLABELLED_NOTE_PREFIX));
    let label = n
        .name
        .clone()
        .or_else(|| n.description.clone().filter(|_| !unlabelled));
    let mut entry = json!({
        "element_index": idx,
        "role": n.role,
        "depth": n.depth,
    });
    if let Some(snapshot_id) = snapshot_id {
        entry["element_token"] = json!(cua_driver_core::element_token::token_for(snapshot_id, idx));
    }
    if n.in_web_content {
        entry["in_web_content"] = json!(true);
    }
    if let Some(label) = label {
        entry["label"] = json!(label);
    }
    if unlabelled {
        entry["unlabelled"] = json!(true);
    }
    // Surface the element's value separately from `label` (which collapses
    // name→value→description): a field with both a name AND typed text would
    // otherwise hide the text from a caller reading the structured side,
    // leaving it only in tree_markdown. See the macOS get_window_state builder
    // for the rationale.
    if let Some(value) = n.value.clone().filter(|v| !v.is_empty()) {
        entry["value"] = json!(value);
    }
    if let Some(enabled) = n.enabled {
        entry["enabled"] = json!(enabled);
    }
    if let Some(selected) = n.selected {
        entry["selected"] = json!(selected);
    }
    let actions: Vec<String> = n
        .actions
        .iter()
        .filter(|a| !a.trim().is_empty())
        .cloned()
        .collect();
    if !actions.is_empty() {
        entry["actions"] = json!(actions);
    }
    if let Some(parent) = n.parent_element_index {
        entry["parent_index"] = json!(parent);
    }
    if let Some((x, y, w, h)) = bounds {
        entry["frame"] = json!({ "x": x, "y": y, "w": w, "h": h });
    }
    if let Some(description) = n.description.clone().filter(|d| !d.is_empty()) {
        entry["description"] = json!(description);
    }
    Some(entry)
}

// Override-redirect windows include unrelated overlays, even unnamed
// screen-sized ones. Resolve missing _NET_WM_PID via XRes before attributing
// a popup to the app or switching to a screen capture.
fn app_popup(x: &X11, popup: &crate::input::PopupWindow, pid: u32) -> bool {
    match popup.pid {
        Some(owner) => owner == pid,
        None => crate::x11::window_belongs_to_pid_on(&x.conn, popup.window, pid),
    }
}

fn window_observation(
    x: &X11,
    pid: u32,
    xid: u64,
) -> (WindowOverlays, Option<crate::x11::WindowInfo>) {
    let windows = crate::x11::observation_windows(&x.conn, x.root, pid).unwrap_or_default();
    let bounds = |w: &crate::x11::WindowInfo| (w.x, w.y, w.width, w.height);
    let mut out = WindowOverlays {
        window_rect: windows
            .iter()
            .find(|w| w.xid == xid && w.width != 0 && w.height != 0)
            .map(bounds)
            .or_else(|| crate::x11::window_info(xid).as_ref().map(bounds)),
        ..Default::default()
    };
    let over = |rect| {
        out.window_rect
            .is_some_and(|target| rects_intersect(rect, target))
    };
    let mut covers = false;
    let mut target = None;
    for window in windows {
        if window.xid == xid {
            // Metadata and overlay bounds describe the same inventory.
            // A cross-process transient is not the pid's own window.
            target = (window.pid == Some(pid)).then_some(window);
            continue;
        }
        if !window.is_on_screen || window.width == 0 || window.height == 0 {
            continue;
        }
        let Some(owner) = crate::x11::transient_for(window.xid) else {
            continue;
        };
        covers |= over(bounds(&window));
        let mut dialog = json!({
            "window_id": window.xid,
            "title": window.title,
            "transient_for": owner,
            "modal": crate::x11::window_is_modal(window.xid),
            "bounds": { "x": window.x, "y": window.y, "width": window.width, "height": window.height },
        });
        if window.pid != Some(pid) {
            dialog["owning_pid"] = json!(window.pid);
        }
        out.dialogs.push(dialog);
    }
    for mut popup in x.popup_windows() {
        if popup.window == xid || !app_popup(x, &popup, pid) {
            continue;
        }
        popup.pid = Some(pid);
        covers |= over((popup.x, popup.y, popup.width, popup.height));
        out.popups.push(popup.to_json());
    }
    out.covers_window = covers;
    (out, target)
}

pub struct GetWindowStateTool {
    pub(crate) state: Arc<ToolState>,
}

const COLD_START_WALK_TIMEOUT_MS: u64 = 2_000;

/// The AT-SPI walker's own node budget when the caller gives none.
const LINUX_DEFAULT_MAX_ELEMENTS: usize = 5_000;

/// The AT-SPI walker's own caps, which bound the saved walk defaults. It has
/// no depth cap.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: LINUX_DEFAULT_MAX_ELEMENTS,
        max_depth: None,
    };

static GWS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for GetWindowStateTool {
    fn def(&self) -> &ToolDef {
        GWS_DEF.get_or_init(|| ToolDef {
            name: "get_window_state".into(),
            description: "Read a window's AT-SPI tree and screenshot. Compare both. For row [N] use element_token \
                `<snapshot_id>:N`. Each tree read replaces this session's tokens for that window. Use \
                `since:\"latest\"` for changes or `query` to narrow a large tree. Truncated results are \
                partial.\n\
                \n\
                `@(cx,cy) WxH` and screenshot_frame use the delivered image's pixels for clicks and \
                hovers. `frame` uses screen coordinates. frame_scale reports resizing (default cap 1568 px \
                and 1.15 MP). On Wayland, surface_identity_unproven omits the image when the surface \
                cannot be identified. window_minimized omits stale KWin images.\n\
                \n\
                For an open context menu or popover, read the click result's `popup.window_id` to get its \
                item tokens. These windows are absent from list_windows.".into(),
            input_schema: cua_driver_core::window_state_view::extend_input_schema(json!({"type":"object","required":["pid"],"properties":{
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid":{"type":"integer","description":"Process ID that owns the window."},
                "window_id":{"type":"integer","description":"ID from list_windows or popup.window_id from a click. Defaults to the open popup, then the focused, active or largest window of pid."},
                "include_accessibility_tree":{"type":"boolean",
                    "description":"Default true. False returns only the screenshot and window metadata, preserving existing tokens. At least one of tree or screenshot is required."},
                "include_screenshot":{"type":"boolean",
                    "description":"Default true. False returns the tree only."},
                "screenshot_out_file":{"type":"string",
                    "description":"When set, write the PNG to this file path (~ expanded) instead of embedding base64 in the response. The structured output carries screenshot_file_path instead."},
                "query":{"type":"string","description":"Case-insensitive substring (a|b for either). Returns matching rows and ancestors with original indices. Compare returned_element_count and total_element_count."},
                "max_elements":{"type":"integer","minimum":1,"description":"Walk limit (default 250 or saved setting, 5000 with full_output). With query, limits matching rows instead (default 5000). timeout_ms bounds the search."},
                "max_depth":{"type":"integer","minimum":1,"description":"AT-SPI depth excluding anonymous wrappers. Uncapped unless a default is saved for reads without query or full_output."},
                "timeout_ms": cua_driver_core::tool_schema::timeout_ms_schema(),
                "max_image_dimension":{"type":"integer","minimum":0,"description":"Override the screenshot long-edge limit in pixels. 0 gives native resolution."}
            },"additionalProperties":false})),
            read_only: true, destructive: false, idempotent: false, open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let display_only = match cua_driver_core::window_state_view::display_only(&args) {
            Ok(display_only) => display_only,
            Err(refusal) => return refusal,
        };
        use cua_driver_core::tool_args::ArgsExt;
        let pid = match args.require_u32("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        // `window_id` omitted: on KWin the pid's topmost window, else the open
        // popup menu of this pid when one is mapped (a context menu the caller
        // wants to read), else its focused / dialog / active / largest window.
        let xid = match args.opt_u64("window_id") {
            Some(v) => v,
            None => {
                let chosen = tokio::task::spawn_blocking(move || {
                    // A KWin handle first: X11's popup and focus reads can't choose among them.
                    if let Some(window) = kwin_topmost_window(pid) {
                        return PidRead::Window(window);
                    }
                    if let Some(popup) = X11::open().ok().and_then(|x| {
                        x.popup_windows()
                            .into_iter()
                            .rev()
                            .find(|p| app_popup(&x, p, pid))
                    }) {
                        return PidRead::Window(popup.window);
                    }
                    super::impl_::pid_fallback_window_resolver()(i64::from(pid))
                        .map(PidRead::Window)
                        .unwrap_or_else(|| {
                            listed_pid_window(super::impl_::pid_window_target_candidates(
                                i64::from(pid),
                            ))
                        })
                })
                .await
                .unwrap_or(PidRead::NotFound);
                match chosen {
                    PidRead::Window(v) => v,
                    PidRead::Ambiguous(candidates) => {
                        return ambiguous_pid_read(pid, candidates);
                    }
                    PidRead::NotFound => {
                        let message = tokio::task::spawn_blocking(move || {
                            crate::atspi::no_windows_error(pid)
                        })
                        .await
                        .unwrap_or_else(|error| format!("Task error: {error}"));
                        return ToolResult::error(message);
                    }
                }
            }
        };
        let max_image_dimension = match args.get("max_image_dimension") {
            None => None,
            Some(value) => match value.as_u64().and_then(|value| u32::try_from(value).ok()) {
                Some(value) => Some(value),
                None => {
                    return ToolResult::error(
                        "get_window_state.max_image_dimension must be an integer from 0 through 4294967295.",
                    )
                    .with_structured(json!({ "code": "invalid_arguments" }))
                }
            },
        };
        let explicit_max_image_dimension = max_image_dimension.is_some();
        let max_dim = max_image_dimension
            .unwrap_or_else(|| self.state.config.read().unwrap().max_image_dimension);
        let view = match cua_driver_core::window_state_view::ViewOptions::from_args(&args) {
            Ok(view) => view,
            Err(refusal) => return refusal,
        };
        let query = args.opt_str("query");
        let session_id = args.opt_str("_session_id");
        // include_screenshot (default true) — the perf opt-out. The tree+screenshot
        // pair is the default; `include_screenshot:false` skips the grab and returns
        // tree only (the cheap re-index path before an element ax action). A
        // screenshot_out_file still forces a capture (to disk), regardless.
        let include_screenshot = args.get("include_screenshot").and_then(|v| v.as_bool());
        // `include_accessibility_tree` (default true) mirrors include_screenshot:
        // set false to SKIP the AT-SPI walk and return just the screenshot +
        // window metadata (the capture-only / preview path).
        let want_tree = args
            .get("include_accessibility_tree")
            .and_then(|v| v.as_bool())
            != Some(false);
        // screenshot_out_file: when set, write the PNG to disk and surface the
        // path instead of embedding base64 in the response. `~` expands.
        let screenshot_out_file = args.opt_str("screenshot_out_file").map(|s| {
            if let Some(rest) = s.strip_prefix("~/") {
                let home = std::env::var("HOME").unwrap_or_default();
                format!("{home}/{rest}")
            } else {
                s
            }
        });
        // Optional caps — when omitted, the saved defaults or the AT-SPI
        // walker's built-in ones apply (#22865). `display_only` is the public
        // form of the internal observation-only read: pixels for a preview,
        // with no snapshot or capture change.
        let observation_only = display_only
            || args
                .get("_observation_only")
                .and_then(|value| value.as_bool())
                == Some(true);
        let walk_defaults = cua_driver_core::walk_defaults::active();
        let max_elements = view.max_elements(&args, WALK_LIMITS, walk_defaults, observation_only);
        let max_depth = view.max_depth(&args, WALK_LIMITS, walk_defaults, observation_only);
        let timeout_ms = walk_defaults.resolve_timeout(
            args.get("timeout_ms"),
            (!self
                .state
                .snapshots
                .contains_semantic_window(pid as i32, xid))
            .then_some(COLD_START_WALK_TIMEOUT_MS),
        );
        let walk_timeout = std::time::Duration::from_millis(timeout_ms);

        let process_is_live = crate::proc_fs::is_process_live(pid);
        // One connection for this observation. Do not cache window lists
        // across the AX walk or share an event queue with the desktop feed.
        let probe = if crate::session::is_wayland() {
            None
        } else {
            match X11::open() {
                Ok(x) => Some(x),
                Err(error) => {
                    return ToolResult::error(format!("cannot observe X11 window: {error}"))
                }
            }
        };
        let popup_meta = probe.as_ref().and_then(|x| x.popup_info(xid));
        let wayland_record = if probe.is_none() {
            match tokio::task::spawn_blocking(move || {
                crate::inventory::resolve(crate::inventory::WindowKey::current(xid), Some(pid))
            })
            .await
            {
                Ok(Ok(record)) => Some(record),
                Ok(Err(error)) => {
                    return ToolResult::error(format!(
                        "Window {xid} for pid {pid} is unavailable: {error:#}"
                    ))
                }
                Err(error) => {
                    return ToolResult::error(format!("Window enumeration failed: {error}"))
                }
            }
        } else {
            None
        };
        let wayland_meta = wayland_record.as_ref().map(|r| r.info.clone());
        let window_matches = if let Some(x) = &probe {
            crate::x11::window_belongs_to_pid_on(&x.conn, xid, pid)
                || popup_meta.as_ref().is_some_and(|popup| popup.pid == Some(pid))
                // An explicit transient (e.g. a GIMP export dialog) can run
                // in another process. Preserve the original parent-chain check.
                || crate::x11::list_cross_pid_transient_windows(pid)
                    .iter()
                    .any(|w| w.xid == xid)
        } else {
            wayland_meta.as_ref().is_some_and(|w| w.pid == Some(pid))
        };
        if !process_is_live || !window_matches {
            return ToolResult::error(format!(
                "Window target pid {pid}, window_id {xid} is stale or no longer running; refresh list_windows."
            ));
        }

        // By default walk the AT-SPI tree and capture the screenshot. The
        // tree+screenshot pair is the default so the agent grounds on both and
        // cross-checks the (sometimes-lying) tree against the frame. An explicit
        // `include_screenshot:false` skips the grab; an unproven Wayland surface
        // returns the tree with a typed screenshot error instead of unrelated pixels.
        let should_capture = include_screenshot != Some(false) || screenshot_out_file.is_some();
        if !want_tree && !should_capture {
            return ToolResult::error(
                "Nothing to return: both include_accessibility_tree:false and \
                 include_screenshot:false. Set at least one to true, or pass \
                 screenshot_out_file to force a capture.",
            );
        }
        let state = self.state.clone();
        let state_for_capture = state.clone();
        let query_for_walk = query.clone();

        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            // Skip the AT-SPI walk on the capture-only path
            // (include_accessibility_tree:false).
            let tree_result = if want_tree {
                Some(crate::atspi::walk_tree_bounded_within(
                    pid,
                    xid,
                    query_for_walk.as_deref(),
                    Some(max_elements),
                    max_depth,
                    walk_timeout,
                ))
            } else {
                None
            };
            let binds_window = tree_result.as_ref().is_some_and(|tree| {
                crate::atspi::snapshot_binds_window(pid, xid, tree.window_scoped, tree.trusted)
            });
            // Bounds and element indices come from the same captured AT-SPI
            // traversal. Joining two live walks by ordinal mis-associated
            // Chromium controls when its lazy subtree changed between walks.
            let bounds = tree_result
                .as_ref()
                .map(|tree| tree.bounds.clone())
                .unwrap_or_default();
            // Capture and DELIVER the screenshot alongside the tree by default — the
            // grounding frame the agent cross-checks the tree against. With
            // screenshot_out_file set, write to disk and surface the path instead
            // of embedding base64; otherwise embed base64. Skipped only when
            // include_screenshot:false and no disk path was requested.
            // Keep the exact delivered PNG for capture publication. The action
            // binding must identify the bytes returned to the caller, including
            // any max-dimension resize, rather than the backend's raw frame.
            let mut screenshot_error = None;
            let mut provenance = None;
            let mut capture_map = None;
            let geometry_status = wayland_record.as_ref()
                .map_or("exact", |r| r.geometry_status());
            // Popups and dialogs remain separate targets. A root rectangle
            // would expose unrelated surfaces covering the requested window.
            let (overlays, window_meta) = match &probe {
                Some(x) => window_observation(x, pid, xid),
                None => (WindowOverlays::default(), wayland_meta),
            };
            let screenshot = if should_capture {
                let preview = (!want_tree && max_dim > 0).then_some(max_dim);
                use crate::capture::WindowCapture;
                let request=wayland_record.map(WindowCapture::Resolved)
                    .unwrap_or_else(||WindowCapture::request(xid, Some(pid)));
                let captured=crate::routes::routes().capture_window(request, preview);
                match captured {
                    Ok(frame) => {
                        let orig_w = frame.map.local_size.0;
                        provenance = Some(frame.evidence());
                        let raw = frame.image;
                        // X11 can resize pixels directly. Only the final PNG
                        // is delivered and published as an action frame.
                        let (png, w, h) = raw.encode(max_dim, ScreenshotEncoding::Png)?;
                        // An explicit per-call max_image_dimension (0 = native)
                        // is authoritative; the model-safe cap applies otherwise.
                        let cap = if explicit_max_image_dimension {
                            None
                        } else {
                            megapixel_long_edge_cap(w, h, WINDOW_SCREENSHOT_MAX_PIXELS)
                        };
                        let png = match cap {
                            Some(edge) => crate::capture::resize_png_if_needed(&png, edge)?,
                            None => png,
                        };
                        let (w, h) = crate::capture::png_dimensions_pub(&png)?;
                        let original_w = (w != orig_w).then_some(orig_w);
                        let (b64, file_path) = if let Some(ref path) = screenshot_out_file {
                            std::fs::write(path, &png)?;
                            (None, Some(path.clone()))
                        } else {
                            use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
                            (Some(B64.encode(&png)), None)
                        };
                        let capture_id = match (observation_only, frame.map.native) {
                            (false, Some(dimensions)) => Some(crate::capture_action_frame::publish_window(
                                &state_for_capture.capture_service,
                                &args,
                                &png,
                                pid,
                                frame.map.key.id,
                                (w, h),
                                dimensions,
                            )?),
                            _ => None,
                        };
                        capture_map = Some(frame.map);
                        Some((b64, file_path, w, h, original_w, capture_id))
                    }
                    // The window passed the ownership check above and went
                    // away during the AT-SPI walk (a document closed by the
                    // action being observed): a stale target, not a capture
                    // failure.
                    Err(_) if !crate::session::is_wayland() && !crate::x11::window_exists(xid) => {
                        return Err(anyhow::anyhow!(
                            "Window target pid {pid}, window_id {xid} is stale or no longer running; refresh list_windows."
                        ));
                    }
                    Err(error) => {
                        // A tree is still useful when no screenshot is safe.
                        screenshot_error = Some(error);
                        None
                    }
                }
            } else {
                None
            };
            Ok((
                tree_result,
                screenshot,
                bounds,
                screenshot_error,
                provenance,
                capture_map,
                geometry_status,
                (overlays, window_meta),
                binds_window,
            ))
        })
        .await;

        match result {
            Ok(Ok((
                tree_opt,
                shot_opt,
                bounds,
                screenshot_error,
                provenance,
                capture_map,
                geometry_status,
                (overlays, window_meta),
                binds_window,
            ))) => {
                let mut content = Vec::new();
                let mut structured =
                    json!({"window_id":xid,"pid":pid,"geometry_status":geometry_status});
                if let Some(provenance) = provenance {
                    structured["capture_provenance"] = json!(provenance);
                }
                let screenshot_scale = shot_opt.as_ref().map(|(_, _, w, _, original_w, _)| {
                    original_w.map_or(1.0, |ow| ow as f64 / *w as f64)
                });
                let mut published_snapshot = false;
                let mut invalidated = Vec::new();

                if let Some(mut tr) = tree_opt {
                    let count = tr
                        .nodes
                        .iter()
                        .filter(|n| n.element_index.is_some())
                        .count();
                    let mut header = format!(
                        "window_id={xid} pid={pid} elements={count} walk_ms={}\n",
                        tr.elapsed_ms
                    );
                    let source_reason =
                        describe_tree_source(&tr, binds_window, timeout_ms, &mut header);
                    header.push('\n');
                    let markdown_slot = content.len();
                    let markdown_header = header.clone();
                    content.push(cua_driver_core::protocol::Content::text(
                        header + &tr.tree_markdown,
                    ));
                    structured["element_count"] = json!(count);
                    // `elements_complete` is a real claim now: a native walk that
                    // finished without hitting the deadline / node budget saw
                    // every node the application publishes. Truncated or
                    // fallback trees keep negative existence unknown.
                    structured["elements_complete"] = json!(tr.trusted && !tr.truncated);
                    structured["truncated"] = json!(tr.truncated);
                    if let Some(reason) = &tr.truncation_reason {
                        structured["truncation_reason"] = json!(reason);
                    }
                    structured["nodes_visited"] = json!(tr.nodes_visited);
                    structured["nodes_pending"] = json!(tr.nodes_pending);
                    structured["bounds_complete"] = json!(tr.bounds_complete);
                    if let Some(reason) = &tr.frame_suppressed {
                        structured["frame_suppressed"] = json!(true);
                        structured["frame_suppressed_reason"] = json!(reason);
                    }
                    structured["walk_elapsed_ms"] = json!(tr.elapsed_ms as u64);
                    structured["timeout_ms"] = json!(timeout_ms);
                    structured["tree_markdown"] = json!(tr.tree_markdown);

                    // Elements bind to this window only when the walk proved
                    // the window's scope (`snapshot_binds_window`).
                    let target_scoped = binds_window;
                    if !observation_only && !target_scoped {
                        invalidated.extend(state.snapshots.remove(
                            pid as i32,
                            xid,
                            session_id.as_deref(),
                        ));
                        crate::atspi::snapshot::forget_window(pid, xid);
                    }
                    let (snapshot_id, replaced) = (!observation_only && target_scoped)
                        .then(|| {
                            state.snapshots.publish_for_session(
                                pid as i32,
                                xid,
                                crate::atspi::snapshot::update_snapshot(
                                    pid, xid, &tr.nodes, &tr.bounds,
                                ),
                                session_id.as_deref(),
                                screenshot_scale,
                            )
                        })
                        .flatten()
                        .unzip();
                    published_snapshot = snapshot_id.is_some();
                    invalidated.extend(replaced.into_iter().flatten());

                    // Structured `elements` array: one entry per actionable node.
                    // Shape: `{element_index, element_token, role, label,
                    // depth, actions?, parent_index?, frame?: {x,y,w,h}}`. Frame is
                    // included whenever AT-SPI Component.GetExtents(Screen)
                    // reported usable bounds; omitted otherwise (some
                    // toolkits leave bounds unset on hidden / virtual
                    // elements).
                    use std::collections::HashMap;
                    let bounds_by_idx: HashMap<usize, (i32, i32, u32, u32)> = bounds
                        .into_iter()
                        .map(|(i, x, y, w, h)| (i, (x, y, w, h)))
                        .collect();
                    let elements: Vec<serde_json::Value> = tr
                        .nodes
                        .iter()
                        .filter_map(|n| {
                            build_element_entry(
                                n,
                                snapshot_id,
                                bounds_by_idx.get(&n.element_index?).copied(),
                            )
                        })
                        .collect();
                    let elements = cua_driver_core::element_query::project_elements_for_query(
                        elements,
                        query.as_deref(),
                        &tr.tree_markdown,
                    );
                    let mut elements = framed_elements_first(elements);
                    let mut display_frames = Vec::new();
                    if let (Some(map), Some((_, _, w, h, _, _))) = (&capture_map, shot_opt.as_ref())
                    {
                        let observations = if query.is_none() {
                            tr.observations.as_slice()
                        } else {
                            &[]
                        };
                        match map.project(
                            (*w, *h),
                            &mut elements,
                            observations,
                            tr.grounding
                                .as_ref()
                                .filter(|_| target_scoped && tr.trusted && tr.window_scoped),
                        ) {
                            Ok(rows) => display_frames = rows,
                            Err(reason) if tr.frame_suppressed.is_none() => {
                                structured["frame_suppressed"] = json!(true);
                                structured["frame_suppressed_reason"] = json!(reason);
                            }
                            Err(_) => {}
                        }
                    }
                    // A popup that has no AT-SPI frame of its own (LibreOffice
                    // VCL menus live under the menubar's `menu` node): return
                    // the open menu's items, the ones drawn inside the popup,
                    // instead of the whole application.
                    let elements = match (&popup_meta, tr.window_scoped) {
                        (Some(popup), false) => popup_menu_elements(
                            elements,
                            (popup.x, popup.y),
                            popup.width,
                            popup.height,
                        ),
                        _ => elements,
                    };
                    structured["total_element_count"] = json!(count);
                    structured["returned_element_count"] = json!(elements.len());
                    if let Some(annotated) =
                        annotate_markdown_with_frames(&tr.tree_markdown, &elements, &display_frames)
                    {
                        content[markdown_slot] =
                            cua_driver_core::protocol::Content::text(markdown_header + &annotated);
                        structured["tree_markdown"] = json!(annotated);
                        structured["tree_markdown_bounds"] =
                            json!("center_x,center_y wxh in window screenshot pixels");
                    }
                    structured["elements"] = json!(elements);
                    // Display-only rows of a window-scoped native walk. An
                    // application-wide tree would mix in other windows' text.
                    if target_scoped && tr.trusted {
                        cua_driver_core::element_query::publish_observations(
                            &mut structured,
                            std::mem::take(&mut tr.observations),
                            query.as_deref(),
                        );
                    }
                    // Surface 6: snapshot id mirror for debug correlation.
                    if let Some(snapshot_id) = snapshot_id {
                        structured["snapshot_id"] = json!(
                            cua_driver_core::element_token::format_snapshot_id(snapshot_id)
                        );
                    }
                    structured["_note"] = json!(
                        "Prefer `elements` — `tree_markdown` will continue to work \
                         but new fields will only be added to the structured side. \
                         Use `max_elements` / `max_depth` to bound the \
                         AT-SPI walk on apps with very large trees."
                    );
                    // Best-effort-background ladder parity with macOS/Windows: an
                    // AT-SPI walk that ran but found zero actionable elements is
                    // NOT a clean "this window has no controls" — far more often
                    // the bridge wasn't ready (toolkit-accessibility off, or the
                    // daemon isn't on the desktop session bus so the registry is
                    // empty), or it's a non-AX surface (canvas/WebGL). Mark it
                    // degraded so callers don't read `elements: []` as authoritative.
                    if let Some(reason) = source_reason {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(reason);
                    } else if count == 0 && tr.truncated {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] =
                            json!(cua_driver_core::walk_budget::truncation_note(
                                tr.truncation_reason.as_deref(),
                                timeout_ms,
                                tr.nodes_visited,
                                tr.nodes_pending,
                            ));
                    } else if count == 0 {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(
                            "atspi_tree_empty: the AT-SPI walk returned no actionable \
                             elements. Common causes: the a11y bridge is off (enable \
                             `gsettings set org.gnome.desktop.interface \
                             toolkit-accessibility true`), the daemon is not on the \
                             desktop session bus (DBUS_SESSION_BUS_ADDRESS unreachable — \
                             run `cua-driver doctor`), or the window is a non-AX surface \
                             (canvas/WebGL/custom-drawn). Do not treat element data as \
                             authoritative — verify via the screenshot, and re-snapshot \
                             after enabling a11y or if the app just launched."
                        );
                        // Point the agent at the next rung explicitly: an empty
                        // tree means element_index has nothing to bind to. The
                        // recommendation is session-dependent (X11 → px,
                        // Wayland → foreground) — see non_ax_escalation.
                        structured["escalation"] = non_ax_escalation();
                    }
                }

                // A screenshot-only read adds an image but no element rows: it
                // refreshes the current snapshot's pixel frame in place and
                // keeps its tokens valid. Only a window with no element
                // snapshot yet gets a new capture-only one.
                let mut refreshed = None;
                if let (false, false, Some(scale)) =
                    (observation_only, published_snapshot, screenshot_scale)
                {
                    refreshed = state.snapshots.refresh_screenshot_for_session(
                        pid as i32,
                        xid,
                        session_id.as_deref(),
                        scale,
                        None,
                    );
                    if refreshed.is_none() {
                        if let Some((_, replaced)) = state.snapshots.publish_capture_for_session(
                            pid as i32,
                            xid,
                            crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[]),
                            session_id.as_deref(),
                            screenshot_scale,
                        ) {
                            invalidated.extend(replaced);
                        }
                    }
                }
                if let Some(id) = refreshed {
                    let sid = cua_driver_core::element_token::format_snapshot_id(id);
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens \
                         ({sid}:N) stay valid."
                    )));
                    structured["snapshot_id"] = json!(sid);
                    structured["screenshot_refreshed_snapshot"] = json!(true);
                }
                if !invalidated.is_empty() {
                    let ids: Vec<String> = invalidated
                        .into_iter()
                        .map(cua_driver_core::element_token::format_snapshot_id)
                        .collect();
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "Invalidated snapshots {}: their element_tokens are stale.",
                        ids.join(", ")
                    )));
                    structured["invalidated_snapshot_ids"] = json!(ids);
                }

                if let Some((b64_opt, file_path, w, h, orig_w, capture_id)) = shot_opt {
                    // ax mode + screenshot_out_file writes the PNG to disk and
                    // returns b64=None — never embed the image bytes in that case.
                    // Keep a text content part when the image went to disk so the
                    // response is never empty on the capture-only path (which has
                    // no tree markdown either).
                    if let Some(b64) = b64_opt {
                        content.push(cua_driver_core::protocol::Content::image_png(b64));
                    } else if let Some(fp) = &file_path {
                        content.push(cua_driver_core::protocol::Content::text(format!(
                            "window_id={xid} pid={pid} size={w}x{h} screenshot written to {fp}"
                        )));
                    }
                    structured["screenshot_width"] = json!(w);
                    structured["screenshot_height"] = json!(h);
                    structured["screenshot_frame_valid"] = json!(true);
                    if let Some(ow) = orig_w {
                        structured["frame_scale"] = json!(f64::from(w) / f64::from(ow));
                        structured["screenshot_original_width"] = json!(ow);
                    }
                    // Surface 7: mirror the MCP image part's `mimeType` onto
                    // the structured payload so consumers don't have to sniff
                    // magic bytes off the base64 to know the format.
                    structured["screenshot_mime_type"] = json!("image/png");
                    if let Some(capture_id) = capture_id {
                        structured["capture_id"] = json!(capture_id);
                    }
                    if let Some(fp) = file_path {
                        structured["screenshot_file_path"] = json!(fp);
                    }
                }
                if let Some(error) = &screenshot_error {
                    structured["screenshot_frame_valid"] = json!(false);
                    structured["screenshot_error"] = window_capture_error(xid, error);
                }
                // Window identity metadata (additive): app + title + on-screen
                // rectangle for the requested window_id, useful on the
                // capture-only path where no AT-SPI tree names the surface.
                if popup_meta.is_some() {
                    structured["popup"] = json!(true);
                }
                if let Some(meta) = window_meta {
                    if !meta.app_name.is_empty() {
                        structured["app_name"] = json!(meta.app_name);
                    }
                    if !meta.title.is_empty() {
                        structured["window_title"] = json!(meta.title);
                    }
                    if geometry_status == "exact" {
                        structured["window_bounds"] = json!({
                            "x": meta.x, "y": meta.y, "width": meta.width, "height": meta.height
                        });
                    }
                } else if let Some(popup) = &popup_meta {
                    if !popup.title.is_empty() {
                        structured["window_title"] = json!(popup.title);
                    }
                    structured["window_bounds"] = json!({
                        "x": popup.x, "y": popup.y, "width": popup.width, "height": popup.height
                    });
                }
                // Transient dialogs and popups of this pid that are open over
                // the window, each with the call that targets it.
                if !overlays.dialogs.is_empty() {
                    structured["dialogs"] = json!(overlays.dialogs);
                }
                if !overlays.popups.is_empty() {
                    structured["popups"] = json!(overlays.popups);
                }

                if let Some(note) = overlays.follow_up(pid) {
                    structured["follow_up"] = json!(note);
                    content.push(cua_driver_core::protocol::Content::text(note));
                }
                cua_driver_core::element_frame::publish_window_coordinate_frame(&mut structured);
                if display_only {
                    cua_driver_core::window_state_view::mark_display_only(&mut structured);
                }

                // The capture-only path (include_accessibility_tree:false) leaves
                // `content` empty when the screenshot was also unavailable — most
                // often on Wayland, where per-window capture cannot prove surface
                // identity. Return a structured error rather than a "successful"
                // response with no content parts.
                if content.is_empty() {
                    let reason_note = match &screenshot_error {
                        Some(reason) => format!(" and no screenshot could be captured ({reason})"),
                        None => " and no screenshot was returned".to_string(),
                    };
                    return ToolResult::error(format!(
                        "No content produced for window_id {xid}: the accessibility tree was \
                         skipped (include_accessibility_tree:false){reason_note}."
                    ))
                    .with_structured(structured);
                }

                if !observation_only {
                    cua_driver_core::window_state_view::apply(
                        &view,
                        &cua_driver_core::window_state_view::ViewContext {
                            pid: i64::from(pid),
                            window_id: xid,
                            key: cua_driver_core::window_state_view::ViewKey {
                                query: query.clone(),
                                max_elements,
                                max_depth,
                            },
                            focus_probe: None,
                        },
                        &mut content,
                        &mut structured,
                    );
                }

                ToolResult {
                    content,
                    is_error: None,
                    structured_content: Some(structured),
                    action_record: None,
                }
            }
            Ok(Err(e)) => ToolResult::error(format!("Capture error: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

fn describe_tree_source(
    tr: &crate::atspi::AtspiTreeResult,
    target_scoped: bool,
    timeout_ms: u64,
    header: &mut String,
) -> Option<String> {
    // A withheld tree has no application-wide rows to warn about.
    if let Some(reason) = tr.withheld() {
        header.push_str(&format!("⚠️ {reason}\n"));
        return Some(reason.to_owned());
    }
    if tr.truncated {
        header.push_str(&cua_driver_core::walk_budget::truncation_note(
            tr.truncation_reason.as_deref(),
            timeout_ms,
            tr.nodes_visited,
            tr.nodes_pending,
        ));
        header.push('\n');
    } else if let Some(reason) = &tr.frame_suppressed {
        header.push_str(&format!("⚠️ element frames omitted: {reason}\n"));
    } else if !tr.bounds_complete {
        header.push_str(
            "⚠️ bounds phase ran out of time: some elements have no frame \
             (element_token clicks still work; pixel targeting may not). \
             Retry with a larger timeout_ms if you need frames.\n",
        );
    }

    if tr.nodes.is_empty() && !tr.trusted && tr.degraded_reason.is_some() {
        // Nothing was read, so there is no application-wide tree to warn about.
        return tr.degraded_reason.clone();
    }
    if !target_scoped {
        return Some("accessibility_window_identity_unproven: tree is application-scoped; exact-window element tokens and bounds are unavailable".into());
    }
    (!tr.trusted).then(|| {
        tr.degraded_reason.clone().unwrap_or_else(|| {
            "x11_property_fallback_partial: AT-SPI was unavailable and \
             Cua Driver only recovered window metadata. Treat it as \
             discovery evidence; it cannot prove checked state."
                .to_owned()
        })
    })
}

/// One-line, model-facing explanation of a partial tree and what to do about
/// it. Shared by the text header and the structured `degraded_reason`.
fn window_capture_error(xid: u64, error: &anyhow::Error) -> Value {
    if error.is::<crate::wayland::kwin_capture::WindowMinimized>() {
        return json!({
            "code": "window_minimized",
            "window_id": xid,
            "reason": error.to_string(),
            "suggestion": "Read the accessibility tree with include_screenshot:false or restore the window before taking a screenshot."
        });
    }
    json!({
        "code":crate::capture::refusal_code(error),
        "window_id": xid,
        "reason": error.to_string(),
        "suggestion": "Use the accessibility tree or refresh the window when it is fully visible on a single output."
    })
}

#[cfg(test)]
mod get_window_state_actions_tests {
    use super::*;
    use crate::atspi::AtspiNode;

    #[test]
    fn withheld_kwin_tree_preserves_reason_without_bounds_retry() {
        let tree = crate::atspi::AtspiTreeResult::kwin_unavailable(std::time::Duration::ZERO);
        let mut header = String::new();
        let reason = describe_tree_source(&tree, false, 500, &mut header).unwrap();
        assert!(tree.bounds_complete);
        assert!(reason.starts_with("atspi_window_unscoped:"));
        assert_eq!(Some(&reason), tree.degraded_reason.as_ref());
        assert_eq!(header, format!("⚠️ {reason}\n"));
        assert!(!header.contains("application-scoped"));
        assert!(!header.contains("bounds phase ran out of time"));
        assert!(!header.contains("Retry"));
    }

    #[test]
    fn an_unanswered_walk_keeps_its_reason_without_a_matched_window() {
        let mut tree = crate::atspi::AtspiTreeResult {
            degraded_reason: Some("atspi_app_unresponsive: retry".into()),
            truncated: true,
            truncation_reason: Some("app_unresponsive".into()),
            ..Default::default()
        };
        let reason = |tree: &_| describe_tree_source(tree, false, 500, &mut String::new());
        assert_eq!(reason(&tree).unwrap(), "atspi_app_unresponsive: retry");
        tree.nodes.push(node(Vec::new()));
        assert!(reason(&tree)
            .unwrap()
            .starts_with("accessibility_window_identity_unproven:"));
    }

    fn node(actions: Vec<String>) -> AtspiNode {
        AtspiNode {
            element_index: Some(1),
            role: "button".to_owned(),
            name: Some("ok".to_owned()),
            value: None,
            checked: None,
            enabled: Some(true),
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions,
            element_key: 1,
            identity: None,
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: None,
        }
    }

    #[test]
    fn element_entry_omits_actions_when_empty() {
        let n = node(Vec::new());
        let entry = build_element_entry(&n, None, None).unwrap();
        assert!(entry.get("actions").is_none());
    }

    #[test]
    fn element_entry_filters_blank_action_names() {
        let n = node(vec![
            "Press".to_owned(),
            "".to_owned(),
            "   ".to_owned(),
            "Open".to_owned(),
        ]);
        let entry = build_element_entry(&n, None, None).unwrap();
        assert_eq!(entry["actions"], json!(["Press", "Open"]));
    }
}

#[cfg(test)]
mod display_only_tests {
    use super::{GetWindowStateTool, ToolState};
    use cua_driver_core::tool::Tool;

    // T3 Code feature-detects the preview mode from this schema property.
    #[test]
    fn display_only_is_advertised() {
        let tool = GetWindowStateTool {
            state: ToolState::new(),
        };
        assert_eq!(
            tool.def().input_schema["properties"]["display_only"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = GetWindowStateTool {
            state: ToolState::new(),
        };
        for tree in [None, Some(true)] {
            let mut args = serde_json::json!({"pid": 42, "window_id": 7, "display_only": true});
            if let Some(tree) = tree {
                args["include_accessibility_tree"] = serde_json::json!(tree);
            }
            let result = tool.invoke(args).await;
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::to_value(cua_driver_core::protocol::ToolResult::error(
                    "display_only requires include_accessibility_tree:false"
                ))
                .unwrap()
            );
        }
    }
}
#[cfg(test)]
mod window_capture_dimension_tests {
    use super::{GetWindowStateTool, ToolState};
    use cua_driver_core::tool::Tool;

    #[test]
    fn schema_exposes_zero_as_native_resolution() {
        let tool = GetWindowStateTool {
            state: ToolState::new(),
        };
        assert_eq!(
            tool.def().input_schema["properties"]["max_image_dimension"]["minimum"],
            0
        );
    }
}
