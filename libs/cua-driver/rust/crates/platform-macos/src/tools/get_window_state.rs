// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::Platform;
use cua_driver_core::accessibility::Projection;
use cua_driver_core::os_backend::WindowImage;
use cua_driver_core::snapshot_store::SnapshotFrameInput;

#[cfg(test)]
use cua_driver_core::tool::Tool;
use cua_driver_core::{protocol::Content, protocol::ToolResult};

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use super::ToolState;

/// Slack past `timeout_ms` before the walk task is abandoned: one in-flight AX
/// call may still be waiting on its messaging timeout.
const AX_WALK_BACKSTOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Log a single timing line whenever `get_window_state` exceeds this duration
/// or any capture backend attempt did not succeed.
const SLOW_WINDOW_STATE_LOG_MS: u64 = 3_000;

/// Small outer grace past the unified capture deadline when awaiting the
/// prefetched capture task, covering subprocess poll jitter and scheduler lag.
const PREFETCH_WAIT_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: crate::ax::tree::DEFAULT_MAX_ELEMENTS,
        max_depth: Some(crate::ax::tree::DEFAULT_MAX_DEPTH),
    };

struct WindowCapture {
    image: WindowImage,
    bytes: Vec<u8>,
    bounds: crate::windows::WindowBounds,
    scale: f64,
    guard_read: Option<cua_driver_core::fast_path::store::ReadImage>,
}

type CaptureTaskOutput = (
    Result<WindowCapture, super::px_frame::PxFrameError>,
    CaptureTrace,
    u64,
);

fn unwrap_capture_task(
    window_id: u32,
    res: Result<CaptureTaskOutput, tokio::task::JoinError>,
) -> CaptureTaskOutput {
    res.unwrap_or_else(|e| {
        (
            Err(super::px_frame::PxFrameError::CaptureUnavailable {
                window_id,
                reason: format!("screenshot task failed: {e}"),
            }),
            CaptureTrace::default(),
            0,
        )
    })
}

fn screenshot_error_code(error: &super::px_frame::PxFrameError) -> &'static str {
    match error {
        super::px_frame::PxFrameError::WindowNotFound { .. } => "px_window_not_found",
        super::px_frame::PxFrameError::CaptureUnavailable { .. } => "px_capture_unavailable",
        super::px_frame::PxFrameError::FrameMismatch { .. } => "px_frame_mismatch",
    }
}

fn screenshot_unavailable_note(
    error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
) -> String {
    let code = error.map_or("px_capture_unavailable", screenshot_error_code);
    format!(
        "Screenshot unavailable ({code}, capture_timed_out={capture_timed_out}); \
         accessibility tree is valid, pixel actions require a fresh screenshot."
    )
}

fn append_screenshot_unavailable_note(
    content: &mut Vec<Content>,
    should_capture: bool,
    screenshot_present: bool,
    screenshot_frame_error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
) {
    if should_capture && !screenshot_present {
        content.push(Content::text(screenshot_unavailable_note(
            screenshot_frame_error,
            capture_timed_out,
        )));
    }
}

fn snapshot_frame_input(
    screenshot_resize_scale: Option<f64>,
    window_size: Option<(f64, f64)>,
    screenshot_frame_error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
) -> SnapshotFrameInput {
    if let Some(scale) = screenshot_resize_scale {
        SnapshotFrameInput::Captured { scale, window_size }
    } else if let Some(error) = screenshot_frame_error {
        SnapshotFrameInput::Failed {
            code: screenshot_error_code(error).to_owned(),
            timed_out: capture_timed_out
                && matches!(
                    error,
                    super::px_frame::PxFrameError::CaptureUnavailable { .. }
                ),
        }
    } else {
        SnapshotFrameInput::Omitted { window_size }
    }
}

fn record_screenshot_only_failure(
    view: &cua_driver_core::os_backend::WindowView,
    snapshots: &crate::ax::snapshot::Snapshots,
    target: (i32, u32),
    session_id: Option<&str>,
    error: &super::px_frame::PxFrameError,
    capture_timed_out: bool,
) -> cua_driver_core::snapshot_store::SnapshotUpdate {
    view.snapshot(
        snapshots,
        (target.0, u64::from(target.1)),
        session_id,
        None,
        snapshot_frame_input(None, None, Some(error), capture_timed_out),
    )
}

fn apply_screenshot_frame_error(
    structured: &mut serde_json::Value,
    error: &super::px_frame::PxFrameError,
) {
    structured["screenshot_frame_valid"] = serde_json::json!(false);
    structured["screenshot_error"] = super::px_frame::error_structured(error);
}

/// Start `capture` on a blocking thread now, so it overlaps the AX walk of a
/// read that wants both. `None` when nothing would overlap: no screenshot is
/// wanted, or no tree is walked (the caller then captures in its own turn).
fn prefetch_capture<T: Send + 'static>(
    should_capture: bool,
    want_tree: bool,
    capture: impl FnOnce() -> T + Send + 'static,
) -> Option<tokio::task::JoinHandle<T>> {
    (should_capture && want_tree).then(|| tokio::task::spawn_blocking(capture))
}

#[derive(Debug, Clone, Default)]
struct CaptureTrace {
    backend: Option<crate::capture::CaptureBackend>,
    timed_out: bool,
    elapsed_ms: u64,
    attempts: Vec<crate::capture::CaptureAttempt>,
}

impl CaptureTrace {
    fn from_outcome(outcome: &crate::capture::WindowCaptureOutcome) -> Self {
        Self {
            backend: outcome.backend,
            timed_out: outcome.timed_out,
            elapsed_ms: outcome.elapsed_ms,
            attempts: outcome.attempts.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct WindowStateTimings {
    preflight: u64,
    ax_launch_wait: u64,
    ax_walk: u64,
    capture_total: u64,
    capture_attempts: Vec<crate::capture::CaptureAttempt>,
    encode: u64,
    total: u64,
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn publish_capture_timings(
    structured: &mut serde_json::Value,
    timings: &WindowStateTimings,
    capture_backend: Option<crate::capture::CaptureBackend>,
    capture_attempted: bool,
    capture_timed_out: bool,
) {
    structured["timings_ms"] = serde_json::json!(timings);
    if let Some(backend) = capture_backend {
        structured["capture_backend"] = serde_json::json!(backend);
    }
    if capture_attempted {
        structured["capture_timed_out"] = serde_json::json!(capture_timed_out);
    }
}

fn should_log_window_state_timings(timings: &WindowStateTimings) -> bool {
    timings.total > SLOW_WINDOW_STATE_LOG_MS
        || timings
            .capture_attempts
            .iter()
            .any(|attempt| attempt.outcome != crate::capture::CaptureAttemptOutcome::Ok)
}

fn format_attempts_summary(attempts: &[crate::capture::CaptureAttempt]) -> String {
    attempts
        .iter()
        .map(|attempt| {
            let retake = if attempt.retake { "(retake)" } else { "" };
            format!(
                "{:?}{retake}:{:?}:{}ms",
                attempt.backend, attempt.outcome, attempt.ms
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

type VerifiedFrame = (crate::capture::CapturedImage, u32, u32, f64);
type VerifiedCaptureResult = (
    Result<VerifiedFrame, super::px_frame::PxFrameError>,
    CaptureTrace,
);

/// Validate a prefetched capture against `bounds` and retake at most once,
/// strictly when the image dimensions mismatch `bounds` and `deadline` still
/// has remaining budget. A failed or timed-out prefetch is final for this call.
fn verified_capture(
    window_id: u32,
    prefetched: Option<crate::capture::WindowCaptureOutcome>,
    bounds: &crate::windows::WindowBounds,
    deadline: std::time::Instant,
    capture: impl FnOnce(std::time::Instant) -> crate::capture::WindowCaptureOutcome,
) -> VerifiedCaptureResult {
    use super::px_frame::{validate_capture_frame, PxFrameError};
    let validate = |raw: anyhow::Result<crate::capture::CapturedImage>| {
        let (raw, w, h) = (|| -> anyhow::Result<_> {
            let raw = raw?;
            let (w, h) = raw.dimensions()?;
            Ok((raw, w, h))
        })()
        .map_err(|e| PxFrameError::CaptureUnavailable {
            window_id,
            reason: e.to_string(),
        })?;
        let scale = validate_capture_frame(window_id, bounds, w, h)?;
        Ok((raw, w, h, scale))
    };
    if let Some(first) = prefetched {
        let mut trace = CaptureTrace {
            backend: first.backend,
            timed_out: first.timed_out,
            elapsed_ms: first.elapsed_ms,
            attempts: first.attempts,
        };
        return match validate(first.result) {
            Ok(frame) => (Ok(frame), trace),
            Err(
                e @ (PxFrameError::WindowNotFound { .. } | PxFrameError::CaptureUnavailable { .. }),
            ) => {
                trace.backend = None;
                (Err(e), trace)
            }
            Err(PxFrameError::FrameMismatch {
                bounds_width,
                bounds_height,
                capture_width,
                capture_height,
                ..
            }) => {
                if crate::capture::remaining_budget(deadline).is_none() {
                    trace.backend = None;
                    trace.timed_out = true;
                    return (
                        Err(PxFrameError::CaptureUnavailable {
                            window_id,
                            reason: format!(
                                "capture deadline expired before retaking mismatched frame \
                                 ({capture_width}x{capture_height} vs \
                                 {bounds_width:.0}x{bounds_height:.0} pt)"
                            ),
                        }),
                        trace,
                    );
                }
                let retake = capture(deadline);
                trace.elapsed_ms = trace.elapsed_ms.saturating_add(retake.elapsed_ms);
                trace.timed_out = retake.timed_out;
                trace
                    .attempts
                    .extend(retake.attempts.into_iter().map(|mut attempt| {
                        attempt.retake = true;
                        attempt
                    }));
                match validate(retake.result) {
                    Ok(frame) => {
                        trace.backend = retake.backend;
                        (Ok(frame), trace)
                    }
                    Err(err) => {
                        trace.backend = None;
                        (Err(err), trace)
                    }
                }
            }
        };
    }
    let first = capture(deadline);
    let mut trace = CaptureTrace {
        backend: first.backend,
        timed_out: first.timed_out,
        elapsed_ms: first.elapsed_ms,
        attempts: first.attempts,
    };
    match validate(first.result) {
        Ok(frame) => (Ok(frame), trace),
        Err(err) => {
            trace.backend = None;
            (Err(err), trace)
        }
    }
}

/// Chromium stops painting and stops updating its accessibility tree while its
/// window is not visible, which includes sitting on another Space (CUA-1351,
/// cdb-v2-40: a click delivered off-Space only showed once the Space was shown).
/// Other apps that draw with their own renderer stop painting too; their
/// accessibility tree is the better signal but can lag as well (an Electron
/// app throttles it like Chromium). AppKit windows keep drawing, so they get
/// no note.
fn off_space_staleness_note(
    on_current_space: Option<bool>,
    chromium: bool,
    own_renderer: bool,
) -> Option<&'static str> {
    if on_current_space != Some(false) {
        return None;
    }
    if chromium {
        return Some(
            "This browser window is on another Space. Chromium pauses painting and \
             accessibility updates while its window is not visible, so this screenshot \
             and tree can show an older state. Actions are still delivered: confirm \
             their effect after the window is shown, not from this read.",
        );
    }
    own_renderer.then_some(
        "This window is on another Space and its app bundles a renderer that can pause \
         painting while hidden, so this screenshot may show an older state; the \
         accessibility tree is the better \
         signal but can lag too, so confirm an action's effect in a later read or after \
         the window is shown.",
    )
}

/// A Chromium or Electron app that accepted the accessibility opt-in but has
/// not built its page tree yet shows browser chrome only. A freshly launched
/// Chrome can take over a minute (#7698); say so instead of returning a
/// chrome-only tree with no explanation. Only a read that walked the tree
/// gets the note.
fn web_content_pending_note(tree_read: bool, pending: bool) -> Option<&'static str> {
    (tree_read && pending).then_some(
        "This app has not exposed its page content to accessibility yet, so the tree \
         holds browser chrome only (toolbar, address bar, menus). The driver asked it \
         to build the page tree and checks again on every read; a freshly launched \
         browser can take over a minute. To get page content at once, relaunch the \
         app with --force-renderer-accessibility.",
    )
}

/// Bundled frameworks of apps that draw with their own renderer, which can stop
/// painting while the window is not visible: ANGLE (Chromium-based apps,
/// WeChat), Electron, CEF and Qt.
const OWN_RENDERER_FRAMEWORKS: &[&str] = &[
    "Chromium Embedded Framework.framework",
    "Electron Framework.framework",
    "QtGui.framework",
    "libEGL.dylib",
];

fn bundles_own_renderer<'a>(frameworks: impl IntoIterator<Item = &'a str>) -> bool {
    frameworks
        .into_iter()
        .any(|name| OWN_RENDERER_FRAMEWORKS.contains(&name))
}

fn own_renderer_app(pid: i32) -> bool {
    let Some(bundle) = crate::apps::bundle_path_for_pid(pid) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(bundle.join("Contents/Frameworks")) else {
        return false;
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    bundles_own_renderer(names.iter().map(String::as_str))
}

fn chromium_browser_window(pid: i32) -> bool {
    let identity = format!(
        "{} {}",
        crate::apps::get_app_name_for_pid(pid).unwrap_or_default(),
        crate::apps::bundle_id_for_pid(pid).unwrap_or_default()
    )
    .to_ascii_lowercase();
    identity
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "chrome"
                    | "chromium"
                    | "brave"
                    | "edge"
                    | "vivaldi"
                    | "opera"
                    | "arc"
                    | "thorium"
                    | "iridium"
                    | "yandex"
                    | "helium"
            )
        })
}

impl super::backend::Native {
    pub(super) async fn observe_window(
        &self,
        request: cua_driver_core::os_backend::WindowRead,
    ) -> ToolResult {
        let cua_driver_core::os_backend::WindowRead {
            args,
            pid,
            window_id,
            session_id,
            screenshot_out_file,
            should_capture,
            max_image_dimension,
            encoding,
            defaults: walk_defaults,
            view,
        } = request;
        let call_started = std::time::Instant::now();
        let max_elements = view.key.max_elements;
        let observation_only = view.observation_only;
        let want_tree = view.options.tree_read;
        let pid = match i32::try_from(pid) {
            Ok(pid) => pid,
            Err(_) => return ToolResult::error("pid is out of range for macOS."),
        };
        let window_id = window_id.expect("macOS window id checked at ingress") as u32;
        let max_depth = view
            .key
            .max_depth
            .unwrap_or(crate::ax::tree::DEFAULT_MAX_DEPTH);
        let timeout_ms = walk_defaults.resolve_timeout(args.get("timeout_ms"), None);
        let capture_timeout_ms = match cua_driver_core::tool_schema::parse_capture_timeout_ms(
            args.get("capture_timeout_ms"),
        ) {
            Ok(ms) => ms,
            Err(detail) => {
                return ToolResult::error(detail.clone()).with_structured(serde_json::json!({
                    "code": "invalid_arguments",
                    "tool": "get_window_state",
                    "detail": detail,
                }));
            }
        };
        let jpeg = encoding != cua_driver_core::image_utils::ScreenshotEncoding::Png;
        // Issue #2237: pre-flight the requested window against WindowServer
        // BEFORE the (timeout_ms-bounded) AX walk. An id that no window carries, or
        // that another process owns, used to fall through the scoped filter and
        // return the app's MENU BAR as a healthy snapshot of the requested
        // window — with a screenshot of the requested window beside it. macOS
        // hosts every sandboxed app's Open/Save panel in
        // `com.apple.appkit.xpc.openAndSavePanelService`, so the owner-mismatch
        // shape is routine, and the caller must be told the real owner pid.
        let preflight_started = std::time::Instant::now();
        let owner = match tokio::task::spawn_blocking(move || {
            crate::windows::resolve_window_owner(pid, window_id)
        })
        .await
        {
            Ok(owner) => owner,
            Err(e) => {
                return ToolResult::error(format!(
                    "window ownership lookup for window_id {window_id} failed: {e}"
                ))
            }
        };
        if let Some(scope) = crate::ax::window_scope::scope_from_owner(&owner) {
            if let Some(refusal) = window_scope_refusal(pid, window_id, &scope) {
                return refusal;
            }
        }
        let preflight_ms = elapsed_ms(preflight_started);

        let effective_max_dim = {
            let cfg = self.state.config.read().unwrap();
            self.state
                .session_config
                .effective_max_image_dimension(session_id.as_deref(), &cfg)
        };
        // Fast path `on`: re-reads skip the screenshot unless asked for one.
        let should_capture = should_capture
            && !cua_driver_core::fast_path::wire::skip_reread_screenshot(
                &self.state.guard_store,
                &args,
                session_id.as_deref(),
                pid,
                u64::from(window_id),
            );
        // Start the screenshot grab before the tree walk so the two overlap:
        // ScreenCaptureKit and the accessibility walk use independent system
        // services, and the read otherwise pays for them one after the other.
        // One monotonic deadline covers every backend attempt and any single
        // dimension-mismatch retake.
        let capture_budget = std::time::Duration::from_millis(capture_timeout_ms);
        let capture_deadline =
            (should_capture && want_tree).then(|| std::time::Instant::now() + capture_budget);
        let prefetched_capture = capture_deadline.and_then(|deadline| {
            prefetch_capture(true, true, move || {
                crate::capture::screenshot_window_image_within(window_id, deadline)
            })
        });
        let ax_started = std::time::Instant::now();
        let (tree_result, prepared_snapshot) = if want_tree {
            let q = view.key.query.clone();
            // An ordinary read lists what the window shows. A search, a full
            // read and `verify_state` also need the rows scrolled out of view.
            let read_hidden_rows = view.options.full_output
                || observation_only
                || q.as_deref().is_some_and(|q| !q.trim().is_empty());
            // `timeout_ms` bounds the walk itself: it returns the partial tree
            // when the budget runs out. The outer deadline is only a backstop
            // for an AX call that ignores the per-element messaging timeout
            // (dropping a spawn_blocking JoinHandle cannot cancel it).
            let walk_future = tokio::task::spawn_blocking(move || {
                let tree = crate::ax::tree::walk_tree_with_web_content(
                    pid,
                    Some((window_id, owner)),
                    q.as_deref(),
                    max_depth,
                    cua_driver_core::walk_budget::WalkBudget::new(timeout_ms, max_elements),
                    true,
                    read_hidden_rows,
                );
                let payload = crate::ax::snapshot::AxSnapshot::from_nodes(&tree.nodes);
                (tree, payload)
            });
            // A launching app is waited on for up to `timeout_ms` before the
            // walk's own `timeout_ms` starts (see `ax::launch`).
            let backstop =
                std::time::Duration::from_millis(timeout_ms) * 2 + AX_WALK_BACKSTOP_GRACE;
            match tokio::time::timeout(backstop, walk_future).await {
                Ok(Ok((tree, payload))) => (Some(tree), Some(payload)),
                Ok(Err(e)) => return ToolResult::error(format!("AX tree walk failed: {e}")),
                Err(_elapsed) => {
                    return ToolResult::error(format!(
                        "AX tree walk for pid={pid} did not return within {} s: an \
                         accessibility call stopped answering past the {timeout_ms} ms \
                         timeout_ms budget. Retry, or act by pixel (x,y) off a \
                         screenshot-only get_window_state (include_accessibility_tree:false).",
                        backstop.as_secs()
                    ));
                }
            }
        } else {
            (None, None)
        };
        let ax_elapsed_ms = if want_tree { elapsed_ms(ax_started) } else { 0 };
        let ax_launch_wait_ms = tree_result.as_ref().map_or(0, |r| r.launch_wait_ms);
        let ax_walk_ms = ax_elapsed_ms.saturating_sub(ax_launch_wait_ms);

        // The window can close, or its CGWindow can be re-parented onto another
        // process, between the pre-flight and the walk. Re-apply the same
        // refusals against what the walk actually observed.
        let window_scope = tree_result.as_ref().and_then(|r| r.window_scope.clone());
        if let Some(ref scope) = window_scope {
            if let Some(refusal) = window_scope_refusal(pid, window_id, scope) {
                return refusal;
            }
        }
        // `window_scope` is None only when no window_id was requested, which
        // this tool never does — so treat that as resolved.
        let scope_matched = window_scope.as_ref().is_none_or(|s| s.is_matched());

        let removed = (!scope_matched && !observation_only)
            .then(|| {
                self.state
                    .snapshots
                    .remove(pid, u64::from(window_id), session_id.as_deref())
            })
            .flatten();

        // Capture the screenshot and deliver it alongside the tree — the
        // grounding frame the agent cross-checks the (sometimes-lying) tree
        // against. Skipped only when `include_screenshot:false` (and no
        // screenshot_out_file). With `screenshot_out_file` set, write to disk and
        // surface the path instead of embedding base64; otherwise embed base64.
        let max_dim = max_image_dimension.unwrap_or(effective_max_dim);
        // Returns the exact delivered PNG bytes, optional file path, delivered
        // and native dimensions, the WindowServer bounds it was validated
        // against, and the raw capture's backing scale.
        let mut screenshot_frame_error = None;
        let mut screenshot_resize_scale = None;
        let mut capture_trace = CaptureTrace::default();
        let mut encode_ms = 0u64;
        let prefetched_raw = match (prefetched_capture, capture_deadline) {
            (Some(handle), Some(deadline)) => {
                let wait = crate::capture::remaining_budget(deadline)
                    .unwrap_or(std::time::Duration::ZERO)
                    .saturating_add(PREFETCH_WAIT_GRACE);
                let outcome = match tokio::time::timeout(wait, handle).await {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(error)) => crate::capture::WindowCaptureOutcome {
                        result: Err(anyhow::anyhow!(error)),
                        backend: None,
                        timed_out: false,
                        elapsed_ms: elapsed_ms(ax_started),
                        attempts: Vec::new(),
                    },
                    Err(_) => crate::capture::WindowCaptureOutcome {
                        result: Err(anyhow::anyhow!(
                            "window {window_id} capture timed out after {capture_timeout_ms} ms"
                        )),
                        backend: None,
                        timed_out: true,
                        elapsed_ms: capture_timeout_ms,
                        attempts: Vec::new(),
                    },
                };
                Some(outcome)
            }
            _ => None,
        };
        let mut screenshot = if should_capture {
            let deadline =
                capture_deadline.unwrap_or_else(|| std::time::Instant::now() + capture_budget);
            let res = tokio::task::spawn_blocking(
                move || -> (
                    Result<WindowCapture, super::px_frame::PxFrameError>,
                    CaptureTrace,
                    u64,
                ) {
                    let Some(bounds) = crate::windows::window_bounds_by_id(window_id)
                        .filter(|b| b.width > 0.0 && b.height > 0.0)
                    else {
                        let trace = prefetched_raw
                            .as_ref()
                            .map(CaptureTrace::from_outcome)
                            .unwrap_or_default();
                        return (
                            Err(super::px_frame::PxFrameError::WindowNotFound { window_id }),
                            trace,
                            0,
                        );
                    };
                    let (verified, trace) =
                        verified_capture(window_id, prefetched_raw, &bounds, deadline, |deadline| {
                            crate::capture::screenshot_window_image_within(window_id, deadline)
                        });
                    let (raw, orig_w, orig_h, scale) = match verified {
                        Ok(frame) => frame,
                        Err(err) => return (Err(err), trace, 0),
                    };
                    // Published after the join, while this call still holds its
                    // session, so a cancelled read cannot outlive session_end.
                    let guard_read =
                        crate::fast_path_guard::read_image(pid, window_id, &raw, &bounds);
                    // Resize and encode once from the raw pixels; the PNG bytes
                    // are identical to the former encode-decode-resize round trip.
                    let encode_started = std::time::Instant::now();
                    let (png, w, h) = match raw.encode(max_dim, encoding) {
                        Ok(encoded) => encoded,
                        Err(e) => {
                            return (
                                Err(super::px_frame::PxFrameError::CaptureUnavailable {
                                    window_id,
                                    reason: e.to_string(),
                                }),
                                trace,
                                elapsed_ms(encode_started),
                            );
                        }
                    };
                    let image = match WindowImage::encode(
                        &png,
                        (w, h),
                        (orig_w, orig_h),
                        encoding,
                        screenshot_out_file,
                    ) {
                        Ok(image) => image,
                        Err(e) => {
                            return (
                                Err(super::px_frame::PxFrameError::CaptureUnavailable {
                                    window_id,
                                    reason: e.to_string(),
                                }),
                                trace,
                                elapsed_ms(encode_started),
                            );
                        }
                    };
                    let encode_elapsed = elapsed_ms(encode_started);
                    (
                        Ok(WindowCapture {
                            image,
                            bytes: png,
                            bounds,
                            scale,
                            guard_read,
                        }),
                        trace,
                        encode_elapsed,
                    )
                },
            )
            .await;
            match unwrap_capture_task(window_id, res) {
                (Ok(mut shot), trace, encoded_ms) => {
                    capture_trace = trace;
                    encode_ms = encoded_ms;
                    if let Some(read) = shot.guard_read.take() {
                        self.state
                            .guard_store
                            .put_image(session_id.as_deref(), pid, read);
                    }
                    if !observation_only {
                        screenshot_resize_scale = Some(shot.image.capture_scale());
                    }
                    Some(shot)
                }
                (Err(e), trace, encoded_ms) => {
                    capture_trace = trace;
                    encode_ms = encoded_ms;
                    tracing::warn!(
                        "Screenshot frame could not be verified for window {window_id}: {e:?}"
                    );
                    screenshot_frame_error = Some(e);
                    None
                }
            }
        } else {
            None
        };

        let screenshot_dims = screenshot.as_ref().map(|shot| shot.image.size);
        let screenshot_frame = screenshot
            .as_ref()
            .map(|shot| (shot.bounds.clone(), shot.scale));
        let mut content = Vec::new();
        let nodes = tree_result
            .as_ref()
            .map(|r| r.nodes.as_slice())
            .unwrap_or_default();
        let element_count = nodes.iter().filter(|n| n.element_index.is_some()).count();
        let mut summary = format!("window_id={window_id} pid={pid}");
        if let Some(shot) = screenshot.as_mut() {
            content.extend(shot.image.take_content());
            let (w, h) = shot.image.size;
            summary.push_str(&format!(" size={w}x{h}"));
        }
        let tree_md = if let Some(r) = tree_result.as_ref() {
            summary.push_str(&format!(" elements={element_count}\n\n"));
            summary.push_str(&r.tree_markdown);
            r.tree_markdown.clone()
        } else if screenshot.is_some() {
            String::new()
        } else {
            let timings = WindowStateTimings {
                preflight: preflight_ms,
                ax_launch_wait: ax_launch_wait_ms,
                ax_walk: ax_walk_ms,
                capture_total: capture_trace.elapsed_ms,
                capture_attempts: capture_trace.attempts,
                encode: encode_ms,
                total: elapsed_ms(call_started),
            };
            if should_log_window_state_timings(&timings) {
                tracing::warn!(
                    pid,
                    window_id,
                    capture_backend = ?capture_trace.backend,
                    capture_timed_out = capture_trace.timed_out,
                    preflight_ms = timings.preflight,
                    ax_launch_wait_ms = timings.ax_launch_wait,
                    ax_walk_ms = timings.ax_walk,
                    capture_total_ms = timings.capture_total,
                    encode_ms = timings.encode,
                    total_ms = timings.total,
                    attempts = %format_attempts_summary(&timings.capture_attempts),
                    "get_window_state timing summary"
                );
            }
            let mut structured = serde_json::json!({
                "window_id": window_id,
                "pid": pid,
            });
            if let Some(ref error) = screenshot_frame_error {
                if scope_matched {
                    record_screenshot_only_failure(
                        &view,
                        &self.state.snapshots,
                        (pid, window_id),
                        session_id.as_deref(),
                        error,
                        capture_trace.timed_out,
                    );
                }
                apply_screenshot_frame_error(&mut structured, error);
            }
            publish_capture_timings(
                &mut structured,
                &timings,
                capture_trace.backend,
                should_capture,
                capture_trace.timed_out,
            );
            return ToolResult::error(
                "No content produced (neither AX tree nor screenshot succeeded)",
            )
            .with_structured(structured);
        };
        content.push(Content::text(summary));
        append_screenshot_unavailable_note(
            &mut content,
            should_capture,
            screenshot.is_some(),
            screenshot_frame_error.as_ref(),
            capture_trace.timed_out,
        );

        // Window size in points: the captured bounds, or, for an omitted
        // screenshot read, a cheap WindowServer lookup. An omitted read keeps
        // the last screenshot's pixel frame while the window keeps this size; a
        // failed capture never inherits a prior frame.
        let window_size = screenshot_frame
            .as_ref()
            .map(|(bounds, _)| (bounds.width, bounds.height))
            .or_else(|| {
                (prepared_snapshot.is_some()
                    && !observation_only
                    && screenshot_frame_error.is_none())
                .then(|| crate::windows::window_bounds_by_id(window_id))
                .flatten()
                .map(|bounds| (bounds.width, bounds.height))
            });
        let frame_input = snapshot_frame_input(
            screenshot_resize_scale,
            window_size,
            screenshot_frame_error.as_ref(),
            capture_trace.timed_out,
        );
        // A screenshot-only read adds an image but no new element rows, so it
        // refreshes the current snapshot's frame and keeps its tokens valid.
        let mut update = if scope_matched {
            view.snapshot(
                &self.state.snapshots,
                (pid, u64::from(window_id)),
                session_id.as_deref(),
                prepared_snapshot,
                frame_input,
            )
        } else {
            Default::default()
        };
        update.invalidated.extend(removed);
        let snapshot_id = update.id;
        if let (Some(sid), Some(tree)) = (snapshot_id, tree_result.as_ref()) {
            if !observation_only {
                crate::fast_path_guard::record_snapshot(
                    &self.state.guard_store,
                    session_id.as_deref(),
                    pid,
                    u64::from(window_id),
                    sid,
                    &tree.nodes,
                );
                if screenshot.is_none() {
                    crate::fast_path_guard::record_window(
                        &self.state.guard_store,
                        session_id.as_deref(),
                        pid,
                        window_id,
                    );
                }
            }
        }
        // The capture registry holds PNG captures only; a JPEG read mints none.
        let capture_id = match (snapshot_id, screenshot.as_mut().filter(|_| !jpeg)) {
            (Some(_), Some(shot)) => {
                match self.state.capture_bindings.publish_window(
                    &args,
                    pid,
                    window_id,
                    std::mem::take(&mut shot.bytes),
                    shot.image.size,
                    shot.image.original,
                ) {
                    Ok(capture_id) => Some(capture_id),
                    Err(error) => return error,
                }
            }
            _ => None,
        };

        let mut tree = Projection::new(
            nodes
                .iter()
                .filter(|_| scope_matched)
                .map(crate::ax::tree::AXNode::row),
            snapshot_id,
            view.key.query.as_deref(),
            &tree_md,
        );
        if !scope_matched || tree_result.is_none() {
            tree.total = element_count;
            tree.observations = None;
        }
        if let (Some((bounds, _)), Some((width, _))) = (screenshot_frame.as_ref(), screenshot_dims)
        {
            if bounds.width > 0.0 {
                tree.elements = cua_driver_core::element_frame::with_screenshot_frames(
                    tree.elements,
                    (bounds.x, bounds.y),
                    f64::from(width) / bounds.width,
                );
            }
        }
        let mut structured = serde_json::json!({"window_id": window_id, "pid": pid});
        // AX child reads can fail independently of the element/depth caps.
        tree.publish(&mut structured, Platform::Macos, tree_md, false);
        if let Some(r) = tree_result.as_ref() {
            r.walk.apply(&mut structured);
        }
        update.append(&mut content, &mut structured);

        if let Some(summary) = tree_result
            .as_ref()
            .and_then(|result| result.ax_enumeration.as_ref())
        {
            structured["ax_enumeration"] = serde_json::json!({
                "children_count": summary.children_count,
                "windows_count": summary.windows_count,
                "union_count": summary.union_count,
                "ax_window_count": summary.ax_window_count,
                "mapped_window_count": summary.mapped_window_count,
            });
        }
        // Best-effort-background ladder, rung (2). Both rungs point the agent at
        // the same next move: an empty AX tree means element_index has nothing
        // to bind to, so the deliberate action is an element px action — read
        // the screenshot already in this response and click by pixel (x,y).
        // macOS can pixel-target in the background, so the recommendation is
        // `px`, not `foreground`.
        let degradation = degradation_for(
            tree_result.is_some(),
            element_count,
            window_scope.as_ref(),
            tree_result.as_ref().and_then(|r| r.walk.stop),
        );
        let degradation = explain_locked_screen(
            degradation,
            !matches!(degradation, Degradation::None) && crate::session::screen_locked(),
        );
        match degradation {
            Degradation::None => {}
            Degradation::ScreenLocked => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "screen_locked: window_id {window_id} has no accessibility tree because {}.",
                    cua_driver_core::background_input::SCREEN_LOCKED_HINT
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "wait_for_unlock",
                    "reason": "observation-only while the screen is locked: no delivery \
                               mode can reach the app, and foreground input would go to \
                               the lock screen. Re-snapshot after the Mac is woken and \
                               unlocked."
                });
            }
            Degradation::AxTreeEmpty => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(
                    "ax_tree_empty: the AX walk returned no actionable elements. The \
                     window may be a non-AX surface (canvas/WebGL/custom-drawn) or its \
                     accessibility tree was not ready (Chromium/Electron require an \
                     AX-enable + settle). Do not treat element data as authoritative — \
                     re-snapshot if the app just launched, otherwise switch to the \
                     visual path."
                );
                structured["escalation"] = serde_json::json!({
                    "recommended": "px",
                    "reason": "non-AX surface — act by pixel (x,y) off the screenshot \
                               in this response (an element px action)."
                });
            }
            Degradation::AppUnresponsive => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] =
                    serde_json::json!(crate::ax::responsiveness::unresponsive_reason(pid));
                structured["escalation"] = serde_json::json!({
                    "recommended": "wait",
                    "reason": "the app's main thread is not answering, so no delivery mode \
                               can reach it: background and foreground input both fail \
                               until it recovers. Re-snapshot in a moment; the screenshot \
                               in this response is still the requested window."
                });
            }
            Degradation::AxAppLaunching => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "ax_app_launching: window_id {window_id} exists and is owned by pid \
                     {pid}, but that app has not finished launching and did not answer \
                     accessibility within the {timeout_ms} ms timeout_ms budget. The tree is \
                     returned EMPTY because the window's accessibility surface is not \
                     available yet."
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "foreground",
                    "reason": "observation-only until the app finishes launching: re-snapshot \
                               in a moment or with a larger timeout_ms. Background input \
                               (including px) is refused while the window's AX surface is \
                               unresolved; act with delivery_mode:\"foreground\" only if \
                               you cannot wait."
                });
            }
            Degradation::AxWindowUnresolved {
                ax_window_count,
                ax_windows_error,
            } => {
                // An app's own popup (a menu in its own borderless window) is
                // held in the tree of the window that opened it (#7672).
                let host = crate::ax::popup_host::popup_host_window_bounded(pid, window_id).await;
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(ax_window_unresolved_reason(
                    window_id,
                    pid,
                    ax_window_count,
                    ax_windows_error,
                    host,
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "foreground",
                    "reason": ax_window_unresolved_escalation(host),
                });
                if let Some(host) = host {
                    structured["ax_host_window_id"] = serde_json::json!(host);
                }
            }
        }
        // Additive read-only `background_input` capability section (macOS
        // background input v1): the same fresh facts that gate every
        // background mutation, reported per route so an agent can choose
        // before acting. Every action still revalidates — this is advisory,
        // not a promise. Old consumers ignore the extra field.
        // A display-only frame cannot ground input, so skip the input probe:
        // previews poll several times a second.
        if !view.display_only
            && (observation_only || view.options.retains_background_input(&structured))
        {
            let capture_available = screenshot_dims.is_some();
            let report = tokio::task::spawn_blocking(move || {
                let facts = crate::ax::exact_target::gather_background_facts(pid, window_id, None);
                cua_driver_core::background_input::background_input_capability_report(
                    cua_driver_core::background_input::ExactWindowTarget { pid, window_id },
                    &facts,
                    super::window_keyboard_action(
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    ),
                    Some(capture_available),
                )
            })
            .await;
            if let Ok(report) = report {
                structured["background_input"] = report;
            }
        }
        if let Some(shot) = screenshot {
            shot.image.publish(&mut structured, &view, true, capture_id);
        }
        if let Some((bounds, scale)) = screenshot_frame {
            structured["window_bounds"] = serde_json::json!({
                "x": bounds.x,
                "y": bounds.y,
                "width": bounds.width,
                "height": bounds.height
            });
            structured["screenshot_scale"] = serde_json::json!(scale);
        }
        if let Some(error) = screenshot_frame_error {
            apply_screenshot_frame_error(&mut structured, &error);
        }
        // Window identity metadata (additive): the owning app and the window's
        // title for the requested window_id. A cheap WindowServer lookup that
        // names the surface even on the capture-only path, where no AX tree is
        // present to identify it. Omitted per-field when WindowServer reports an
        // empty string.
        if let Some(info) = crate::windows::describe_window(window_id) {
            if !info.app_name.is_empty() {
                structured["app_name"] = serde_json::json!(info.app_name);
            }
            if !info.title.is_empty() {
                structured["window_title"] = serde_json::json!(info.title);
            }
        }
        let on_current_space = crate::windows::window_on_current_space_by_id(window_id);
        if on_current_space == Some(false) {
            structured["on_current_space"] = serde_json::json!(false);
        }
        let chromium = chromium_browser_window(pid);
        // The framework scan reads the app bundle from disk, which can sit on a
        // slow volume: run it off the async worker, and drop the note when it
        // does not finish within the request's `timeout_ms`.
        let own_renderer = on_current_space == Some(false)
            && !chromium
            && matches!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(timeout_ms),
                    tokio::task::spawn_blocking(move || own_renderer_app(pid)),
                )
                .await,
                Ok(Ok(true))
            );
        if let Some(note) = off_space_staleness_note(on_current_space, chromium, own_renderer) {
            structured["off_space_staleness"] = serde_json::json!(note);
            content.push(Content::text(note));
        }
        if let Some(note) = web_content_pending_note(
            tree_result.is_some(),
            crate::ax::enablement::web_content_pending(pid),
        ) {
            structured["web_content_pending"] = serde_json::json!(note);
            content.push(Content::text(note));
        }
        cua_driver_core::window_inspection::mark_browser_chrome_capture_coverage(
            &mut structured,
            chromium.then_some(
                cua_driver_core::window_inspection::BrowserChromeCaptureCoverage::MayBeIncomplete,
            ),
        );

        let timings = WindowStateTimings {
            preflight: preflight_ms,
            ax_launch_wait: ax_launch_wait_ms,
            ax_walk: ax_walk_ms,
            capture_total: capture_trace.elapsed_ms,
            capture_attempts: capture_trace.attempts,
            encode: encode_ms,
            total: elapsed_ms(call_started),
        };
        if should_log_window_state_timings(&timings) {
            tracing::warn!(
                pid,
                window_id,
                capture_backend = ?capture_trace.backend,
                capture_timed_out = capture_trace.timed_out,
                preflight_ms = timings.preflight,
                ax_launch_wait_ms = timings.ax_launch_wait,
                ax_walk_ms = timings.ax_walk,
                capture_total_ms = timings.capture_total,
                encode_ms = timings.encode,
                total_ms = timings.total,
                attempts = %format_attempts_summary(&timings.capture_attempts),
                "get_window_state timing summary"
            );
        }
        publish_capture_timings(
            &mut structured,
            &timings,
            capture_trace.backend,
            should_capture,
            capture_trace.timed_out,
        );

        let focus_probe = || focused_element_description(pid, tree_result.as_ref());
        view.finish(
            i64::from(pid),
            u64::from(window_id),
            content,
            structured,
            Some(&focus_probe),
            None,
        )
    }
}

/// Describe the app's focused UI element as `[N] Role "title"` when it is one
/// of the indexed rows of this walk. Called only for a `since` read that found
/// no change.
fn focused_element_description(
    pid: i32,
    tree: Option<&crate::ax::tree::TreeWalkResult>,
) -> Option<String> {
    use crate::ax::bindings::{copy_element_attr, AXUIElementCreateApplication};
    use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
    let tree = tree?;
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let focused = copy_element_attr(app, "AXFocusedUIElement");
        CFRelease(app as CFTypeRef);
        let focused = focused?;
        let found = tree.nodes.iter().find(|node| {
            node.element_index.is_some()
                && node.element_ptr != 0
                && CFEqual(node.element_ptr as CFTypeRef, focused as CFTypeRef) != 0
        });
        let described = found.map(|node| {
            let label = node
                .title
                .as_deref()
                .or(node.description.as_deref())
                .or(node.identifier.as_deref());
            match label {
                Some(label) => format!(
                    "[{}] {} \"{label}\"",
                    node.element_index.unwrap_or_default(),
                    node.role
                ),
                None => format!("[{}] {}", node.element_index.unwrap_or_default(), node.role),
            }
        });
        CFRelease(focused as CFTypeRef);
        described
    }
}

/// Turn an unresolvable window scope into a structured refusal, or `None` when
/// the scope is one the caller can still be served (issue #2237).
///
/// Refusing is the point: the pre-fix behaviour returned the app's menu bar
/// under the requested `window_id`, which reads as a healthy snapshot and gets
/// clicked by `element_index`. Both refusals name the exact retry, matching the
/// remedy-in-the-refusal shape the rest of the driver uses.
///
/// The owner pid is REPORTED, not followed: `snapshots`, the element-token
/// registry and snapshot-owned screenshot transform are keyed on the caller-supplied pid, so
/// walking under `owner_pid` while echoing the requested pid would hand back
/// indices the caller replays against the wrong key. One retry with the named
/// pid is correct and cheap.
fn window_scope_refusal(
    pid: i32,
    window_id: u32,
    scope: &crate::ax::WindowScope,
) -> Option<ToolResult> {
    use crate::ax::WindowScope;
    match scope {
        // Resolved, or resolvable-as-degraded — the caller gets a response.
        WindowScope::Matched | WindowScope::AxUnresolved { .. } => None,
        WindowScope::NotFound => {
            // PID existence is a point-in-time observation, not proof of app identity.
            let alive = super::process_exists(pid);
            let suggestion = if alive {
                format!("Call list_windows with pid={pid} for current window_ids.")
            } else {
                format!(
                    "No process was found for pid {pid}. Call list_windows without the old pid \
                     and select the app's current pid and window_id."
                )
            };
            Some(
                ToolResult::error(format!(
                    "window_id {window_id} is not a live window (closed, or the id is stale). \
                     Refusing to return another window's accessibility tree. {suggestion}"
                ))
                .with_structured(serde_json::json!({
                    "code": "window_id_not_found",
                    "pid": pid,
                    "window_id": window_id,
                    "stale_pid_alive": alive,
                    "suggestion": suggestion,
                })),
            )
        }
        WindowScope::OwnerPidMismatch {
            owner_pid,
            owner_app_name,
        } => Some(
            ToolResult::error(format!(
                "window_id {window_id} is owned by pid {owner_pid} (\"{owner_app_name}\"), \
                 not pid {pid}. macOS hosts a sandboxed app's Open/Save panel \
                 out-of-process, so the panel's CGWindowID belongs to the panel service \
                 rather than the app that opened it. Refusing to return pid {pid}'s \
                 accessibility tree for it. Re-call get_window_state with pid={owner_pid} \
                 and the same window_id."
            ))
            .with_structured(serde_json::json!({
                "code": "window_owner_pid_mismatch",
                "pid": pid,
                "window_id": window_id,
                "owner_pid": owner_pid,
                "owner_app_name": owner_app_name,
                "suggestion": format!(
                    "window_id {window_id} is owned by pid {owner_pid}, not pid {pid} \
                     (macOS hosts sandboxed Open/Save panels out-of-process). Re-call \
                     get_window_state with pid={owner_pid} and the same window_id."
                )
            })),
        ),
    }
}

/// Which degradation rung a snapshot lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Degradation {
    /// Clean snapshot — no `degraded` field is emitted.
    None,
    /// A walk ran and produced no actionable elements.
    AxTreeEmpty,
    /// The requested window is live and owned by this pid, but no AXWindow
    /// claims its CGWindowID, so the walk deliberately covered nothing.
    AxWindowUnresolved {
        ax_window_count: usize,
        ax_windows_error: Option<crate::ax::bindings::AXError>,
    },
    /// The window scope is unresolved because the app is still launching and
    /// did not answer accessibility within the caller's budget.
    AxAppLaunching,
    /// The app stopped answering accessibility requests (its main thread is
    /// blocked), before or during the walk. Outranks the window-scope rungs:
    /// an unresolved window is then a symptom, not the cause (#9253).
    AppUnresponsive,
    /// The session's screen is locked (screen saver, display sleep or a
    /// lock). macOS then reports no AXWindows for any app, so an empty or
    /// unresolved tree has this cause rather than the app's own state.
    ScreenLocked,
}

/// Name the locked screen as the cause of an empty or unresolved tree.
/// `locked` is only probed when the walk already degraded.
fn explain_locked_screen(degradation: Degradation, locked: bool) -> Degradation {
    if locked && degradation != Degradation::None {
        Degradation::ScreenLocked
    } else {
        degradation
    }
}

/// Decide the degradation rung. Pure: `walk_attempted` is false in the
/// screenshot-only path (an empty tree is expected there, not degraded), and
/// the unresolved-scope rung outranks the generic empty-tree rung because it
/// explains *why* the tree is empty.
fn degradation_for(
    walk_attempted: bool,
    element_count: usize,
    scope: Option<&crate::ax::WindowScope>,
    walk_stop: Option<cua_driver_core::walk_budget::WalkStop>,
) -> Degradation {
    use cua_driver_core::walk_budget::WalkStop;
    if !walk_attempted {
        return Degradation::None;
    }
    if walk_stop == Some(WalkStop::AppUnresponsive) {
        return Degradation::AppUnresponsive;
    }
    let app_lookup_timed_out = walk_stop == Some(WalkStop::AppLookupTimeout);
    if let Some(crate::ax::WindowScope::AxUnresolved {
        ax_window_count,
        ax_windows_error,
    }) = scope
    {
        if app_lookup_timed_out {
            return Degradation::AxAppLaunching;
        }
        return Degradation::AxWindowUnresolved {
            ax_window_count: *ax_window_count,
            ax_windows_error: *ax_windows_error,
        };
    }
    if element_count == 0 {
        return Degradation::AxTreeEmpty;
    }
    Degradation::None
}

fn ax_window_unresolved_reason(
    window_id: u32,
    pid: i32,
    ax_window_count: usize,
    ax_windows_error: Option<crate::ax::bindings::AXError>,
    host_window_id: Option<u32>,
) -> String {
    let evidence = match ax_windows_error {
        Some(error) => format!(
            "reading that pid's AXWindows failed with AXError {error} ({})",
            crate::ax::bindings::ax_error_name(error)
        ),
        None => format!(
            "none of the {ax_window_count} AXWindow element(s) under that pid reports this \
             CGWindowID"
        ),
    };
    let unresolved = format!(
        "ax_window_unresolved: window_id {window_id} exists and is owned by pid {pid}, but \
         {evidence}. The tree is returned EMPTY on purpose: the accessibility elements \
         reachable under this pid belong to other surfaces (the menu bar, other windows), \
         not to the requested window, so presenting them would misground the next action."
    );
    match host_window_id {
        Some(host) => format!(
            "{unresolved} This window is a popup of the app whose elements are in the tree \
             of window_id {host} (ax_host_window_id): call get_window_state with window_id \
             {host} and act on the popup's items by element_token."
        ),
        None => unresolved,
    }
}

/// The `escalation.reason` of an unresolved window, naming the window whose
/// tree holds it when the window is one of the app's own popups.
fn ax_window_unresolved_escalation(host_window_id: Option<u32>) -> String {
    let refused = "observation-only: the screenshot in this response IS the requested \
                   window, but background input (including px) is refused while its AX \
                   surface is unresolved — events could reach a same-process sibling window.";
    match host_window_id {
        Some(host) => format!(
            "{refused} Its elements are in window_id {host}'s tree: snapshot that window and \
             act by element_token, or act with delivery_mode:\"foreground\"."
        ),
        None => format!(
            "{refused} Re-snapshot after the app settles, or act with \
             delivery_mode:\"foreground\"."
        ),
    }
}

#[cfg(test)]
mod window_scope_contract_tests {
    use super::*;
    use crate::ax::WindowScope;
    use cua_driver_core::walk_budget::WalkStop;

    fn panel_mismatch() -> WindowScope {
        WindowScope::OwnerPidMismatch {
            owner_pid: 900,
            owner_app_name: "Open and Save Panel Service".into(),
        }
    }

    fn structured(result: ToolResult) -> serde_json::Value {
        assert_eq!(result.is_error, Some(true), "must be an error result");
        result
            .structured_content
            .expect("refusals carry structured content")
    }

    #[test]
    fn stale_window_id_reports_whether_the_requested_pid_still_exists() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let exited = child.id() as i32;
        child.wait().unwrap();

        for (pid, alive) in [(std::process::id() as i32, true), (exited, false)] {
            let s = structured(
                window_scope_refusal(pid, 67340, &WindowScope::NotFound).expect("must refuse"),
            );
            assert_eq!(s["code"], "window_id_not_found");
            assert_eq!(s["pid"], pid);
            assert_eq!(s["window_id"], 67340);
            assert_eq!(s["stale_pid_alive"], alive);
            assert!(s["suggestion"].as_str().unwrap().contains("list_windows"));
        }
    }

    /// Issue #2237's reported case: TextEdit's Open panel window belongs to the
    /// out-of-process panel service. The refusal must name the real owner pid
    /// so the caller can retry, and must NOT redirect on its own (the element
    /// caches are keyed on the caller-supplied pid).
    #[test]
    fn owner_pid_mismatch_names_the_owner_and_the_retry() {
        let refusal = window_scope_refusal(800, 67340, &panel_mismatch()).expect("must refuse");
        let text = format!("{:?}", refusal.content);
        let s = structured(refusal);
        assert_eq!(s["code"], "window_owner_pid_mismatch");
        assert_eq!(s["owner_pid"], 900);
        assert_eq!(s["owner_app_name"], "Open and Save Panel Service");
        assert_eq!(s["pid"], 800, "the requested pid is echoed, not replaced");
        assert!(
            s["suggestion"].as_str().unwrap().contains("pid=900"),
            "the retry must name the owner pid: {}",
            s["suggestion"]
        );
        assert!(
            !text.contains("AXMenuBar"),
            "the refusal must never carry menu-bar content"
        );
    }

    #[test]
    fn resolvable_scopes_are_not_refused() {
        assert!(window_scope_refusal(800, 11, &WindowScope::Matched).is_none());
        assert!(
            window_scope_refusal(
                800,
                11,
                &WindowScope::AxUnresolved {
                    ax_window_count: 2,
                    ax_windows_error: None
                }
            )
            .is_none(),
            "a live same-pid window degrades; it does not error"
        );
    }

    /// The reported failure signature: a wrong-surface walk returns a healthy
    /// non-zero element count, so the pre-fix `element_count == 0` rung stayed
    /// silent. An unresolved scope now degrades on its own evidence.
    #[test]
    fn unresolved_scope_degrades_with_its_own_reason() {
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::AxUnresolved {
                    ax_window_count: 3,
                    ax_windows_error: None
                }),
                None
            ),
            Degradation::AxWindowUnresolved {
                ax_window_count: 3,
                ax_windows_error: None
            }
        );
    }

    #[test]
    fn an_ax_windows_read_error_is_named_instead_of_a_zero_window_count() {
        let error = Some(crate::ax::bindings::kAXErrorCannotComplete);
        let degradation = degradation_for(
            true,
            0,
            Some(&WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: error,
            }),
            None,
        );
        assert_eq!(
            degradation,
            Degradation::AxWindowUnresolved {
                ax_window_count: 0,
                ax_windows_error: error
            }
        );
        let reason = ax_window_unresolved_reason(800, 11, 0, error, None);
        assert!(reason.contains("AXError -25204 (kAXErrorCannotComplete)"));
        assert!(!reason.contains("none of the 0 AXWindow"));
        assert!(
            ax_window_unresolved_reason(800, 11, 2, None, None).contains("none of the 2 AXWindow")
        );
    }

    /// #7672: an app's own popup window resolves to no AXWindow, but its
    /// elements are in another window's tree. The reason and the escalation
    /// name that window so the agent snapshots it instead of the empty popup.
    #[test]
    fn an_unresolved_popup_names_the_window_whose_tree_holds_it() {
        let reason = ax_window_unresolved_reason(501, 11, 1, None, Some(77));
        assert!(reason.starts_with("ax_window_unresolved: window_id 501"));
        assert!(reason.contains("tree of window_id 77 (ax_host_window_id)"));
        assert!(reason.contains("get_window_state with window_id 77"));
        assert!(ax_window_unresolved_escalation(Some(77)).contains("window_id 77's tree"));
        let plain = ax_window_unresolved_reason(501, 11, 1, None, None);
        assert!(!plain.contains("ax_host_window_id"));
        assert!(ax_window_unresolved_escalation(None).contains("Re-snapshot after the app settles"));
    }

    /// A window that exists before its app answers accessibility is not an
    /// unscoped window: the degradation names the launch instead.
    #[test]
    fn a_launch_that_outlasts_the_budget_degrades_as_app_launching() {
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None
                }),
                Some(WalkStop::AppLookupTimeout)
            ),
            Degradation::AxAppLaunching
        );
        // A walk cut short for another reason after resolving keeps its rung.
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::Matched),
                Some(WalkStop::AppLookupTimeout)
            ),
            Degradation::AxTreeEmpty
        );
    }

    /// Screen saver or display sleep: every AXWindows list is empty, so the
    /// window reads as unresolved. The reason names the lock instead, and a
    /// healthy tree is never relabelled.
    #[test]
    fn a_locked_screen_explains_an_empty_or_unresolved_tree() {
        let unresolved = degradation_for(
            true,
            0,
            Some(&WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: None,
            }),
            None,
        );
        assert_eq!(
            explain_locked_screen(unresolved, true),
            Degradation::ScreenLocked
        );
        assert_eq!(explain_locked_screen(unresolved, false), unresolved);
        assert_eq!(
            explain_locked_screen(Degradation::None, true),
            Degradation::None
        );
    }

    #[test]
    fn empty_tree_still_degrades_as_ax_tree_empty() {
        // Back-compat with the pre-existing rung.
        assert_eq!(
            degradation_for(true, 0, Some(&WindowScope::Matched), None),
            Degradation::AxTreeEmpty
        );
    }

    #[test]
    fn resolved_window_with_elements_is_not_degraded() {
        assert_eq!(
            degradation_for(true, 42, Some(&WindowScope::Matched), None),
            Degradation::None
        );
    }

    #[test]
    fn screenshot_only_path_does_not_degrade() {
        assert_eq!(degradation_for(false, 0, None, None), Degradation::None);
    }

    /// #9253: an app whose main thread is blocked read as an unresolved
    /// window (and then as off-Space). The degradation names the real cause,
    /// whether the walk found nothing or stopped part-way.
    #[test]
    fn an_unresponsive_app_degrades_as_app_unresponsive() {
        let unresolved = WindowScope::AxUnresolved {
            ax_window_count: 0,
            ax_windows_error: Some(crate::ax::bindings::kAXErrorCannotComplete),
        };
        assert_eq!(
            degradation_for(true, 0, Some(&unresolved), Some(WalkStop::AppUnresponsive)),
            Degradation::AppUnresponsive
        );
        assert_eq!(
            degradation_for(
                true,
                244,
                Some(&WindowScope::Matched),
                Some(WalkStop::AppUnresponsive)
            ),
            Degradation::AppUnresponsive,
            "a walk the app stopped answering part-way is degraded too"
        );
        // A plain timeout of a responsive app keeps its old rung.
        assert_eq!(
            degradation_for(
                true,
                244,
                Some(&WindowScope::Matched),
                Some(WalkStop::Timeout)
            ),
            Degradation::None
        );
        assert_eq!(
            explain_locked_screen(Degradation::AppUnresponsive, false),
            Degradation::AppUnresponsive
        );
        // A locked screen outranks app_unresponsive, matching
        // `decide_background_input`'s precedence.
        assert_eq!(
            explain_locked_screen(Degradation::AppUnresponsive, true),
            Degradation::ScreenLocked
        );
    }

    /// The capture-only fold-in: get_window_state advertises the new
    /// `include_accessibility_tree` / `max_image_dimension` controls, keeps pid +
    /// window_id required (schema not loosened), and documents the degenerate
    /// both-false case in its description.
    #[test]
    fn schema_advertises_capture_only_controls() {
        let d = cua_driver_core::os_backend::Operation::Window
            .definition(cua_driver_contract::Platform::Macos);
        let props = &d.input_schema["properties"];
        assert!(
            props.get("include_accessibility_tree").is_some(),
            "schema must advertise include_accessibility_tree"
        );
        assert_eq!(props["max_image_dimension"]["minimum"], 0);
        let required: Vec<&str> = d.input_schema["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            required.contains(&"pid") && required.contains(&"window_id"),
            "pid and window_id must stay required: {required:?}"
        );
    }

    #[test]
    fn schema_advertises_single_tree_and_diff_controls() {
        let d = cua_driver_core::os_backend::Operation::Window
            .definition(cua_driver_contract::Platform::Macos);
        let props = &d.input_schema["properties"];
        assert_eq!(
            props["tree_format"]["enum"],
            serde_json::json!(["markdown", "elements", "both"])
        );
        for name in ["since", "verbose", "full_output"] {
            assert!(props.get(name).is_some(), "schema must advertise {name}");
        }
        assert_eq!(d.input_schema["additionalProperties"], false);
        let capture_timeout = &props["capture_timeout_ms"];
        assert_eq!(capture_timeout["type"], "integer");
        assert_eq!(capture_timeout["minimum"], 500);
        assert_eq!(capture_timeout["maximum"], 30_000);
        assert_eq!(capture_timeout["default"], 5_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_outcome(
        image: crate::capture::CapturedImage,
        backend: crate::capture::CaptureBackend,
        ms: u64,
    ) -> crate::capture::WindowCaptureOutcome {
        crate::capture::WindowCaptureOutcome {
            result: Ok(image),
            backend: Some(backend),
            timed_out: false,
            elapsed_ms: ms,
            attempts: vec![crate::capture::CaptureAttempt {
                backend,
                ms,
                outcome: crate::capture::CaptureAttemptOutcome::Ok,
                retake: false,
                detail: None,
            }],
        }
    }

    fn err_outcome(reason: &str, timed_out: bool, ms: u64) -> crate::capture::WindowCaptureOutcome {
        crate::capture::WindowCaptureOutcome {
            result: Err(anyhow::anyhow!("{reason}")),
            backend: None,
            timed_out,
            elapsed_ms: ms,
            attempts: vec![crate::capture::CaptureAttempt {
                backend: crate::capture::CaptureBackend::Screencapturekit,
                ms,
                outcome: if timed_out {
                    crate::capture::CaptureAttemptOutcome::Timeout
                } else {
                    crate::capture::CaptureAttemptOutcome::Error
                },
                retake: false,
                detail: Some(reason.into()),
            }],
        }
    }

    #[test]
    fn verified_capture_retakes_only_on_dimension_mismatch_within_budget() {
        use super::super::px_frame::PxFrameError;
        use crate::capture::{CaptureBackend, CapturedImage};
        use std::time::{Duration, Instant};
        use std::{cell::Cell, io::Cursor};

        let png = |w, h| {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(w, h)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let raw = |w: u32, h: u32| {
            CapturedImage::Rgba(cua_driver_core::image_utils::RgbaFrame {
                width: w,
                height: h,
                rgba: vec![0; (w * h * 4) as usize],
            })
        };
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        };
        let valid = CapturedImage::Png(png(4, 4));
        let budget = Instant::now() + Duration::from_secs(5);

        // Valid prefetch is reused with zero retake calls.
        for prefetched in [valid.clone(), raw(4, 4)] {
            let calls = Cell::new(0);
            let (frame, trace) = verified_capture(
                7,
                Some(ok_outcome(
                    prefetched.clone(),
                    CaptureBackend::Screencapturekit,
                    25,
                )),
                &bounds,
                budget,
                |_| {
                    calls.set(calls.get() + 1);
                    ok_outcome(valid.clone(), CaptureBackend::Screencapture, 10)
                },
            );
            assert_eq!(frame.unwrap(), (prefetched, 4, 4, 1.0));
            assert_eq!(calls.get(), 0);
            assert_eq!(trace.backend, Some(CaptureBackend::Screencapturekit));
            assert!(!trace.timed_out);
            assert_eq!(trace.attempts.len(), 1);
        }

        // Failed, timed-out, or undecodable prefetch is final: never run the chain twice.
        for (prefetched, expect_timeout) in [
            (err_outcome("prefetch failed", false, 40), false),
            (err_outcome("capture timed out", true, 5000), true),
            (
                ok_outcome(
                    CapturedImage::Png(vec![0]),
                    CaptureBackend::Screencapture,
                    15,
                ),
                false,
            ),
        ] {
            let calls = Cell::new(0);
            let (res, trace) = verified_capture(7, Some(prefetched), &bounds, budget, |_| {
                calls.set(calls.get() + 1);
                ok_outcome(valid.clone(), CaptureBackend::Screencapture, 10)
            });
            assert!(matches!(res, Err(PxFrameError::CaptureUnavailable { .. })));
            assert_eq!(calls.get(), 0);
            assert_eq!(trace.backend, None);
            assert_eq!(trace.timed_out, expect_timeout);
        }

        // Dimension mismatch triggers exactly one retake when budget remains.
        let calls = Cell::new(0);
        let (frame, trace) = verified_capture(
            7,
            Some(ok_outcome(raw(3, 4), CaptureBackend::Screencapturekit, 20)),
            &bounds,
            budget,
            |_| {
                calls.set(calls.get() + 1);
                ok_outcome(valid.clone(), CaptureBackend::Screencapture, 35)
            },
        );
        assert_eq!(frame.unwrap(), (valid.clone(), 4, 4, 1.0));
        assert_eq!(calls.get(), 1);
        assert_eq!(trace.backend, Some(CaptureBackend::Screencapture));
        assert_eq!(trace.elapsed_ms, 55);
        assert_eq!(trace.attempts.len(), 2);
        assert!(!trace.attempts[0].retake);
        assert!(trace.attempts[1].retake);

        // Persistent dimension mismatch stops after one retake and returns FrameMismatch.
        let calls = Cell::new(0);
        let (res, trace) = verified_capture(
            7,
            Some(ok_outcome(raw(3, 4), CaptureBackend::Screencapturekit, 20)),
            &bounds,
            budget,
            |_| {
                calls.set(calls.get() + 1);
                ok_outcome(raw(3, 4), CaptureBackend::Screencapturekit, 20)
            },
        );
        assert_eq!(
            res.unwrap_err(),
            PxFrameError::FrameMismatch {
                window_id: 7,
                bounds_width: 4.0,
                bounds_height: 4.0,
                capture_width: 3,
                capture_height: 4,
                scale_x: 0.75,
                scale_y: 1.0,
            }
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(trace.backend, None);
        assert!(!trace.timed_out);

        // Dimension mismatch with an expired deadline fails closed without retaking.
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        let calls = Cell::new(0);
        let (res, trace) = verified_capture(
            7,
            Some(ok_outcome(
                raw(3, 4),
                CaptureBackend::Screencapturekit,
                5000,
            )),
            &bounds,
            expired,
            |_| {
                calls.set(calls.get() + 1);
                ok_outcome(valid.clone(), CaptureBackend::Screencapturekit, 10)
            },
        );
        assert!(matches!(res, Err(PxFrameError::CaptureUnavailable { .. })));
        assert_eq!(calls.get(), 0);
        assert_eq!(trace.backend, None);
        assert!(trace.timed_out);

        // Without prefetch, capture runs once and returns its error on failure.
        let calls = Cell::new(0);
        let (res, trace) = verified_capture(7, None, &bounds, budget, |_| {
            calls.set(calls.get() + 1);
            err_outcome("fresh error", false, 12)
        });
        assert_eq!(
            res.unwrap_err(),
            PxFrameError::CaptureUnavailable {
                window_id: 7,
                reason: "fresh error".into(),
            }
        );
        assert_eq!(calls.get(), 1);
        assert!(!trace.timed_out);
    }

    #[test]
    fn timings_publish_on_success_timeout_and_trigger_slow_or_failure_logging() {
        use crate::capture::{CaptureAttempt, CaptureAttemptOutcome, CaptureBackend};

        let ok_timings = WindowStateTimings {
            preflight: 2,
            ax_launch_wait: 0,
            ax_walk: 40,
            capture_total: 120,
            capture_attempts: vec![CaptureAttempt {
                backend: CaptureBackend::Screencapturekit,
                ms: 120,
                outcome: CaptureAttemptOutcome::Ok,
                retake: false,
                detail: None,
            }],
            encode: 8,
            total: 140,
        };
        assert!(!should_log_window_state_timings(&ok_timings));

        let mut ok_payload = serde_json::json!({});
        publish_capture_timings(
            &mut ok_payload,
            &ok_timings,
            Some(CaptureBackend::Screencapturekit),
            true,
            false,
        );
        assert_eq!(ok_payload["capture_backend"], "screencapturekit");
        assert_eq!(ok_payload["capture_timed_out"], false);
        assert_eq!(ok_payload["timings_ms"]["preflight"], 2);
        assert_eq!(ok_payload["timings_ms"]["ax_launch_wait"], 0);
        assert_eq!(ok_payload["timings_ms"]["ax_walk"], 40);
        assert_eq!(ok_payload["timings_ms"]["capture_total"], 120);
        assert_eq!(ok_payload["timings_ms"]["encode"], 8);
        assert_eq!(ok_payload["timings_ms"]["total"], 140);
        assert_eq!(
            ok_payload["timings_ms"]["capture_attempts"][0]["outcome"],
            "ok"
        );

        let timeout_timings = WindowStateTimings {
            preflight: 1,
            ax_launch_wait: 15,
            ax_walk: 30,
            capture_total: 5000,
            capture_attempts: vec![
                CaptureAttempt {
                    backend: CaptureBackend::Screencapturekit,
                    ms: 5000,
                    outcome: CaptureAttemptOutcome::Timeout,
                    retake: false,
                    detail: Some("timed out".into()),
                },
                CaptureAttempt {
                    backend: CaptureBackend::Screencapture,
                    ms: 0,
                    outcome: CaptureAttemptOutcome::SkippedBudget,
                    retake: false,
                    detail: Some("capture deadline expired".into()),
                },
            ],
            encode: 0,
            total: 5010,
        };
        assert!(should_log_window_state_timings(&timeout_timings));

        let mut fail_payload = serde_json::json!({
            "screenshot_frame_valid": false,
            "screenshot_error": super::super::px_frame::error_structured(
                &super::super::px_frame::PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "timed out".into(),
                }
            )
        });
        publish_capture_timings(&mut fail_payload, &timeout_timings, None, true, true);
        assert_eq!(fail_payload["screenshot_frame_valid"], false);
        assert_eq!(
            fail_payload["screenshot_error"]["code"],
            "px_capture_unavailable"
        );
        assert_eq!(fail_payload["capture_timed_out"], true);
        assert!(fail_payload.get("capture_backend").is_none());
        assert_eq!(fail_payload["timings_ms"]["capture_total"], 5000);

        // Even a fast call logs when a backend attempt did not succeed.
        let fallback_ok = WindowStateTimings {
            capture_attempts: vec![
                CaptureAttempt {
                    backend: CaptureBackend::Screencapturekit,
                    ms: 10,
                    outcome: CaptureAttemptOutcome::Error,
                    retake: false,
                    detail: Some("unavailable".into()),
                },
                CaptureAttempt {
                    backend: CaptureBackend::Screencapture,
                    ms: 80,
                    outcome: CaptureAttemptOutcome::Ok,
                    retake: false,
                    detail: None,
                },
            ],
            total: 100,
            ..Default::default()
        };
        assert!(should_log_window_state_timings(&fallback_ok));
    }

    #[test]
    fn default_view_preserves_timings_and_timeout_metadata_on_tree_only_reply() {
        use cua_driver_core::window_state_view::{self, ViewContext, ViewKey, ViewOptions};

        let opts = ViewOptions::from_args(&json!({})).expect("default view options");
        let ctx = ViewContext {
            pid: 42,
            window_id: 7,
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            focus_probe: None,
        };
        let mut content = vec![Content::text(
            "window_id=7 pid=42 elements=1\n\n- [0] AXButton \"OK\"",
        )];
        let mut structured = json!({
            "window_id": 7,
            "pid": 42,
            "element_count": 1,
            "tree_markdown": "- [0] AXButton \"OK\"",
            "elements": [],
            "screenshot_frame_valid": false,
            "screenshot_error": super::super::px_frame::error_structured(
                &super::super::px_frame::PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "window 7 capture failed: capture deadline expired".into(),
                }
            ),
            "_note": "trimmed by default",
        });
        let timings = WindowStateTimings {
            preflight: 1,
            ax_launch_wait: 0,
            ax_walk: 20,
            capture_total: 5000,
            capture_attempts: vec![],
            encode: 0,
            total: 5005,
        };
        publish_capture_timings(&mut structured, &timings, None, true, true);
        window_state_view::apply(&opts, &ctx, &mut content, &mut structured);

        assert!(structured.get("_note").is_none());
        assert_eq!(structured["capture_timed_out"], true);
        assert_eq!(structured["timings_ms"]["capture_total"], 5000);
        assert_eq!(
            structured["screenshot_error"]["code"],
            "px_capture_unavailable"
        );
        assert_eq!(structured["tree_markdown"], "- [0] AXButton \"OK\"");
        assert!(content
            .iter()
            .all(|part| matches!(part, Content::Text { .. })));
    }

    #[test]
    fn failed_capture_keeps_tree_valid_emits_notice_and_records_capture_failed() {
        use super::super::px_frame::{self, PxFrameError};
        use crate::ax::snapshot::AxSnapshot;
        use cua_driver_core::{
            element_token::format_snapshot_id,
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };

        // Keep screenshot_error_code aligned with px_frame::error_structured for every variant.
        for error in [
            PxFrameError::WindowNotFound { window_id: 7 },
            PxFrameError::CaptureUnavailable {
                window_id: 7,
                reason: "timed out".into(),
            },
            PxFrameError::FrameMismatch {
                window_id: 7,
                bounds_width: 100.0,
                bounds_height: 100.0,
                capture_width: 50,
                capture_height: 100,
                scale_x: 0.5,
                scale_y: 1.0,
            },
        ] {
            assert_eq!(
                px_frame::error_structured(&error)["code"],
                screenshot_error_code(&error)
            );
        }

        // Omitted or present screenshot does not append the unavailable notice.
        let mut omitted_content = vec![Content::text(
            "window_id=7 pid=42 elements=1\n\n- [0] AXButton \"OK\"",
        )];
        append_screenshot_unavailable_note(&mut omitted_content, false, false, None, false);
        append_screenshot_unavailable_note(&mut omitted_content, true, true, None, false);
        assert_eq!(omitted_content.len(), 1);
        assert_eq!(
            snapshot_frame_input(Some(2.0), Some((800.0, 600.0)), None, false),
            SnapshotFrameInput::Captured {
                scale: 2.0,
                window_size: Some((800.0, 600.0)),
            }
        );
        assert_eq!(
            snapshot_frame_input(None, Some((800.0, 600.0)), None, false),
            SnapshotFrameInput::Omitted {
                window_size: Some((800.0, 600.0)),
            }
        );

        let state = ToolState::new(false, false, None);
        // Seed a prior captured frame at the same logical size to verify a failed
        // capture does not carry it over.
        state.snapshots.publish_sized_for_session(
            42,
            7,
            AxSnapshot::from_nodes(&[]),
            Some("s1"),
            Some(2.0),
            Some((800.0, 600.0)),
        );

        for (timed_out, error, expected_code) in [
            (
                true,
                PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "capture deadline expired".into(),
                },
                "px_capture_unavailable",
            ),
            (
                false,
                PxFrameError::FrameMismatch {
                    window_id: 7,
                    bounds_width: 800.0,
                    bounds_height: 600.0,
                    capture_width: 400,
                    capture_height: 600,
                    scale_x: 0.5,
                    scale_y: 1.0,
                },
                "px_frame_mismatch",
            ),
        ] {
            let view = WindowView {
                options: ViewOptions::from_args(&json!({})).expect("default view options"),
                key: ViewKey {
                    query: None,
                    max_elements: 250,
                    max_depth: Some(25),
                },
                observation_only: false,
                display_only: false,
            };
            let mut content = vec![Content::text(
                "window_id=7 pid=42 elements=1\n\n- [0] AXButton \"OK\"",
            )];
            append_screenshot_unavailable_note(&mut content, true, false, Some(&error), timed_out);
            let frame_input = snapshot_frame_input(None, None, Some(&error), timed_out);
            let update = view.snapshot(
                &state.snapshots,
                (42, 7),
                Some("s1"),
                Some(AxSnapshot::from_nodes(&[])),
                frame_input,
            );
            let sid = update.id.expect("snapshot recorded");
            let mut structured = json!({
                "window_id": 7,
                "pid": 42,
                "element_count": 1,
                "tree_markdown": "- [0] AXButton \"OK\"",
                "elements": [],
                "snapshot_id": format_snapshot_id(sid),
            });
            update.append(&mut content, &mut structured);
            apply_screenshot_frame_error(&mut structured, &error);
            publish_capture_timings(
                &mut structured,
                &WindowStateTimings::default(),
                None,
                true,
                timed_out,
            );

            let result = view.finish(42, 7, content, structured, None, None);
            assert_ne!(result.is_error, Some(true));
            let body = result.structured_content.expect("structured content");
            assert_eq!(body["screenshot_frame_valid"], false);
            assert_eq!(body["screenshot_error"]["code"], expected_code);
            assert_eq!(body["capture_timed_out"], timed_out);

            let combined_text: String = result
                .content
                .iter()
                .filter_map(|part| match part {
                    Content::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                combined_text.contains("- [0] AXButton \"OK\""),
                "{combined_text}"
            );
            let expected_notice = format!(
                "Screenshot unavailable ({expected_code}, capture_timed_out={timed_out}); \
                 accessibility tree is valid, pixel actions require a fresh screenshot."
            );
            assert!(combined_text.contains(&expected_notice), "{combined_text}");

            let refusal = state
                .snapshots
                .screenshot_context(42, Some(7), Some("s1"))
                .expect_err("failed capture must retire pixel frame");
            let refusal_body = refusal.structured_content.expect("refusal structured");
            assert_eq!(refusal_body["code"], "screenshot_context_missing");
            assert_eq!(refusal_body["effect"], "refused");
            assert_eq!(refusal_body["reason"], "capture_failed");
            assert_eq!(refusal_body["capture_error_code"], expected_code);
            assert_eq!(refusal_body["capture_timed_out"], timed_out);
        }
    }

    #[tokio::test]
    async fn capture_task_join_error_populates_screenshot_error_and_capture_failed() {
        use super::super::px_frame::PxFrameError;
        use crate::ax::snapshot::AxSnapshot;
        use cua_driver_core::{
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };

        let join_res = tokio::task::spawn_blocking(|| -> CaptureTaskOutput {
            panic!("simulated screenshot worker panic");
        })
        .await;
        let (res, trace, encode_ms) = unwrap_capture_task(7, join_res);
        assert_eq!(encode_ms, 0);
        assert!(trace.backend.is_none());
        assert!(!trace.timed_out);
        let error = res.err().expect("join error must map to PxFrameError");
        assert!(
            matches!(
                &error,
                PxFrameError::CaptureUnavailable { window_id: 7, reason }
                    if reason.contains("screenshot task failed")
            ),
            "unexpected error: {error:?}"
        );

        let mut structured = json!({});
        apply_screenshot_frame_error(&mut structured, &error);
        assert_eq!(structured["screenshot_frame_valid"], false);
        assert_eq!(
            structured["screenshot_error"]["code"],
            "px_capture_unavailable"
        );

        let state = ToolState::new(false, false, None);
        let view = WindowView {
            options: ViewOptions::from_args(&json!({})).expect("default view options"),
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            observation_only: false,
            display_only: false,
        };
        view.snapshot(
            &state.snapshots,
            (42, 7),
            Some("s1"),
            Some(AxSnapshot::from_nodes(&[])),
            snapshot_frame_input(None, None, Some(&error), trace.timed_out),
        );
        let refusal = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("join error must record CaptureFailed");
        let body = refusal.structured_content.expect("refusal structured");
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "capture_failed");
        assert_eq!(body["capture_error_code"], "px_capture_unavailable");
        assert_eq!(body["capture_timed_out"], false);
    }

    #[test]
    fn screenshot_only_failure_retires_stale_frame_and_preserves_semantic_tokens() {
        use super::super::px_frame::PxFrameError;
        use crate::ax::snapshot::AxSnapshot;
        use cua_driver_core::{
            element_token::{token_for, ResolvedElement},
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };

        // Only CaptureUnavailable propagates timed_out = true into SnapshotFrameInput::Failed.
        assert_eq!(
            snapshot_frame_input(
                None,
                None,
                Some(&PxFrameError::WindowNotFound { window_id: 7 }),
                true,
            ),
            SnapshotFrameInput::Failed {
                code: "px_window_not_found".into(),
                timed_out: false,
            }
        );
        assert_eq!(
            snapshot_frame_input(
                None,
                None,
                Some(&PxFrameError::FrameMismatch {
                    window_id: 7,
                    bounds_width: 800.0,
                    bounds_height: 600.0,
                    capture_width: 400,
                    capture_height: 600,
                    scale_x: 0.5,
                    scale_y: 1.0,
                }),
                true,
            ),
            SnapshotFrameInput::Failed {
                code: "px_frame_mismatch".into(),
                timed_out: false,
            }
        );
        assert_eq!(
            snapshot_frame_input(
                None,
                None,
                Some(&PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "capture deadline expired".into(),
                }),
                true,
            ),
            SnapshotFrameInput::Failed {
                code: "px_capture_unavailable".into(),
                timed_out: true,
            }
        );

        let make_view = |observation_only: bool| WindowView {
            options: ViewOptions::from_args(&json!({"include_accessibility_tree": false}))
                .expect("screenshot-only view options"),
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            observation_only,
            display_only: false,
        };

        let state = ToolState::new(false, false, None);
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let (sid, _) = state
            .snapshots
            .publish_sized_for_session(
                42,
                7,
                AxSnapshot::from_nodes(&nodes),
                Some("s1"),
                Some(2.0),
                Some((800.0, 600.0)),
            )
            .expect("publish s1 snapshot");
        state.snapshots.publish_sized_for_session(
            42,
            7,
            AxSnapshot::from_nodes(&nodes),
            Some("s2"),
            Some(2.0),
            Some((800.0, 600.0)),
        );

        let unavailable = PxFrameError::CaptureUnavailable {
            window_id: 7,
            reason: "capture deadline expired".into(),
        };

        // observation_only stays a no-op and keeps s1's captured frame intact.
        let obs_update = record_screenshot_only_failure(
            &make_view(true),
            &state.snapshots,
            (42, 7),
            Some("s1"),
            &unavailable,
            true,
        );
        assert!(
            obs_update.id.is_none() && !obs_update.refreshed && obs_update.invalidated.is_empty()
        );
        assert_eq!(
            state
                .snapshots
                .screenshot_context(42, Some(7), Some("s1"))
                .expect("observation_only must keep prior frame")
                .scale,
            2.0
        );

        // Normal screenshot-only failure retires s1's stale frame in place while
        // keeping its semantic element tokens valid and leaving s2 untouched.
        let update = record_screenshot_only_failure(
            &make_view(false),
            &state.snapshots,
            (42, 7),
            Some("s1"),
            &unavailable,
            true,
        );
        assert!(update.id.is_none() && !update.refreshed && update.invalidated.is_empty());
        let refusal = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("screenshot-only failure must retire stale frame");
        let body = refusal.structured_content.expect("refusal structured");
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["effect"], "refused");
        assert_eq!(body["reason"], "capture_failed");
        assert_eq!(body["capture_error_code"], "px_capture_unavailable");
        assert_eq!(body["capture_timed_out"], true);
        assert!(matches!(
            state
                .snapshots
                .resolve(
                    42,
                    &json!({ "element_token": token_for(sid, 0), "_session_id": "s1" }),
                )
                .expect("semantic token must remain valid"),
            ResolvedElement::Element {
                window_id: 7,
                element_index: 0,
                ..
            }
        ));
        assert_eq!(
            state
                .snapshots
                .screenshot_context(42, Some(7), Some("s2"))
                .expect("other session frame stays intact")
                .scale,
            2.0
        );

        // WindowNotFound after a timed-out prefetch never suggests bumping capture_timeout_ms.
        record_screenshot_only_failure(
            &make_view(false),
            &state.snapshots,
            (42, 7),
            Some("s1"),
            &PxFrameError::WindowNotFound { window_id: 7 },
            true,
        );
        let gone = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("window_not_found keeps frame missing");
        let gone_body = gone.structured_content.expect("refusal structured");
        assert_eq!(gone_body["reason"], "capture_failed");
        assert_eq!(gone_body["capture_error_code"], "px_window_not_found");
        assert_eq!(gone_body["capture_timed_out"], false);
        let gone_text: String = gone
            .content
            .iter()
            .filter_map(|part| match part {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!gone_text.contains("capture_timeout_ms"), "{gone_text}");
    }

    #[test]
    fn a_capture_is_prefetched_only_when_a_tree_walk_can_overlap_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(prefetch_capture(true, false, || 1).is_none());
            assert!(prefetch_capture(false, true, || 1).is_none());
            assert!(prefetch_capture(false, false, || 1).is_none());
            let handle = prefetch_capture(true, true, || 7).expect("prefetched");
            assert_eq!(handle.await.unwrap(), 7);
        });
    }

    /// Each side waits for the other to have started. They can only both
    /// finish if the capture is running while the walk runs; a capture that
    /// follows the walk would leave both waiting out the timeout.
    #[test]
    fn a_prefetched_capture_overlaps_the_tree_walk() {
        use std::sync::mpsc;
        use std::time::Duration;
        const LIMIT: Duration = Duration::from_secs(10);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (capture_started, capture_seen) = mpsc::channel::<()>();
        let (walk_started, walk_seen) = mpsc::channel::<()>();
        let (capture_ok, walk_ok) = rt.block_on(async {
            let capture = prefetch_capture(true, true, move || {
                capture_started.send(()).unwrap();
                walk_seen.recv_timeout(LIMIT).is_ok()
            })
            .unwrap();
            let walk = tokio::task::spawn_blocking(move || {
                walk_started.send(()).unwrap();
                capture_seen.recv_timeout(LIMIT).is_ok()
            })
            .await
            .unwrap();
            (capture.await.unwrap(), walk)
        });
        assert!(capture_ok, "the capture never saw the walk start");
        assert!(walk_ok, "the walk never saw the capture start");
    }

    #[test]
    fn only_off_space_chromium_windows_get_the_staleness_note() {
        assert!(off_space_staleness_note(Some(false), true, false).is_some());
        assert!(off_space_staleness_note(Some(false), false, false).is_none());
        assert!(off_space_staleness_note(Some(true), true, false).is_none());
        assert!(off_space_staleness_note(None, true, false).is_none());
    }

    #[test]
    fn only_a_tree_read_of_a_pending_web_app_gets_the_page_tree_note() {
        let note = web_content_pending_note(true, true).unwrap();
        assert!(note.contains("--force-renderer-accessibility"));
        assert!(note.contains("checks again on every read"));
        assert!(web_content_pending_note(false, true).is_none());
        assert!(web_content_pending_note(true, false).is_none());
    }

    #[test]
    fn an_off_space_own_renderer_window_gets_a_pixels_only_note() {
        let note = off_space_staleness_note(Some(false), false, true).unwrap();
        assert!(note.contains("accessibility tree is the better signal but can lag too"));
        assert!(off_space_staleness_note(Some(true), false, true).is_none());
        assert!(off_space_staleness_note(Some(false), true, true)
            .unwrap()
            .contains("Chromium"));
    }

    /// WeChat 4 bundles ANGLE and no Qt; TextEdit bundles nothing.
    #[test]
    fn bundled_angle_electron_cef_or_qt_marks_an_own_renderer() {
        let wechat = [
            "andromeda.framework",
            "libEGL.dylib",
            "libGLESv2.dylib",
            "owl.framework",
        ];
        assert!(bundles_own_renderer(wechat));
        assert!(bundles_own_renderer(["Electron Framework.framework"]));
        assert!(bundles_own_renderer([
            "QtGui.framework",
            "QtCore.framework"
        ]));
        assert!(!bundles_own_renderer(["Sparkle.framework"]));
        assert!(!bundles_own_renderer(std::iter::empty()));
    }
    use crate::ax::tree::AXNode;
    use serde_json::json;

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = Arc::new(ToolState::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Window);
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

    #[tokio::test]
    async fn invalid_capture_timeout_ms_returns_invalid_arguments() {
        let tool = Arc::new(ToolState::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Window);
        for bad in [json!(499), json!(30_001), json!("5000")] {
            let result = tool
                .invoke(json!({"pid": 42, "window_id": 7, "capture_timeout_ms": bad}))
                .await;
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.expect("structured error");
            assert_eq!(structured["code"], "invalid_arguments");
        }
    }

    fn project(nodes: &[crate::ax::tree::AXNode], snapshot: Option<u32>) -> Projection<'static> {
        Projection::new(
            nodes.iter().map(crate::ax::tree::AXNode::row),
            snapshot,
            None,
            "",
        )
    }

    fn node(
        idx: Option<usize>,
        role: &str,
        title: Option<&str>,
        depth: usize,
        parent: Option<usize>,
        frame: Option<[f64; 4]>,
        actions: Vec<String>,
    ) -> AXNode {
        AXNode {
            element_index: idx,
            role: role.into(),
            title: title.map(|s| s.to_string()),
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions,
            custom_actions: vec![],
            element_ptr: 0,
            depth,
            parent_element_index: parent,
            frame,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    #[test]
    fn elements_match_indexed_node_count() {
        // Mix of indexed + non-indexed nodes; only indexed should surface.
        let nodes = vec![
            node(
                Some(0),
                "AXWindow",
                Some("Doc"),
                0,
                None,
                Some([0.0, 0.0, 800.0, 600.0]),
                vec![],
            ),
            node(None, "AXStaticText", Some("hint"), 1, Some(0), None, vec![]),
            node(
                Some(1),
                "AXButton",
                Some("OK"),
                1,
                Some(0),
                Some([10.0, 20.0, 60.0, 24.0]),
                vec![],
            ),
            node(
                Some(2),
                "AXButton",
                Some("Cancel"),
                1,
                Some(0),
                Some([80.0, 20.0, 60.0, 24.0]),
                vec![],
            ),
        ];
        let elements = project(&nodes, None).elements;
        assert_eq!(
            elements.len(),
            3,
            "non-actionable rows must be filtered out"
        );
        let indices: Vec<u64> = elements
            .iter()
            .map(|e| e["element_index"].as_u64().unwrap())
            .collect();
        assert_eq!(
            indices,
            vec![0, 1, 2],
            "ordering must match DFS / element_index assignment"
        );
    }

    #[test]
    fn display_only_rows_are_observations_without_action_handles() {
        // #2958 / #4526: a label-less static text whose content lives in
        // AXValue is not addressable, so it stays out of `elements` and is
        // published as an observation instead.
        let mut text = node(None, "AXStaticText", None, 1, Some(0), None, vec![]);
        text.value = Some("\u{200e}6".into());
        text.frame = Some([10.0, 20.0, 30.0, 40.0]);
        let mut sheet = node(None, "AXSheet", None, 1, Some(0), None, vec![]);
        sheet.title = None;
        let nodes = vec![
            node(Some(0), "AXGroup", Some("Form"), 0, None, None, vec![]),
            text,
            sheet,
            node(Some(1), "AXButton", Some("OK"), 1, Some(0), None, vec![]),
        ];

        let elements = project(&nodes, Some(3)).elements;
        assert_eq!(elements.len(), 2);
        assert!(elements.iter().all(|e| e.get("display_only").is_none()));

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(
            observations.len(),
            1,
            "a text-less sheet row is not an observation"
        );
        let wire = serde_json::to_value(&observations[0]).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "role": "AXStaticText",
                "depth": 1,
                "label": "\u{200e}6",
                "value": "\u{200e}6",
                "frame": {"x": 10.0, "y": 20.0, "w": 30.0, "h": 40.0},
                "parent_index": 0
            })
        );
    }

    #[test]
    fn actionless_axlink_publishes_token_and_metadata_without_enabled_false() {
        let mut inline_link = node(
            Some(0),
            "AXLink",
            Some("Manage Hide My Email..."),
            2,
            None,
            Some([100.0, 200.0, 160.0, 16.0]),
            vec![],
        );
        inline_link.description = Some("Opens Hide My Email".into());
        inline_link.url =
            Some("x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane".into());
        inline_link.enabled = None;

        let mut disabled_link = node(
            Some(1),
            "AXLink",
            Some("Disabled Link"),
            2,
            None,
            Some([100.0, 230.0, 120.0, 16.0]),
            vec!["AXPress".into()],
        );
        disabled_link.enabled = Some(false);

        let zero_size_link = node(None, "AXLink", Some("Hidden Link"), 2, None, None, vec![]);

        let nodes = vec![inline_link, disabled_link, zero_size_link];
        let elements = project(&nodes, Some(5)).elements;
        assert_eq!(elements.len(), 2);
        assert!(elements[0]["element_token"].as_str().is_some());
        assert_eq!(elements[0]["role"], "AXLink");
        assert_eq!(elements[0]["title"], "Manage Hide My Email...");
        assert_eq!(elements[0]["description"], "Opens Hide My Email");
        assert_eq!(elements[0]["label"], "Manage Hide My Email...");
        assert_eq!(
            elements[0]["url"],
            "x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane"
        );
        assert!(elements[0].get("enabled").is_none());
        assert_eq!(elements[1]["enabled"], false);
        assert_eq!(elements[1]["actions"], serde_json::json!(["AXPress"]));

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].label.as_deref(), Some("Hidden Link"));
    }

    #[test]
    fn rows_carry_their_ax_identifier_as_automation_id() {
        // Two labels that read alike apart from their text: the identifier
        // tells a caller which one is the staff id.
        let mut caption = node(
            None,
            "AXStaticText",
            Some("Agent:"),
            1,
            Some(0),
            None,
            vec![],
        );
        caption.identifier = Some(String::new());
        let mut agent = node(
            None,
            "AXStaticText",
            Some("RP-20417"),
            1,
            Some(0),
            None,
            vec![],
        );
        agent.identifier = Some("lblAgent".into());
        let mut field = node(
            Some(0),
            "AXTextField",
            Some("Return"),
            1,
            None,
            None,
            vec![],
        );
        field.identifier = Some("dtReturn".into());
        let nodes = vec![field, caption, agent];

        let elements = project(&nodes, Some(3)).elements;
        assert_eq!(elements[0]["automation_id"], "dtReturn");

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(
            observations[0].automation_id, None,
            "an empty identifier is absent"
        );
        assert_eq!(observations[1].automation_id.as_deref(), Some("lblAgent"));
        assert_eq!(
            serde_json::to_value(&observations[1]).unwrap()["automation_id"],
            "lblAgent"
        );
    }

    #[test]
    fn elements_shape_carries_role_label_frame_parent_depth() {
        let nodes = vec![node(
            Some(7),
            "AXButton",
            Some("Go"),
            3,
            Some(2),
            Some([1.5, 2.5, 33.0, 44.0]),
            vec![],
        )];
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["element_index"], 7);
        assert_eq!(entry["role"], "AXButton");
        assert_eq!(entry["label"], "Go");
        assert_eq!(entry["depth"], 3);
        assert_eq!(entry["parent_index"], 2);
        let frame = &entry["frame"];
        assert_eq!(frame["x"], 1.5);
        assert_eq!(frame["y"], 2.5);
        assert_eq!(frame["w"], 33.0);
        assert_eq!(frame["h"], 44.0);
    }

    #[test]
    fn non_finite_frames_and_ranges_are_omitted_so_contract_validation_succeeds() {
        let mut bad_element = node(
            Some(0),
            "AXTextArea",
            Some("Body"),
            1,
            None,
            Some([f64::NAN, 10.0, 200.0, 40.0]),
            vec![],
        );
        bad_element.min_value = Some(0.0);
        bad_element.max_value = Some(f64::INFINITY);

        let mut bad_observation = node(
            None,
            "AXStaticText",
            Some("Heading"),
            1,
            Some(0),
            Some([10.0, f64::INFINITY, 120.0, 24.0]),
            vec![],
        );
        bad_observation.value = Some("Heading".into());

        let valid_element = node(
            Some(1),
            "AXButton",
            Some("Save"),
            1,
            None,
            Some([-1200.0, 40.0, 80.0, 28.0]),
            vec![],
        );

        let nodes = vec![bad_element, bad_observation, valid_element];
        let elements = project(&nodes, Some(7)).elements;
        assert!(elements[0].get("frame").is_none());
        assert!(elements[0].get("min").is_none());
        assert!(elements[0].get("max").is_none());
        assert_eq!(
            elements[1]["frame"],
            serde_json::json!({ "x": -1200.0, "y": 40.0, "w": 80.0, "h": 28.0 })
        );

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(observations.len(), 1);
        assert!(observations[0].frame.is_none());

        let mut structured = serde_json::json!({
            "window_id": 456,
            "pid": 123,
            "element_count": elements.len(),
            "total_element_count": elements.len(),
            "returned_element_count": elements.len(),
            "elements_complete": false,
            "tree_markdown": "",
            "elements": elements,
        });
        cua_driver_core::element_query::publish_observations(&mut structured, observations, None);
        assert_eq!(
            cua_driver_contract::validate_success_output("get_window_state", structured),
            Ok(true),
            "omitting non-finite frames must pass get_window_state output validation"
        );
    }

    #[test]
    fn elements_surface_value_separately_from_label() {
        // A field with BOTH a title and a value (e.g. WhatsApp's "Compose
        // message" box holding typed text): label is the title, but the typed
        // value must ALSO be exposed so the caller can verify what landed.
        let mut nodes = vec![node(
            Some(0),
            "AXTextArea",
            Some("Compose message"),
            1,
            None,
            None,
            vec![],
        )];
        nodes[0].value = Some("i love u".into());
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["label"], "Compose message", "label stays the title");
        assert_eq!(
            entry["value"], "i love u",
            "value must be surfaced separately"
        );
    }

    #[test]
    fn elements_surface_control_state_fields() {
        // A slider whose AXValue is a CFNumber: `value` comes from the
        // coerced value_state, alongside value_description, min/max,
        // enabled, and selected.
        let mut nodes = vec![node(
            Some(0),
            "AXSlider",
            Some("Stationary noise suppression"),
            1,
            None,
            None,
            vec![],
        )];
        nodes[0].value_state = Some("8".into());
        nodes[0].value_description = Some("8 dB".into());
        nodes[0].min_value = Some(2.0);
        nodes[0].max_value = Some(8.0);
        nodes[0].enabled = Some(true);
        nodes[0].selected = Some(false);
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(
            entry["value"], "8",
            "numeric AXValue surfaces via value_state"
        );
        assert_eq!(entry["value_description"], "8 dB");
        assert_eq!(entry["min"], 2.0);
        assert_eq!(entry["max"], 8.0);
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_publish_a_disabled_control() {
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("Reset"),
            1,
            None,
            Some([10.0, 20.0, 16.0, 16.0]),
            vec!["AXPress".into()],
        )];
        nodes[0].enabled = Some(false);
        let elements = project(&nodes, Some(3)).elements;
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["label"], "Reset");
        assert_eq!(elements[0]["enabled"], false);
        assert_eq!(elements[0]["element_token"], "s00000003:0");
        assert!(elements[0]["frame"].is_object());
    }

    #[test]
    fn elements_surface_inherited_web_content_trust_marker() {
        let mut nodes = vec![node(
            Some(0),
            "AXButton",
            Some("Renderer button"),
            2,
            None,
            None,
            vec![],
        )];
        nodes[0].in_web_content = true;
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["in_web_content"], true);
    }

    #[test]
    fn checkbox_value_state_normalizes_to_selected() {
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("I agree"),
            0,
            None,
            None,
            vec![],
        )];
        nodes[0].value_state = Some("0".into());
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_control_state_fields_omitted_when_absent() {
        // Stock behaviour is unchanged for elements without control state.
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let entry = &project(&nodes, None).elements[0];
        for key in [
            "value_description",
            "min",
            "max",
            "enabled",
            "selected",
            "url",
        ] {
            assert!(entry.get(key).is_none(), "{key} must be omitted");
        }
    }

    #[test]
    fn search_field_identities_survive_protocol_conformance() {
        let mut search = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
        search.title = Some("  Search title  ".into());
        search.description = Some("\nSearch description\t".into());
        search.placeholder = Some("  Search chatrooms, participants\n".into());
        search.subrole = Some("\tAXSearchField  ".into());
        search.value = Some("Search-like AXValue".into());
        search.value_state = search.value.clone();

        let entry = search.row().element(None).unwrap();
        let wire = cua_driver_core::mcp_result::conforming_tool_result(
            "get_window_state",
            serde_json::json!({
                "content": [],
                "isError": false,
                "structuredContent": {
                    "pid": 7,
                    "window_id": 9,
                    "elements": [entry],
                }
            }),
        );
        assert_eq!(wire["isError"], false, "{wire}");
        let element = &wire["structuredContent"]["elements"][0];
        assert_eq!(element["title"], "Search title");
        assert_eq!(element["description"], "Search description");
        assert_eq!(element["placeholder"], "Search chatrooms, participants");
        assert_eq!(element["subrole"], "AXSearchField");
        assert_eq!(element["value"], "Search-like AXValue");
    }

    #[test]
    fn search_field_names_and_send_guard_negatives_keep_distinct_identities() {
        let placeholder_only = {
            let mut field = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
            field.placeholder = Some(" Search chatrooms, participants ".into());
            field.row().element(None).unwrap()
        };
        assert_eq!(
            placeholder_only["placeholder"],
            "Search chatrooms, participants"
        );
        assert!(placeholder_only.get("title").is_none());
        assert!(placeholder_only.get("description").is_none());
        assert!(placeholder_only.get("subrole").is_none());

        let subrole_only = {
            let mut field = node(Some(1), "AXTextField", None, 1, None, None, vec![]);
            field.subrole = Some(" AXSearchField ".into());
            field.row().element(None).unwrap()
        };
        assert_eq!(subrole_only["subrole"], "AXSearchField");
        assert!(subrole_only.get("placeholder").is_none());

        let composer = {
            let mut field = node(
                Some(2),
                "AXTextArea",
                Some("Enter public message"),
                1,
                None,
                None,
                vec![],
            );
            field.placeholder = Some(" Message ".into());
            field.value = Some("Search chatrooms, participants".into());
            field.value_state = field.value.clone();
            field.row().element(None).unwrap()
        };
        assert_eq!(composer["label"], "Enter public message");
        assert_eq!(composer["title"], "Enter public message");
        assert_eq!(composer["placeholder"], "Message");
        assert_eq!(composer["value"], "Search chatrooms, participants");
        assert!(composer.get("subrole").is_none());

        let unnamed = {
            let mut field = node(Some(3), "AXTextField", None, 1, None, None, vec![]);
            field.value = Some("Search chatrooms, participants".into());
            field.value_state = field.value.clone();
            field.row().element(None).unwrap()
        };
        assert_eq!(unnamed["label"], "Search chatrooms, participants");
        assert_eq!(unnamed["value"], "Search chatrooms, participants");
        for key in ["title", "description", "placeholder", "subrole"] {
            assert!(
                unnamed.get(key).is_none(),
                "{key} must not come from AXValue"
            );
        }

        let send_button = node(
            Some(4),
            "AXButton",
            Some("Send"),
            1,
            None,
            Some([600.0, 800.0, 44.0, 32.0]),
            vec!["AXPress".into()],
        )
        .row()
        .element(None)
        .unwrap();
        assert_eq!(send_button["role"], "AXButton");
        assert_eq!(send_button["title"], "Send");
        assert_eq!(
            send_button["frame"],
            serde_json::json!({"x":600.0,"y":800.0,"w":44.0,"h":32.0})
        );
        for key in ["description", "placeholder", "subrole"] {
            assert!(send_button.get(key).is_none());
        }
    }

    #[test]
    fn elements_omit_degenerate_min_max_range() {
        // WebKit reports AXMinValue/AXMaxValue as 0.0/0.0 on non-range
        // controls (checkboxes, radios) — a degenerate range is omitted.
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("On"),
            0,
            None,
            None,
            vec![],
        )];
        nodes[0].min_value = Some(0.0);
        nodes[0].max_value = Some(0.0);
        let entry = &project(&nodes, None).elements[0];
        assert!(entry.get("min").is_none(), "degenerate min must be omitted");
        assert!(entry.get("max").is_none(), "degenerate max must be omitted");
    }

    #[test]
    fn elements_value_state_falls_back_to_string_value() {
        // String-valued elements keep their `value` even with no value_state.
        let mut nodes = vec![node(Some(0), "AXComboBox", None, 0, None, None, vec![])];
        nodes[0].value = Some("Search".into());
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["value"], "Search");
    }

    #[test]
    fn elements_omit_empty_value() {
        // An empty AXValue must not emit a `value` field (matches the other
        // optional fields' omit-when-absent contract).
        let mut nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        nodes[0].value = Some(String::new());
        let entry = &project(&nodes, None).elements[0];
        assert!(entry.get("value").is_none(), "empty value must be omitted");
    }

    #[test]
    fn elements_report_placeholder_apart_from_the_value() {
        // #3786: an empty field's hint is its own field, never its `value`.
        let mut nodes = vec![
            node(Some(0), "AXTextField", None, 0, None, None, vec![]),
            node(Some(1), "AXTextField", None, 0, None, None, vec![]),
        ];
        nodes[0].placeholder = Some("Type here…".into());
        nodes[1].value = Some("hello".into());
        let elements = project(&nodes, None).elements;
        assert!(
            elements[0].get("value").is_none(),
            "an empty field has no value"
        );
        assert_eq!(elements[0]["placeholder"], "Type here…");
        assert_eq!(
            elements[0]["label"], "Type here…",
            "the hint still names it"
        );
        assert_eq!(elements[1]["value"], "hello");
        assert!(elements[1].get("placeholder").is_none());
    }

    #[test]
    fn elements_omit_optional_fields_when_missing() {
        let nodes = vec![node(Some(0), "AXUnknown", None, 0, None, None, vec![])];
        let entry = &project(&nodes, None).elements[0];
        assert!(
            entry.get("label").is_none(),
            "label must be omitted when title/value/desc/id are all empty"
        );
        assert!(
            entry.get("frame").is_none(),
            "frame must be omitted when no rect was captured"
        );
        assert!(
            entry.get("parent_index").is_none(),
            "parent_index must be omitted at the root"
        );
        assert_eq!(entry["role"], "AXUnknown");
        assert_eq!(entry["depth"], 0);
    }

    #[test]
    fn elements_label_fallback_chain() {
        // title missing → description → value → identifier
        let nodes = vec![
            node(Some(0), "AXButton", None, 0, None, None, vec![]),
            node(Some(1), "AXButton", None, 0, None, None, vec![]),
            node(Some(2), "AXButton", None, 0, None, None, vec![]),
        ];
        let mut nodes = nodes;
        nodes[0].description = Some("from-desc".into());
        nodes[1].value = Some("from-val".into());
        nodes[2].identifier = Some("from-id".into());
        let elements = project(&nodes, None).elements;
        assert_eq!(elements[0]["label"], "from-desc");
        assert_eq!(elements[1]["label"], "from-val");
        assert_eq!(elements[2]["label"], "from-id");
    }

    #[test]
    fn build_elements_array_with_token_emits_actions_when_present() {
        let nodes = vec![node(
            Some(0),
            "AXButton",
            Some("OK"),
            1,
            None,
            None,
            vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
        )];
        let entries = project(&nodes, None).elements;
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
    }

    #[test]
    fn build_elements_array_with_token_omits_actions_when_empty() {
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 1, None, None, vec![])];
        let entries = project(&nodes, None).elements;
        assert!(entries[0].get("actions").is_none());
    }

    #[test]
    fn build_elements_array_with_token_emits_element_token_per_row() {
        let cache = crate::ax::snapshot::Snapshots::new();
        let pid = 0x6abc_0001_i32;
        let nodes = vec![
            node(Some(0), "AXButton", Some("A"), 1, None, None, vec![]),
            node(Some(1), "AXButton", Some("B"), 1, None, None, vec![]),
            node(Some(2), "AXButton", Some("C"), 1, None, None, vec![]),
        ];
        let sid = cache.publish(pid, 9, crate::ax::snapshot::AxSnapshot::from_nodes(&nodes));
        let entries = project(&nodes, Some(sid)).elements;
        assert_eq!(entries.len(), 3);
        // Every entry must have BOTH fields (additive contract).
        for e in &entries {
            assert!(
                e.get("element_index").is_some(),
                "element_index must remain"
            );
            let tok = e
                .get("element_token")
                .and_then(|v| v.as_str())
                .expect("element_token must be a string");
            assert!(tok.starts_with('s'), "token must use the 's' prefix: {tok}");
            assert!(tok.contains(':'), "token must be `s{{hex}}:{{idx}}`: {tok}");
        }
        for e in &entries {
            let idx = e["element_index"].as_u64().unwrap() as usize;
            let tok = e["element_token"].as_str().unwrap();
            let (resolved_idx, wid, _) = cache
                .resolve(pid, &serde_json::json!({ "element_token": tok }))
                .expect("token must resolve")
                .into_parts(None);
            assert_eq!(wid, Some(9));
            assert_eq!(resolved_idx, Some(idx));
        }
    }

    #[test]
    fn build_elements_array_with_token_observation_only_has_actions_no_token() {
        let nodes = vec![node(
            Some(0),
            "AXButton",
            Some("OK"),
            1,
            None,
            None,
            vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
        )];
        let entries = project(&nodes, None).elements;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
        assert!(
            entries[0].get("element_token").is_none(),
            "observation-only entries must not emit unregistered element_token: {}",
            entries[0]
        );
    }
}
