// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::Platform;
use cua_driver_core::accessibility::Projection;
use cua_driver_core::os_backend::WindowImage;
use cua_driver_core::snapshot_store::{FrameUpdate, WindowGeometry};

use cua_driver_core::protocol::ToolResult;
use serde_json::json;

use super::impl_::is_chromium_browser_target;
#[cfg(test)]
use super::impl_::ToolState;

#[cfg(test)]
mod get_window_state_actions_tests {
    use super::*;
    use crate::uia::UiaNode;

    fn node(actions: Vec<String>) -> UiaNode {
        UiaNode {
            element_index: Some(1),
            control_type: "Button".to_owned(),
            name: Some("OK".to_owned()),
            value: None,
            automation_id: None,
            help_text: None,
            actions,
            enabled: Some(true),
            selected: None,
            is_password: None,
            element_ptr: 0,
            center_x: 0,
            center_y: 0,
            rect: None,
            msaa_role: None,
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
        }
    }

    #[test]
    fn display_only_rows_are_observations_without_action_handles() {
        let mut text = node(Vec::new());
        text.element_index = None;
        text.control_type = "Text".to_owned();
        text.name = Some("Display is 6".to_owned());
        text.parent_element_index = Some(1);
        let mut blank = node(Vec::new());
        blank.element_index = None;
        blank.name = None;
        let nodes = [node(vec!["invoke".to_owned()]), text, blank];
        assert!(nodes[1].row().element(None).is_none());
        let observations: Vec<_> = nodes.iter().filter_map(|n| n.row().observation()).collect();
        assert_eq!(observations.len(), 1);
        assert_eq!(
            serde_json::to_value(&observations[0]).unwrap(),
            json!({"role": "Text", "depth": 0, "label": "Display is 6", "parent_index": 1})
        );
    }

    #[test]
    fn rows_carry_their_uia_automation_id() {
        let mut field = node(vec!["set_value".to_owned()]);
        field.control_type = "Edit".to_owned();
        field.automation_id = Some("dtReturn".to_owned());
        let mut agent = node(Vec::new());
        agent.element_index = None;
        agent.control_type = "Text".to_owned();
        agent.name = Some("RP-20417".to_owned());
        agent.automation_id = Some("lblAgent".to_owned());
        let mut caption = agent.clone();
        caption.name = Some("Agent:".to_owned());
        caption.automation_id = Some(String::new());

        assert_eq!(
            field.row().element(Some(7)).unwrap()["automation_id"],
            json!("dtReturn")
        );
        assert!(node(Vec::new())
            .row()
            .element(None)
            .unwrap()
            .get("automation_id")
            .is_none());
        let observations: Vec<_> = [field, caption, agent]
            .iter()
            .filter_map(|n| n.row().observation())
            .collect();
        assert_eq!(
            observations[0].automation_id, None,
            "an empty AutomationId is absent"
        );
        assert_eq!(
            serde_json::to_value(&observations[1]).unwrap(),
            json!({"role": "Text", "depth": 0, "automation_id": "lblAgent", "label": "RP-20417"})
        );
    }

    #[test]
    fn is_password_false_is_kept_only_for_edit_controls() {
        use crate::uia::text_entry_is_password;
        assert_eq!(text_entry_is_password(Some(true), "Button"), Some(true));
        assert_eq!(text_entry_is_password(Some(true), "Edit"), Some(true));
        assert_eq!(text_entry_is_password(Some(false), "Edit"), Some(false));
        assert_eq!(text_entry_is_password(Some(false), "Slider"), None);
        assert_eq!(text_entry_is_password(Some(false), "Document"), None);
        assert_eq!(text_entry_is_password(Some(false), "Button"), None);
        assert_eq!(text_entry_is_password(None, "Edit"), None);
    }

    #[test]
    fn markdown_line_marks_password_fields_only() {
        use crate::uia::format_node_line;
        let mut n = node(vec!["set_value".to_owned()]);
        n.control_type = "Edit".to_owned();
        n.name = Some("Password".to_owned());
        n.is_password = Some(true);
        assert_eq!(
            format_node_line(&n),
            "- [1] Edit \"Password\" [password actions=[set_value]]"
        );
        n.is_password = Some(false);
        assert_eq!(
            format_node_line(&n),
            "- [1] Edit \"Password\" [actions=[set_value]]"
        );

        n.element_index = None;
        n.is_password = Some(true);
        assert_eq!(format_node_line(&n), "- Edit \"Password\" [password]");
        n.is_password = Some(false);
        assert_eq!(format_node_line(&n), "- Edit \"Password\"");
    }

    #[test]
    fn password_field_value_is_never_echoed() {
        use crate::uia::redact_password_value;
        let secret = Some("hunter2".to_owned());
        assert_eq!(redact_password_value(secret.clone(), Some(true)), None);
        assert_eq!(redact_password_value(secret.clone(), Some(false)), secret);
        assert_eq!(redact_password_value(secret.clone(), None), secret);
    }

    #[test]
    fn uipi_degradation_does_not_recommend_pixel_clicks() {
        let mut structured = json!({});
        let refusal = "uia_uipi_blocked: window 0x10 (pid 42) runs at High integrity";
        apply_uipi_degradation(&mut structured, refusal);
        assert_eq!(structured["degraded"], true);
        assert_eq!(structured["degraded_reason"], refusal);
        assert_eq!(structured["escalation"]["recommended"], "elevate");
        assert_ne!(structured["escalation"]["recommended"], "px");
        let reason = structured["escalation"]["reason"].as_str().unwrap();
        assert!(reason.contains("screenshot"), "{reason}");
        assert!(reason.contains("elevated"), "{reason}");
        assert!(reason.contains("non-elevated"), "{reason}");
        assert!(!reason.contains("act by pixel"), "{reason}");
    }

    #[test]
    fn an_unknown_integrity_level_recommends_a_pixel_action() {
        let mut structured = json!({});
        let refusal = "uia_integrity_unknown: window 0x10 (pid 42) denied access";
        apply_uipi_degradation(&mut structured, refusal);
        assert_eq!(structured["degraded"], true);
        assert_eq!(structured["degraded_reason"], refusal);
        assert_eq!(structured["escalation"]["recommended"], "px");
    }
}

/// The UIA walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: crate::uia::DEFAULT_MAX_TOTAL_ELEMENTS,
        max_depth: Some(crate::uia::DEFAULT_MAX_DEPTH),
    };

/// Slack past `timeout_ms` before the walk task is abandoned.
const UIA_WALK_BACKSTOP_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
/// Deadline for the window capture, separate from the walk budget.
const UIA_SCREENSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// A cold DLL load can block the creation of another Windows thread. Count
/// that wait against the read, and never start a provider on an expired job.
/// Dropping the set on timeout or cancellation aborts queued work. A native
/// call already in progress cannot be interrupted.
async fn bounded_read<T: Send + 'static>(
    limit: std::time::Duration,
    read: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>, tokio::task::JoinError> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut job = tokio::task::JoinSet::new();
    job.spawn_blocking(move || (tokio::time::Instant::now() < deadline).then(read));
    match tokio::time::timeout_at(deadline, job.join_next()).await {
        Ok(Some(result)) => result,
        _ => Ok(None),
    }
}

/// Both reads are scoped to the same validated window. Start their independent
/// deadlines together so a blocked accessibility provider doesn't also delay
/// the first capture attempt. Keep file output ordered after a successful walk.
async fn read_window<T, I>(
    walk: impl std::future::Future<Output = Result<T, ToolResult>>,
    capture: impl std::future::Future<Output = I>,
    writes_file: bool,
) -> Result<(T, I), ToolResult> {
    if writes_file {
        return Ok((walk.await?, capture.await));
    }
    let (tree, image) = tokio::join!(biased; walk, capture);
    Ok((tree?, image))
}

/// Mark a `get_window_state` response degraded when its UIA walk was refused.
/// For a confirmed higher-integrity target, UIPI blocks pixel clicks too
/// (`PostMessage` / `SendInput`), so direct callers to observe the screenshot
/// and run Cua Driver elevated (or use a non-elevated instance). When the level
/// is unknown, input may work, so the next step is a pixel action.
fn apply_uipi_degradation(structured: &mut serde_json::Value, refusal: &str) {
    structured["degraded"] = json!(true);
    structured["degraded_reason"] = json!(refusal);
    if !refusal.starts_with(crate::input::UIA_UIPI_BLOCKED) {
        structured["escalation"] = json!({
            "recommended": "px",
            "reason": "the target's integrity level is unknown, so its UI Automation tree was \
                       not read. Act by pixel (x,y) off the screenshot in this response and \
                       check the effect in a new one."
        });
        return;
    }
    structured["escalation"] = json!({
        "recommended": "elevate",
        "reason": "observation-only: UIPI blocks UI Automation and input \
                   (including pixel clicks, PostMessage, and SendInput) against \
                   this window at Cua Driver's current integrity level. Observe \
                   the returned screenshot, run Cua Driver elevated to interact \
                   with it, or interact with a non-elevated instance of the app."
    });
}

impl super::backend::Native {
    pub(super) async fn observe_window(
        &self,
        request: cua_driver_core::os_backend::WindowRead,
    ) -> ToolResult {
        let cua_driver_core::os_backend::WindowRead {
            call,
            pid,
            window_id,
            timeout_ms,
            screenshot_out_file,
            should_capture,
            max_image_dimension,
            defaults: walk_defaults,
            view,
            ..
        } = request;
        let session_id = call.session().map(str::to_owned);
        let max_elements = view.key.max_elements;
        let observation_only = view.observation_only;
        let want_tree = view.options.tree_read;
        let hwnd = window_id.expect("Windows window id checked at ingress");
        let max_depth = view.key.max_depth.unwrap_or(crate::uia::DEFAULT_MAX_DEPTH);
        let max_dim = max_image_dimension
            .unwrap_or_else(|| self.state.config.read().unwrap().max_image_dimension);
        let timeout_ms = walk_defaults.resolve_timeout(timeout_ms, None);
        // Validate window belongs to pid — Swift's hard error. The exact HWND is
        // probed through Win32 first; the desktop-wide UIA union (2 s deadline)
        // is consulted only on a miss (#4416).
        use crate::win32::PidWindowLookup;
        let (lookup, app_name) = tokio::task::spawn_blocking(move || {
            let lookup = crate::win32::lookup_window_for_pid(pid, hwnd);
            let name = match &lookup {
                PidWindowLookup::Found(_) => {
                    crate::win32::apps::process_name_and_path(pid).map(|(name, _)| name)
                }
                _ => None,
            };
            (lookup, name)
        })
        .await
        .unwrap_or((PidWindowLookup::Missing, None));
        let window = match lookup {
            PidWindowLookup::Found(window) => window,
            PidWindowLookup::OtherPid(owner) => {
                return ToolResult::error(format!(
                    "window_id {hwnd} belongs to pid {owner}, not pid {pid}. Call \
                     `list_windows({{\"pid\": {pid}}})` to get this pid's own windows."
                ));
            }
            PidWindowLookup::Missing => {
                return ToolResult::error(format!(
                    "No window with window_id {hwnd} exists. Call `list_windows({{\"pid\": \
                     {pid}}})` for candidates."
                ));
            }
        };
        // Window identity metadata (additive): title + on-screen rectangle from
        // the lookup we already did, plus the owning process's executable
        // name. Names the surface on the capture-only path, where no UIA tree
        // identifies it.
        let win_geom = Some((
            window.title.clone(),
            window.x,
            window.y,
            window.width,
            window.height,
        ));
        let geometry = crate::win32::window_display_scale(hwnd).map(|scale| {
            WindowGeometry::new((f64::from(window.width), f64::from(window.height)), scale)
        });
        let state = self.state.clone();
        let q = view.key.query.clone();
        let out_file = screenshot_out_file.clone();
        // The tree walk runs under `timeout_ms`, checked before each element. A
        // single UIA call cannot be interrupted (Chrome's provider can block
        // indefinitely on property reads), so when the walk task itself outlives
        // the budget
        // the response carries an empty tree flagged `truncated` instead of an
        // error, and the screenshot below still comes back.
        // A window above the Driver's integrity level, or whose level is denied
        // to it, is never walked: UIPI blocks its tree, and the walk has crashed uiautomationcore.dll
        // inside the Driver (#3656). The screenshot below still comes back.
        let uipi_refusal = if want_tree {
            crate::input::uia_walk_blocked_by_uipi(hwnd)
        } else {
            None
        };
        let walk_refusal = uipi_refusal.clone();
        let walk = async move {
            if !want_tree {
                return Ok(None);
            }
            if let Some(refusal) = walk_refusal {
                let tree = crate::uia::UiaTreeResult {
                    tree_markdown: refusal,
                    nodes: Vec::new(),
                    elements_complete: false,
                };
                let payload = crate::uia::snapshot::UiaSnapshot::from_nodes(
                    &mut [],
                    crate::uia::snapshot::SnapshotKind::Uia,
                );
                let walk = cua_driver_core::walk_budget::WalkBudget::new(timeout_ms, max_elements)
                    .outcome();
                return Ok(Some((tree, payload, walk, false)));
            }
            let started = std::time::Instant::now();
            let limit = std::time::Duration::from_millis(timeout_ms) + UIA_WALK_BACKSTOP_GRACE;
            let tree_task = bounded_read(limit, move || {
                let mut budget =
                    cua_driver_core::walk_budget::WalkBudget::new(timeout_ms, max_elements);
                let iconic_before = crate::input::window_is_iconic(hwnd);
                let chromium_occluded = crate::input::delivery::chromium_window_is_occluded(hwnd);
                let mut tree =
                    crate::uia::walk_window_state(pid, hwnd, q.as_deref(), max_depth, &mut budget);
                let kind = if tree.nodes.iter().any(|node| node.msaa_role.is_some()) {
                    crate::uia::snapshot::SnapshotKind::Msaa
                } else {
                    crate::uia::snapshot::SnapshotKind::Uia
                };
                let payload = crate::uia::snapshot::UiaSnapshot::from_nodes(&mut tree.nodes, kind)
                    .with_read_while_minimized(
                        iconic_before || crate::input::window_is_iconic(hwnd),
                    );
                (tree, payload, budget.outcome(), chromium_occluded)
            });
            match tree_task.await {
                Ok(Some(tree)) => Ok(Some(tree)),
                Err(e) => Err(ToolResult::error(format!("UIA walk task panicked: {e}"))),
                Ok(None) => {
                    let class = crate::input::delivery::read_class_name(hwnd);
                    let walk = cua_driver_core::walk_budget::WalkOutcome::timed_out(
                        timeout_ms,
                        started.elapsed(),
                    );
                    let tree = crate::uia::UiaTreeResult {
                        // A read can have neither an actionable screenshot nor a
                        // foreground grant. Leave delivery advice to the caller.
                        tree_markdown: format!(
                            "(The UIA provider for hwnd 0x{hwnd:x}, class '{class}', did not \
                             answer. Refresh the window state for controls.)"
                        ),
                        nodes: Vec::new(),
                        elements_complete: false,
                    };
                    let payload = crate::uia::snapshot::UiaSnapshot::from_nodes(
                        &mut [],
                        crate::uia::snapshot::SnapshotKind::Uia,
                    );
                    Ok(Some((tree, payload, walk, false)))
                }
            }
        };
        let read_pixels = move || -> anyhow::Result<_> {
            // Capture screenshot AND any error message so the response can
            // surface *why* there's no image (the iconic-window guard from
            // #1973 / PR #1974 is the load-bearing case: minimized windows
            // legitimately can't be captured, and the caller needs to know
            // to call `bring_to_front` instead of retrying).
            // The previous `Err(_) => None` silently dropped the error and
            // upstream agents saw an empty response with no signal.
            let mut frame = None;
            let (screenshot, screenshot_err, composited) = if should_capture {
                match crate::capture::screenshot_window_image_with_source(hwnd) {
                    Ok((raw, source, geometry)) => {
                        let (native_w, native_h) = raw.dimensions()?;
                        // Preserve the exact source crop. DWM can inset both
                        // edges, and another HWND read can race a resize.
                        frame = geometry.filter(|g| {
                            u32::try_from(g.width) == Ok(native_w)
                                && u32::try_from(g.height) == Ok(native_h)
                        });
                        // Resize and encode once from the raw pixels instead of
                        // encoding a full-size PNG, decoding it, and re-encoding.
                        let (png, w, h) = raw.encode(
                            max_dim,
                            cua_driver_core::image_utils::ScreenshotEncoding::Png,
                        )?;
                        let image = WindowImage::encode(
                            &png,
                            (w, h),
                            (native_w, native_h),
                            cua_driver_core::image_utils::ScreenshotEncoding::Png,
                            out_file,
                        )?;
                        (Some((image, png)), None, source.composited())
                    }
                    Err(e) => (None, Some(format!("{e}")), false),
                }
            } else {
                (None, None, false)
            };
            Ok((screenshot, screenshot_err, composited, frame))
        };
        let capture = async move {
            match bounded_read(UIA_SCREENSHOT_TIMEOUT, read_pixels).await {
                Ok(Some(result)) => result
                    .map(|(shot, err, composited, frame)| (shot, err, false, composited, frame)),
                Err(e) => Err(anyhow::anyhow!("task panic: {e}")),
                Ok(None) => Ok((
                    None,
                    Some(format!(
                        "window capture did not finish within {}s",
                        UIA_SCREENSHOT_TIMEOUT.as_secs()
                    )),
                    true,
                    false,
                    None,
                )),
            }
        };
        let (tree_result, result) =
            match read_window(walk, capture, screenshot_out_file.is_some()).await {
                Ok(pair) => pair,
                Err(error) => return error,
            };

        match result {
            Ok((screenshot_opt, screenshot_err, screenshot_timed_out, composited, frame)) => {
                let mut content = Vec::new();
                let mut structured = json!({ "window_id": hwnd, "pid": pid });
                let frame_input = FrameUpdate::of_read(
                    screenshot_opt
                        .as_ref()
                        .map(|(image, _)| image.capture_scale()),
                    screenshot_err
                        .as_ref()
                        .map(|_| ("px_capture_unavailable", screenshot_timed_out)),
                    geometry,
                );
                let (walked, payload) = tree_result
                    .map(|(tr, payload, walk, occluded)| ((tr, walk, occluded), payload))
                    .unzip();
                let update = view.snapshot(
                    &state.snapshots,
                    (pid as i32, hwnd),
                    session_id.as_deref(),
                    payload,
                    frame_input,
                );
                if let Some((tr, walk, chromium_occluded)) = walked {
                    let is_msaa = tr.nodes.iter().any(|node| node.msaa_role.is_some());
                    let mut tree = Projection::new(
                        tr.nodes.iter().map(crate::uia::UiaNode::row),
                        update.id,
                        view.key.query.as_deref(),
                        &tr.tree_markdown,
                    );
                    let count = tree.total;
                    let mut header = format!("window_id={hwnd} pid={pid} elements={count}\n");
                    if let Some(note) = walk.note() {
                        header.push_str(&note);
                        header.push('\n');
                    }
                    if chromium_occluded {
                        header.push_str(
                            "Note: this Chromium window is occluded, so its UIA tree may be stale; \
                             uncover it before re-snapshotting for fresh values or sending UIA writes.\n",
                        );
                    }
                    header.push('\n');
                    content.push(cua_driver_core::protocol::Content::text(
                        header + &tr.tree_markdown,
                    ));
                    walk.apply(&mut structured);
                    if let (Some((image, _)), Some(crop)) = (screenshot_opt.as_ref(), frame) {
                        tree.elements = cua_driver_core::element_frame::with_screenshot_frames(
                            tree.elements,
                            (f64::from(crop.left), f64::from(crop.top)),
                            image.delivered_scale(),
                        );
                    }
                    tree.publish(
                        &mut structured,
                        Platform::Windows,
                        tr.tree_markdown,
                        tr.elements_complete && !observation_only,
                    );
                    // Best-effort-background ladder: a UIA walk that ran but found
                    // zero actionable elements is NOT a clean snapshot — the window
                    // may be a non-UIA surface (canvas/WebGL/custom-drawn) or its
                    // tree wasn't ready (Chromium/Electron need an enable + settle).
                    // Mark it degraded so callers don't read `elements: []` as "this
                    // window has no controls", and point at the next rung. An empty
                    // UIA tree means element_index has nothing to bind to, so the
                    // deliberate move is an element px action — read the screenshot
                    // already in this response and click by pixel (x,y).
                    if let Some(refusal) = uipi_refusal.as_deref() {
                        apply_uipi_degradation(&mut structured, refusal);
                    } else if is_msaa {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(
                            "msaa_fallback_partial: the UIA provider was unavailable and \
                             Cua Driver used a partial MSAA tree. Treat it as discovery \
                             evidence only; it cannot prove checked state."
                        );
                    } else if let (0, Some(note)) = (count, walk.note()) {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(note);
                    } else if chromium_occluded {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(
                            "chromium_occluded_possibly_stale: this Chromium/Electron window is \
                             occluded (covered, minimized, hidden, or off-monitor), so Chromium \
                             may serve a stale UIA tree. Uncover the window before re-snapshotting \
                             for fresh values or sending UIA writes."
                        );
                    } else if count == 0 {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(
                            "ax_tree_empty: the UIA walk returned no actionable elements. \
                             The window may be a non-UIA surface (canvas/WebGL/custom-drawn) \
                             or its accessibility tree was not ready (Chromium/Electron \
                             require a UIA-enable + settle). Do not treat element data as \
                             authoritative — re-snapshot if the app just launched, otherwise \
                             switch to the visual path."
                        );
                        structured["escalation"] = json!({
                            "recommended": "px",
                            "reason": "non-AX surface — act by pixel (x,y) off the \
                                       screenshot in this response (an element px action)."
                        });
                    }
                }

                update.append(&mut content, &mut structured);
                if let Some((mut image, png)) = screenshot_opt {
                    let (w, h) = image.size;
                    let (native_w, native_h) = image.original;
                    let capture_id = if !observation_only {
                        if let Some(bridge) = &state.capture_bridge {
                            let geometry = match crate::capture_admission::CaptureGeometry::new(
                                w, h, native_w, native_h,
                            ) {
                                Ok(geometry) => geometry,
                                Err(error) => {
                                    return ToolResult::error(format!(
                                        "Window capture geometry is invalid: {error}"
                                    ))
                                }
                            };
                            match bridge.publish(
                                &call,
                                png,
                                crate::capture_admission::WindowsCaptureTarget::Window {
                                    pid,
                                    window_id: hwnd,
                                },
                                geometry,
                            ) {
                                Ok(capture_id) => capture_id,
                                Err(error) => {
                                    return ToolResult::error(format!(
                                        "Window capture publication failed: {error}"
                                    ))
                                }
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    image.append(&mut content, pid, hwnd);
                    image.publish(&mut structured, &view, frame.is_some(), capture_id);
                } else if let Some(err) = screenshot_err {
                    // Capture failed (most commonly because the target is
                    // minimized — see #1973). Surface the reason in BOTH the
                    // human-readable content stream (so the model sees it
                    // alongside the UIA tree it does get) AND structuredContent
                    // (so MCP clients with structured-only parsing can detect
                    // and act on it). Without this the caller saw an empty
                    // response with no clue why and burned turns retrying.
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "screenshot unavailable: {err}"
                    )));
                    structured["screenshot_error"] = json!(err);
                }

                // Window identity metadata (additive): title + on-screen
                // rectangle + owning process name for the requested window_id,
                // useful on the capture-only path where no UIA tree names it.
                if let Some((title, x, y, w, h)) = &win_geom {
                    if !title.is_empty() {
                        structured["window_title"] = json!(title);
                    }
                    let (x, y, w, h) = frame.map_or((*x, *y, *w, *h), |crop| {
                        (crop.left, crop.top, crop.width, crop.height)
                    });
                    structured["window_bounds"] =
                        json!({ "x": x, "y": y, "width": w, "height": h });
                }
                if let Some(name) = app_name.as_deref().filter(|n| !n.is_empty()) {
                    structured["app_name"] = json!(name);
                }
                // Dialogs this window owns are their own window_ids, but their
                // elements are in this window's tree: name them so a caller
                // can use either id with this snapshot's element_tokens.
                let owned: Vec<_> = crate::win32::owned_windows(hwnd)
                    .into_iter()
                    .map(|(window_id, title)| json!({ "window_id": window_id, "title": title }))
                    .collect();
                if !owned.is_empty() {
                    // A modeless popup can own the same Z-order relationship
                    // as a modal. Only the latter disables the owner. Include
                    // this even on display-only reads used to verify pixels.
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
                    structured["window_enabled"] =
                        json!(unsafe { IsWindowEnabled(HWND(hwnd as *mut _)) }.as_bool());
                    structured["owned_windows"] = json!(owned);
                }

                if composited {
                    structured["screenshot_composited"] = json!(true);
                }

                cua_driver_core::window_inspection::mark_browser_chrome_capture_coverage(
                    &mut structured,
                    app_name.as_deref().is_some_and(is_chromium_browser_target).then_some(
                        cua_driver_core::window_inspection::BrowserChromeCaptureCoverage::NotObservable,
                    ),
                );

                let missing=content.is_empty().then(||format!("No content produced for window_id {hwnd}: the accessibility tree was skipped (include_accessibility_tree:false) and no screenshot was returned."));
                view.finish(i64::from(pid), hwnd, content, structured, None, missing)
            }
            Err(e) => ToolResult::error(format!("Error: {e}")),
        }
    }
}

#[cfg(test)]
mod display_only_tests {
    use super::ToolState;
    use cua_driver_core::tool::Tool;

    #[test]
    fn expired_or_cancelled_reads_do_not_start_queued_native_work() {
        use std::sync::mpsc;
        use std::time::Duration;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (ran, calls) = mpsc::channel();
        runtime.block_on(async move {
            let (release, wait) = mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            let occupied = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = wait.recv();
            });
            ready.await.unwrap();
            let late = ran.clone();
            let expired = super::bounded_read(Duration::ZERO, move || late.send(1).unwrap());
            assert_eq!(expired.await.unwrap(), None);
            let cancelled = ran.clone();
            let limit = Duration::from_secs(5);
            tokio::select! {
                biased;
                _ = super::bounded_read(limit, move || cancelled.send(2).unwrap()) => {
                    panic!("only worker is still occupied")
                }
                _ = std::future::ready(()) => {}
            }
            release.send(()).unwrap();
            occupied.await.unwrap();
            let fresh = super::bounded_read(limit, move || ran.send(3).unwrap());
            assert_eq!(fresh.await.unwrap(), Some(()));
        });
        drop(runtime);
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), [3]);
    }

    #[tokio::test]
    async fn capture_can_finish_while_uia_is_blocked_but_file_output_waits() {
        let (sent, received) = tokio::sync::oneshot::channel();
        let walk = async {
            received.await.unwrap();
            Ok("tree")
        };
        let capture = async {
            sent.send(()).unwrap();
            "pixels"
        };
        let pair = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::read_window(walk, capture, false),
        )
        .await
        .expect("the screenshot cannot wait for the provider")
        .unwrap();
        assert_eq!(pair, ("tree", "pixels"));

        let failed = async { Err::<(), _>(super::ToolResult::error("walk failed")) };
        let write = async { panic!("must not write on a failed walk") };
        let error = super::read_window(failed, write, true).await.unwrap_err();
        assert!(matches!(
            error.content.as_slice(),
            [cua_driver_core::protocol::Content::Text { text, .. }] if text == "walk failed"
        ));
    }

    // T3 Code feature-detects the preview mode from this schema property.
    #[test]
    fn display_only_is_advertised() {
        let tool = ToolState::new(None).tool(cua_driver_core::os_backend::Operation::Window);
        assert_eq!(
            tool.def().input_schema["properties"]["display_only"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = ToolState::new(None).tool(cua_driver_core::os_backend::Operation::Window);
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
