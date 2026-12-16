// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use super::ToolState;

pub struct GetWindowStateTool {
    state: Arc<ToolState>,
}

impl GetWindowStateTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Slack past `timeout_ms` before the walk task is abandoned: one in-flight AX
/// call may still be waiting on its messaging timeout.
const AX_WALK_BACKSTOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: crate::ax::tree::DEFAULT_MAX_ELEMENTS,
        max_depth: Some(crate::ax::tree::DEFAULT_MAX_DEPTH),
    };

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "get_window_state".into(),
        description: "Snapshot a window: the accessibility tree plus a screenshot. By default the tree is ONE compact Markdown rendering (`tree_format:\"markdown\"`): a row `[N]` is addressed with `element_token` `<snapshot_id>:N`, where `snapshot_id` is in the response header and in structuredContent. `tree_format:\"elements\"` returns the structured `elements` array instead (`element_index`, `element_token`, `role`, `label`, `value`, `actions`, `url` on links, `automation_id` from `AXIdentifier`, `frame`, `parent_index`, `depth`); `\"both\"` returns both (about twice the size). Pass the token to click, type_text, press_key, etc.\n\
            \n\
            START NARROW: a read walks at most 250 nodes by default (or the saved `get_window_state.max_elements` from `set_config`; `get_config` shows it) and says `Tree truncated at max_elements=…` (`truncated:true`) when it stops; raise `max_elements`, or use `query` (case-insensitive substring, `a|b` for either; matching rows plus ancestors, or a `0 of N elements match` line) and `max_depth`. Indices and tokens stay valid for the whole snapshot. `verbose:true` adds `_note` and the full `background_input` report; `full_output:true` restores the previous full response (both representations, all metadata, ≤2 000 nodes).\n\
            \n\
            DIFF READS (use them for every re-read after acting): `since:\"latest\"`, or `since:<snapshot_id>` from an earlier read of the same window, returns only what changed: `+` added, `~` changed, `-` removed rows (removed ids are the old snapshot's), a `reindexed:` line if indices shifted, or `no change since …; focused element is …`. The response carries a NEW snapshot_id: use it in tokens. An unknown, expired, other-window or differently-scoped (query/max_elements/max_depth) `since` falls back to a full read; `since_status` says why.\n\
            \n\
            A new snapshot of the same (pid, window_id) replaces this session's previous one and stales its tokens (`invalidated_snapshot_ids`); another session's read leaves them valid. `include_screenshot:false` returns the tree only and keeps the last screenshot's pixel frame while the window keeps its size; `include_accessibility_tree:false` returns only the screenshot and keeps the current snapshot's rows and tokens valid (use it, not `max_elements:1`, when you just need to look); adding `display_only:true` (live previews) also leaves the pixel frame alone. The tree can lie on some surfaces (Electron, Catalyst, virtualized rows with `h:1` frames): cross-check the screenshot, and use pixel x,y at action time only for elements missing from the tree.\n\
            \n\
            Refusals: `window_id_not_found` reports whether the requested pid still exists (`stale_pid_alive`); if false, call `list_windows` without that pid to refresh both IDs. `window_owner_pid_mismatch` names the real `owner_pid` (sandboxed Open/Save panels belong to a panel service). `degraded_reason` `ax_window_unresolved` or `ax_app_launching` (the latter with `truncation_reason: app_lookup_timeout`) means an empty tree: re-snapshot, or act with `delivery_mode:\"foreground\"`; on an app's own popup (a menu in its own window), `ax_host_window_id` names the window whose tree holds the popup's elements: snapshot that window. `degraded_reason` `app_unresponsive` (with `truncation_reason: app_unresponsive`) means the app's main thread stopped answering accessibility: no input can reach it, so wait and re-snapshot. Closed menus are never read (opening one runs app code); the menu bar lists its titles, an open menu lists its items, and `invoke_menu` runs a menu path. `degraded_reason` `screen_locked` means the screen saver, display sleep or a lock hid every window from accessibility: wake and unlock the Mac, then re-snapshot; foreground input would reach the lock screen. `px_frame_mismatch` / `px_capture_unavailable` omit the unprovable screenshot; the AX payload stays valid.".into(),
        input_schema: cua_driver_core::window_state_view::extend_input_schema(serde_json::json!({
            "type": "object",
            "required": ["pid", "window_id"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID." },
                "window_id": { "type": "integer", "description": "Target window ID from list_windows." },
                "query": { "type": "string", "description": "Case-insensitive substring filter; `a|b` matches rows containing either. Returns matching rows plus ancestors, or says `0 of N elements match` when none does; element_index values are not renumbered. Try this before a full read." },
                "capture_mode": cua_driver_core::capture_mode::capture_mode_schema(),
                "include_accessibility_tree": {
                    "type": "boolean",
                    "description": "Default true. False skips the AX walk and returns the screenshot plus window metadata. Both this and include_screenshot false is an error."
                },
                "include_screenshot": {
                    "type": "boolean",
                    "description": "Default true. False returns the tree only (saves image tokens and latency); screenshot_out_file still forces a capture."
                },
                "screenshot_out_file": {
                    "type": "string",
                    "description": "When set, write the screenshot (PNG, or JPEG with screenshot_format:\"jpeg\") to this file path (~ expanded) instead of embedding base64 in the response. The structured output will contain screenshot_file_path instead."
                },
                "screenshot_format": {
                    "type": "string",
                    "enum": ["png", "jpeg"],
                    "description": "Encoding of the returned screenshot. Default \"png\". \"jpeg\" is smaller, drops alpha, and mints no capture_id (capture_id-bound tools need a PNG read); pixel coordinates are unchanged."
                },
                "screenshot_quality": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 95,
                    "description": "JPEG quality, 1-95, with screenshot_format:\"jpeg\" only. Default 85."
                },
                "max_elements": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Cap on AX nodes walked (depth-first; markdown and elements truncate together). Default 250, or the saved get_window_state.max_elements (2 000 with full_output:true); the response states when the tree was cut. With query it caps the rows that match instead (default 2 000): rows that do not match cost nothing, and timeout_ms bounds the search."
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Cap on walk depth. Default 25, or the saved get_window_state.max_depth (25 with query or full_output:true)."
                },
                "timeout_ms": cua_driver_core::tool_schema::timeout_ms_schema(),
                "max_dimension": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional cap on the returned screenshot's long edge, in pixels (aspect ratio preserved) — the cheap path for a small preview / thumbnail. Applied on top of the session/global max_image_dimension ceiling; the tighter of the two wins. Omit for the configured default."
                },
                "max_image_dimension": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Per-call override for the returned screenshot's long edge in pixels. An explicit value wins over the session/global setting; 0 returns native resolution. Omit to preserve configured behavior."
                }
            },
            "additionalProperties": false
        })),
        read_only: true,
        destructive: false,
        idempotent: false,
        open_world: false,
    })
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

fn verified_capture(
    window_id: u32,
    prefetched: Option<anyhow::Result<crate::capture::CapturedImage>>,
    bounds: &crate::windows::WindowBounds,
    capture: impl FnOnce() -> anyhow::Result<crate::capture::CapturedImage>,
) -> Result<(crate::capture::CapturedImage, u32, u32, f64), super::px_frame::PxFrameError> {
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
    if let Some(raw) = prefetched {
        match validate(raw) {
            Ok(frame) => return Ok(frame),
            Err(e @ PxFrameError::WindowNotFound { .. }) => return Err(e),
            Err(_) => {}
        }
    }
    validate(capture())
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

#[async_trait]
impl Tool for GetWindowStateTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let display_only = match cua_driver_core::window_state_view::display_only(&args) {
            Ok(display_only) => display_only,
            Err(refusal) => return refusal,
        };
        let include_menubar = match cua_driver_core::window_state_view::include_menubar(&args) {
            Ok(include_menubar) => include_menubar,
            Err(refusal) => return refusal,
        };
        let root_element_token = match cua_driver_core::window_state_view::root_element_token(&args)
        {
            Ok(root_element_token) => root_element_token,
            Err(refusal) => return refusal,
        };
        use cua_driver_core::tool_args::ArgsExt;
        let pid = match args.require_i32("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let window_id = match args.require_u32("window_id") {
            Ok(v) => v,
            Err(e) => return e,
        };

        // Issue #2237: pre-flight the requested window against WindowServer
        // BEFORE the (timeout_ms-bounded) AX walk. An id that no window carries, or
        // that another process owns, used to fall through the scoped filter and
        // return the app's MENU BAR as a healthy snapshot of the requested
        // window — with a screenshot of the requested window beside it. macOS
        // hosts every sandboxed app's Open/Save panel in
        // `com.apple.appkit.xpc.openAndSavePanelService`, so the owner-mismatch
        // shape is routine, and the caller must be told the real owner pid.
        {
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
        }

        let view = match cua_driver_core::window_state_view::ViewOptions::from_args(&args) {
            Ok(view) => view,
            Err(refusal) => return refusal,
        };
        let query = args.opt_str("query");
        let screenshot_out_file = args.opt_str("screenshot_out_file").map(|s| {
            // Expand ~ prefix.
            if let Some(relative) = s.strip_prefix("~/") {
                let home = std::env::var("HOME").unwrap_or_default();
                format!("{home}/{relative}")
            } else {
                s
            }
        });
        // Effective config resolves call-arg > session-override > global. The
        // daemon injects `_session_id` for named MCP sessions; absent => global.
        let session_id = args.opt_str("_session_id");
        let effective_max_dim = {
            let cfg = self.state.config.read().unwrap();
            self.state
                .session_config
                .effective_max_image_dimension(session_id.as_deref(), &cfg)
        };
        // `capture_mode` is DEPRECATED and ignored — get_window_state always
        // returns BOTH the tree and a screenshot now, so the agent grounds on
        // both and cross-checks (the AX tree lies often enough that a grounding
        // screenshot should always be present). The modality is chosen at action
        // time: an element ax action (element_index) or element px action (x,y).
        // We don't even read the arg; it stays in the schema only so old callers
        // don't trip additionalProperties:false.
        //
        // `include_screenshot` (default true) is the perf opt-out: set false to
        // skip the grab and return the tree only — the cheap path when you're
        // just re-indexing before an element ax action. `screenshot_out_file`
        // still forces a capture (an explicit "write the frame to disk").
        let include_screenshot = args.get("include_screenshot").and_then(|v| v.as_bool());
        let should_capture = include_screenshot != Some(false) || screenshot_out_file.is_some();
        // Fast path `on`: re-reads skip the screenshot unless asked for one.
        let should_capture = should_capture
            && !cua_driver_core::fast_path::wire::skip_reread_screenshot(
                &self.state.guard_store,
                &args,
                session_id.as_deref(),
                pid,
                u64::from(window_id),
            );
        // `include_accessibility_tree` (default true) is the mirror image of
        // `include_screenshot`: set false to SKIP the AX walk (the expensive
        // part) and return just the screenshot + window metadata — the
        // capture-only / preview path. With BOTH the tree and the screenshot
        // opted out there is nothing to return, so refuse rather than emit an
        // empty payload.
        let want_tree = args
            .get("include_accessibility_tree")
            .and_then(|v| v.as_bool())
            != Some(false);
        if !want_tree && !should_capture {
            return ToolResult::error(
                "Nothing to return: both include_accessibility_tree:false and \
                 include_screenshot:false. Set at least one to true, or pass \
                 screenshot_out_file to force a capture.",
            );
        }
        let resolved_root = match root_element_token.as_deref() {
            Some(token) => {
                match self.state.snapshots.resolve_root_token(
                    pid,
                    u64::from(window_id),
                    token,
                    session_id.as_deref(),
                ) {
                    Ok((_slot, element)) => Some((token.to_owned(), element)),
                    Err(refusal) => return refusal,
                }
            }
            None => None,
        };
        let subtree_scope_key = resolved_root
            .as_ref()
            .map(|(_, elem)| format!("ptr:0x{:x}", elem.as_ptr()));
        // Optional per-call cap on the returned screenshot's long edge, folded
        // with the session/global ceiling below (the tighter wins).
        let max_dimension = args
            .get("max_dimension")
            .and_then(|v| v.as_u64())
            .map(|v| v.max(1) as u32);
        let max_image_dimension = args
            .get("max_image_dimension")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);
        let encoding = match cua_driver_core::image_utils::ScreenshotEncoding::from_args(
            "screenshot_format",
            args.get("screenshot_format"),
            "screenshot_quality",
            args.get("screenshot_quality"),
        ) {
            Ok(encoding) => encoding,
            Err(detail) => {
                return ToolResult::error(format!("get_window_state: {detail}")).with_structured(
                    serde_json::json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }),
                );
            }
        };
        let jpeg = encoding != cua_driver_core::image_utils::ScreenshotEncoding::Png;
        // Internal direct-tool mode used by verify_state. Registry ingress
        // strips underscore-prefixed arguments before public dispatch; only
        // a trusted direct in-process invocation can enable this mode.
        // `display_only` is the public form of the same mode: pixels for a
        // preview, with no snapshot or capture change.
        let observation_only = display_only
            || args
                .get("_observation_only")
                .and_then(|value| value.as_bool())
                == Some(true);
        // Optional caps — when omitted, fall back to the saved defaults or
        // the AX walker's own.
        let walk_defaults = cua_driver_core::walk_defaults::active();
        let max_elements = view.max_elements(&args, WALK_LIMITS, walk_defaults, observation_only);
        let max_depth = view
            .max_depth(&args, WALK_LIMITS, walk_defaults, observation_only)
            .unwrap_or(crate::ax::tree::DEFAULT_MAX_DEPTH);
        let timeout_ms = walk_defaults.resolve_timeout(args.get("timeout_ms"), None);

        // Start the screenshot grab before the tree walk so the two overlap:
        // ScreenCaptureKit and the accessibility walk use independent system
        // services, and the read otherwise pays for them one after the other.
        let prefetched_capture = prefetch_capture(should_capture, want_tree, move || {
            crate::capture::screenshot_window_image(window_id)
        });
        let (tree_result, prepared_snapshot) = if want_tree {
            let q = query.clone();
            let include_mb = include_menubar != Some(false);
            // `timeout_ms` bounds the walk itself: it returns the partial tree
            // when the budget runs out. The outer deadline is only a backstop
            // for an AX call that ignores the per-element messaging timeout
            // (dropping a spawn_blocking JoinHandle cannot cancel it).
            let walk_future = tokio::task::spawn_blocking(move || {
                let budget =
                    cua_driver_core::walk_budget::WalkBudget::new(timeout_ms, max_elements);
                let tree = if let Some((_tok, root_elem)) = resolved_root {
                    crate::ax::tree::walk_subtree_budgeted(
                        pid,
                        window_id,
                        &root_elem,
                        q.as_deref(),
                        max_depth,
                        budget,
                    )?
                } else {
                    crate::ax::tree::with_menubar_included(include_mb, || {
                        crate::ax::tree::walk_tree_budgeted(
                            pid,
                            Some(window_id),
                            q.as_deref(),
                            max_depth,
                            budget,
                        )
                    })
                };
                let payload = crate::ax::snapshot::AxSnapshot::from_walk(&tree);
                Ok((tree, payload))
            });
            // A launching app is waited on for up to `timeout_ms` before the
            // walk's own `timeout_ms` starts (see `ax::launch`).
            let backstop =
                std::time::Duration::from_millis(timeout_ms) * 2 + AX_WALK_BACKSTOP_GRACE;
            match tokio::time::timeout(backstop, walk_future).await {
                Ok(Ok(Ok((tree, payload)))) => (Some(tree), Some(payload)),
                Ok(Ok(Err(crate::ax::tree::SubtreeWalkError::StaleRootElement))) => {
                    let bad_tok = root_element_token.as_deref().unwrap_or_default();
                    let message = format!(
                        "root_element_token {bad_tok} refers to an AX element that is gone or no \
                         longer in window_id {window_id}. Re-read the window without \
                         root_element_token to refresh regions and element tokens."
                    );
                    return ToolResult::error(message.clone()).with_structured(serde_json::json!({
                        "status": "refused",
                        "refusal": { "code": "stale_element_token", "message": message },
                        "pid": pid,
                        "window_id": window_id,
                        "root_element_token": bad_tok,
                    }));
                }
                Ok(Ok(Err(crate::ax::tree::SubtreeWalkError::RootCheckTimedOut))) => {
                    let message = format!(
                        "The {timeout_ms} ms timeout_ms budget ran out before the \
                         root_element_token subtree in window_id {window_id} could be read, so \
                         the current snapshot is unchanged. Retry with a larger timeout_ms."
                    );
                    return ToolResult::error(message.clone()).with_structured(serde_json::json!({
                        "status": "refused",
                        "refusal": { "code": "timeout", "message": message },
                        "pid": pid,
                        "window_id": window_id,
                        "root_element_token": root_element_token.as_deref().unwrap_or_default(),
                    }));
                }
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
        // The portable `max_image_dimension` is an explicit per-call override,
        // including 0 for native resolution. Without it, preserve the existing
        // configured ceiling and legacy `max_dimension` tighter-cap behavior.
        let max_dim = cua_driver_core::image_utils::ImageDimensionLimits {
            configured: effective_max_dim,
            legacy_max_dimension: max_dimension,
            max_image_dimension,
        }
        .resolve();
        // Returns the exact delivered PNG bytes, optional file path, delivered
        // and native dimensions, the WindowServer bounds it was validated
        // against, and the raw capture's backing scale.
        let mut screenshot_frame_error = None;
        let mut screenshot_resize_scale = None;
        let prefetched_raw = match prefetched_capture {
            Some(handle) => Some(handle.await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)))),
            None => None,
        };
        let screenshot = if should_capture {
            let out_file = screenshot_out_file.clone();
            let res = tokio::task::spawn_blocking(move || -> Result<
                (
                    Vec<u8>,
                    Option<String>,
                    u32,
                    u32,
                    u32,
                    u32,
                    crate::windows::WindowBounds,
                    f64,
                    Option<cua_driver_core::fast_path::store::ReadImage>,
                ),
                super::px_frame::PxFrameError,
            > {
                let bounds = crate::windows::window_bounds_by_id(window_id)
                    .filter(|b| b.width > 0.0 && b.height > 0.0)
                    .ok_or(super::px_frame::PxFrameError::WindowNotFound { window_id })?;
                let (raw, orig_w, orig_h, scale) = verified_capture(
                    window_id,
                    prefetched_raw,
                    &bounds,
                    || crate::capture::screenshot_window_image(window_id),
                )?;
                // Published after the join, while this call still holds its
                // session, so a cancelled read cannot outlive session_end.
                let guard_read = crate::fast_path_guard::read_image(pid, window_id, &raw, &bounds);
                // Resize and encode once from the raw pixels; the PNG bytes
                // are identical to the former encode-decode-resize round trip.
                let (png, w, h) = raw.encode(max_dim, encoding).map_err(|e| {
                    super::px_frame::PxFrameError::CaptureUnavailable {
                        window_id,
                        reason: e.to_string(),
                    }
                })?;
                if let Some(ref path) = out_file {
                    std::fs::write(path, &png).map_err(|e| {
                        super::px_frame::PxFrameError::CaptureUnavailable {
                            window_id,
                            reason: e.to_string(),
                        }
                    })?;
                    Ok((
                        png,
                        Some(path.clone()),
                        w,
                        h,
                        orig_w,
                        orig_h,
                        bounds,
                        scale,
                        guard_read,
                    ))
                } else {
                    Ok((
                        png,
                        None,
                        w,
                        h,
                        orig_w,
                        orig_h,
                        bounds,
                        scale,
                        guard_read,
                    ))
                }
            }).await;
            match res {
                Ok(Ok((png, file_path, w, h, orig_w, orig_h, bounds, scale, guard_read))) => {
                    if let Some(read) = guard_read {
                        self.state
                            .guard_store
                            .put_image(session_id.as_deref(), pid, read);
                    }
                    if !observation_only {
                        screenshot_resize_scale = Some(orig_w as f64 / w as f64);
                    }
                    Some((png, file_path, w, h, orig_w, orig_h, bounds, scale))
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        "Screenshot frame could not be verified for window {window_id}: {e:?}"
                    );
                    screenshot_frame_error = Some(e);
                    None
                }
                Err(e) => {
                    tracing::warn!("Screenshot task error for window {window_id}: {e}");
                    None
                }
            }
        } else {
            None
        };

        // Capture screenshot dimensions before consuming.
        let screenshot_dims = screenshot.as_ref().map(|(_, _, w, h, _, _, _, _)| (*w, *h));
        let screenshot_file_path = screenshot
            .as_ref()
            .and_then(|(_, fp, _, _, _, _, _, _)| fp.clone());
        let screenshot_frame = screenshot
            .as_ref()
            .map(|(_, _, _, _, _, _, bounds, scale)| (bounds.clone(), *scale));

        // Build response.
        let mut content: Vec<Content> = Vec::new();

        if let Some((png, ref file_path, w, h, _, _, _, _)) = screenshot.as_ref() {
            if file_path.is_none() {
                use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
                content.push(if jpeg {
                    Content::image_jpeg(BASE64.encode(png))
                } else {
                    Content::image_png(BASE64.encode(png))
                });
            }

            // Summary text line (matching Swift reference format).
            let element_count = tree_result
                .as_ref()
                .map(|r| r.nodes.iter().filter(|n| n.element_index.is_some()).count())
                .unwrap_or(0);
            let summary = if let Some(ref r) = tree_result {
                format!(
                    "window_id={window_id} pid={pid} size={}x{} elements={element_count}\n\n{}",
                    w, h, r.tree_markdown
                )
            } else {
                format!("window_id={window_id} pid={pid} size={}x{}", w, h)
            };
            content.push(Content::text(summary));
        } else if let Some(ref r) = tree_result {
            let element_count = r.nodes.iter().filter(|n| n.element_index.is_some()).count();
            content.push(Content::text(format!(
                "window_id={window_id} pid={pid} elements={element_count}\n\n{}",
                r.tree_markdown
            )));
        }

        if content.is_empty() {
            return ToolResult::error(
                "No content produced (neither AX tree nor screenshot succeeded)",
            );
        }

        let element_count = tree_result
            .as_ref()
            .map(|r| r.nodes.iter().filter(|n| n.element_index.is_some()).count())
            .unwrap_or(0);
        let tree_md = tree_result
            .as_ref()
            .map(|r| r.tree_markdown.clone())
            .unwrap_or_default();

        // Window size in points: the captured bounds, or, for a tree-only
        // read, a cheap WindowServer lookup. A tree-only read keeps the last
        // screenshot's pixel frame while the window keeps this size.
        let window_size = screenshot_frame
            .as_ref()
            .map(|(bounds, _)| (bounds.width, bounds.height))
            .or_else(|| {
                (prepared_snapshot.is_some() && !observation_only)
                    .then(|| crate::windows::window_bounds_by_id(window_id))
                    .flatten()
                    .map(|bounds| (bounds.width, bounds.height))
            });
        // A screenshot-only read adds an image but no new element rows, so it
        // refreshes the current snapshot's frame and keeps its tokens valid.
        let refreshed = match (&prepared_snapshot, screenshot_resize_scale) {
            (None, Some(scale)) if scope_matched && !observation_only => {
                self.state.snapshots.refresh_screenshot_for_session(
                    pid,
                    u64::from(window_id),
                    session_id.as_deref(),
                    scale,
                    window_size,
                )
            }
            _ => None,
        };
        let snapshot_payload = prepared_snapshot.or_else(|| {
            (screenshot_resize_scale.is_some() && refreshed.is_none())
                .then(|| crate::ax::snapshot::AxSnapshot::from_nodes(&[]))
        });
        let (snapshot_id, replaced) = match refreshed {
            Some(id) => (Some(id), None),
            None => snapshot_payload
                .filter(|_| scope_matched && !observation_only)
                .and_then(|payload| {
                    self.state.snapshots.publish_sized_for_session(
                        pid,
                        u64::from(window_id),
                        payload,
                        session_id.as_deref(),
                        screenshot_resize_scale,
                        window_size,
                    )
                })
                .unzip(),
        };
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
        let capture_id = match (snapshot_id, screenshot.as_ref().filter(|_| !jpeg)) {
            (Some(_), Some((png, _, width, height, native_width, native_height, _, _))) => {
                match self.state.capture_bindings.publish_window(
                    &args,
                    pid,
                    window_id,
                    png.clone(),
                    (*width, *height),
                    (*native_width, *native_height),
                ) {
                    Ok(capture_id) => Some(capture_id),
                    Err(error) => return error,
                }
            }
            _ => None,
        };

        // Build the structured `elements` array — one entry per actionable
        // node, matching the order (and indices) of the markdown rendering.
        // This is the preferred consumption path; `tree_markdown` is kept
        // alongside for back-compat with existing text-parsing callers
        // (Hermes' regex parser, Codex, Claude Code) and is signalled as
        // preferred-for-back-compat-only via the `_note` field below.
        let elements_json: Vec<serde_json::Value> = match (snapshot_id, tree_result.as_ref()) {
            (Some(sid), Some(r)) => build_elements_array_with_token(&r.nodes, Some(sid)),
            (None, Some(r)) if scope_matched => build_elements_array_with_token(&r.nodes, None),
            _ => Vec::new(),
        };
        let elements_json = cua_driver_core::element_query::project_elements_for_query(
            elements_json,
            query.as_deref(),
            &tree_md,
        );
        // Screenshot pixels of the delivered capture: window origin in screen
        // points, delivered pixels per point (backing scale x downsizing).
        let elements_json = match (screenshot_frame.as_ref(), screenshot_dims) {
            (Some((bounds, _)), Some((width, _))) if bounds.width > 0.0 => {
                cua_driver_core::element_frame::with_screenshot_frames(
                    elements_json,
                    (bounds.x, bounds.y),
                    f64::from(width) / bounds.width,
                )
            }
            _ => elements_json,
        };
        let filtered_element_count = elements_json.len();
        // The structured array intentionally contains only actionable nodes,
        // and AX child reads can fail independently of the element/depth caps.
        // Until the walker exposes a proof over the projected search domain,
        // absence must remain unknown rather than being claimed complete.
        let elements_complete = false;

        let mut structured = serde_json::json!({
            "window_id": window_id,
            "pid": pid,
            "element_count": element_count,
            "total_element_count": element_count,
            "returned_element_count": filtered_element_count,
            "elements_complete": elements_complete,
            "tree_markdown": tree_md,
            "elements": elements_json,
            "_note": "Prefer `elements` — `tree_markdown` will continue to work \
                but new fields will only be added to the structured side. \
                Use `max_elements` / `max_depth` to bound the \
                AX walk on apps with very large trees."
        });
        if query.is_some() {
            structured["filtered_element_count"] = serde_json::json!(filtered_element_count);
        }
        if let Some(r) = tree_result.as_ref() {
            r.walk.apply(&mut structured);
            if scope_matched {
                cua_driver_core::element_query::publish_observations(
                    &mut structured,
                    build_observations(&r.nodes),
                    query.as_deref(),
                );
            }
        }
        // Surface 6: an opaque snapshot identifier consumers can log
        // alongside the per-element tokens for debug correlation. Same value
        // embedded in every `element_token` emitted in `elements[]` above.
        // Additive — old consumers ignore it. Absent when no snapshot was
        // registered (unresolved window scope).
        if let Some(sid) = snapshot_id {
            structured["snapshot_id"] =
                serde_json::json!(cua_driver_core::element_token::format_snapshot_id(sid));
        }
        if let Some(ref root_tok) = root_element_token {
            structured["root_element_token"] = serde_json::json!(root_tok);
        }
        if let Some(r) = tree_result.as_ref() {
            if !r.regions.is_empty() {
                let regions_json: Vec<serde_json::Value> = r
                    .regions
                    .iter()
                    .enumerate()
                    .map(|(idx, reg)| {
                        let mut obj = serde_json::json!({
                            "label": reg.label,
                            "role": reg.role,
                            "depth": reg.depth,
                        });
                        if let Some(sid) = snapshot_id {
                            obj["region_token"] = serde_json::json!(
                                cua_driver_core::element_token::region_token_for(sid, idx)
                            );
                        }
                        if let Some(elem_idx) = reg.element_index {
                            obj["element_index"] = serde_json::json!(elem_idx);
                        }
                        obj
                    })
                    .collect();
                structured["regions"] = serde_json::json!(regions_json);
            }
            if !r.surfaces.is_empty() {
                structured["surfaces"] = serde_json::json!(r.surfaces);
            }
        }
        let invalidated: Vec<String> = removed
            .into_iter()
            .chain(replaced.into_iter().flatten())
            .map(cua_driver_core::element_token::format_snapshot_id)
            .collect();
        if !invalidated.is_empty() {
            content.push(Content::text(format!(
                "Invalidated snapshots {}: their element_tokens are stale.",
                invalidated.join(", ")
            )));
            structured["invalidated_snapshot_ids"] = serde_json::json!(invalidated);
        }
        if let Some(capture_id) = capture_id {
            structured["capture_id"] = serde_json::json!(capture_id);
        }
        // Set only when the window scope is unresolved (issue #4039).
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
        if let Some(id) = refreshed {
            let sid = cua_driver_core::element_token::format_snapshot_id(id);
            content.push(Content::text(format!(
                "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens \
                 ({sid}:N) stay valid."
            )));
            structured["screenshot_refreshed_snapshot"] = serde_json::json!(true);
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
        if !display_only {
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
        if let Some((sw, sh)) = screenshot_dims {
            structured["screenshot_width"] = serde_json::json!(sw);
            structured["screenshot_height"] = serde_json::json!(sh);
            // Surface 7: emit an explicit `screenshot_mime_type` on the
            // structured payload so consumers don't have to sniff the magic
            // bytes off the base64 PNG (`iVBOR` = PNG, `/9j/` = JPEG) to
            // know what they're holding. `Content::image_png` already carries
            // `mimeType` on the protocol image part — this mirrors it onto
            // the structured side. Additive: keeps every existing field.
            structured["screenshot_mime_type"] = serde_json::json!(encoding.mime_type());
        }
        if let Some((bounds, scale)) = screenshot_frame {
            structured["window_bounds"] = serde_json::json!({
                "x": bounds.x,
                "y": bounds.y,
                "width": bounds.width,
                "height": bounds.height
            });
            structured["screenshot_scale"] = serde_json::json!(scale);
            structured["screenshot_frame_valid"] = serde_json::json!(true);
        }
        if let Some(error) = screenshot_frame_error {
            structured["screenshot_frame_valid"] = serde_json::json!(false);
            structured["screenshot_error"] = super::px_frame::error_structured(&error);
        }
        if let Some(ref fp) = screenshot_file_path {
            structured["screenshot_file_path"] = serde_json::json!(fp);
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
        if display_only {
            cua_driver_core::window_state_view::mark_display_only(&mut structured);
        }
        if !observation_only {
            let focus_probe = || focused_element_description(pid, tree_result.as_ref());
            cua_driver_core::window_state_view::apply(
                &view,
                &cua_driver_core::window_state_view::ViewContext {
                    pid: i64::from(pid),
                    window_id: u64::from(window_id),
                    key: cua_driver_core::window_state_view::ViewKey {
                        query: query.clone(),
                        max_elements,
                        max_depth: Some(max_depth),
                        subtree_scope: subtree_scope_key,
                        include_menubar,
                    },
                    focus_probe: Some(&focus_probe),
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

/// Render the actionable nodes from the AX walk into the
/// `structuredContent.elements` array shape described on the tool: one entry
/// per node with an `element_index`, carrying role, label (built from
/// title/description/value/identifier), frame, parent_index, depth, and —
/// Surface 6 — an opaque `element_token` for the same row.
///
/// Order matches the markdown rendering exactly (DFS, same indices). Only
/// nodes that received an `element_index` (i.e. are addressable via
/// click(element_index=N)) appear — non-actionable display-only rows are
/// omitted to match the contract on the tool description.
pub(crate) fn build_elements_array_with_token(
    nodes: &[crate::ax::tree::AXNode],
    snapshot_id: Option<u32>,
) -> Vec<serde_json::Value> {
    nodes
        .iter()
        .filter_map(|node| {
            node.element_index?;
            Some(element_entry(node, snapshot_id))
        })
        .collect()
}

/// The walk's display-only rows (static text, labels, read-only values) as
/// `observations`, in DFS order. They carry no `element_index` or
/// `element_token` because no action can target them; they let a caller and
/// `verify_state` read text only a display node holds, such as Calculator's
/// result (#2958) or a label-less AXStaticText whose content lives in AXValue
/// (#4526).
pub(crate) fn build_observations(
    nodes: &[crate::ax::tree::AXNode],
) -> Vec<cua_driver_contract::WindowObservation> {
    nodes
        .iter()
        .filter(|node| node.element_index.is_none())
        .filter_map(|node| {
            let value = node
                .value_state
                .clone()
                .or_else(|| node.value.clone())
                .filter(|value| !value.is_empty());
            let label = node
                .title
                .clone()
                .or_else(|| node.description.clone())
                .or_else(|| node.value.clone())
                .or_else(|| node.identifier.clone());
            // An unindexed window or sheet row is kept in the tree for
            // structure; with no text it has nothing to observe.
            (label.is_some() || value.is_some()).then(|| cua_driver_contract::WindowObservation {
                role: node.role.clone(),
                depth: node.depth as u32,
                automation_id: node.identifier.clone().filter(|id| !id.is_empty()),
                label,
                value,
                frame: node
                    .frame
                    .map(|[x, y, w, h]| cua_driver_contract::ElementFrame { x, y, w, h }),
                parent_index: node.parent_element_index.map(|index| index as u64),
                in_web_content: node.in_web_content.then_some(true),
            })
        })
        .collect()
}

fn element_entry(node: &crate::ax::tree::AXNode, snapshot_id: Option<u32>) -> serde_json::Value {
    // `label` is a best-effort human-readable string: title first,
    // then description, then value, then placeholder, then identifier.
    // Mirrors what a human reading the markdown row would call this element.
    let label = node
        .title
        .clone()
        .or_else(|| node.description.clone())
        .or_else(|| node.value.clone())
        .or_else(|| crate::ax::tree::shown_placeholder(node).map(str::to_owned))
        .or_else(|| node.identifier.clone());
    let frame = node
        .frame
        .map(|[x, y, w, h]| serde_json::json!({ "x": x, "y": y, "w": w, "h": h }));
    let mut entry = serde_json::json!({
        "role": node.role,
        "depth": node.depth,
    });
    if let Some(idx) = node.element_index {
        entry["element_index"] = serde_json::json!(idx);
        // Surface 6: opaque token paired to the integer index.
        // Tools accept either; the token has explicit validity
        // (invalidated when the next snapshot supersedes this
        // one in the per-pid LRU). See cua-driver-core's
        // `element_token` module.
        if let Some(sid) = snapshot_id {
            entry["element_token"] =
                serde_json::json!(cua_driver_core::element_token::token_for(sid, idx));
        }
    }
    if let Some(id) = node.identifier.as_deref().filter(|id| !id.is_empty()) {
        entry["automation_id"] = serde_json::Value::String(id.to_owned());
    }
    if let Some(label) = label {
        entry["label"] = serde_json::Value::String(label);
    }
    for (key, value) in [
        ("title", node.title.as_deref()),
        ("description", node.description.as_deref()),
        ("placeholder", node.placeholder.as_deref()),
        ("subrole", node.subrole.as_deref()),
    ] {
        if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
            entry[key] = serde_json::Value::String(value.to_owned());
        }
    }
    // Surface the element's AXValue separately from `label`. `label`
    // collapses title→description→value→identifier into one display
    // string, so on a control that has BOTH a title/description AND a
    // value (e.g. a "Compose message" text field holding typed text),
    // the value is shadowed and invisible to a caller reading the
    // structured side — it only showed up in `tree_markdown`, forcing a
    // markdown grep to verify what landed. Emit it explicitly so the
    // verify-then-escalate loop can read the typed text structurally.
    // `value_state` widens the string-only AXValue read to all CF
    // types (CFNumber sliders → "8", CFBoolean checkboxes/radios →
    // "1"/"0") — controls whose state was previously invisible here.
    // Falls back to `value` so the field never regresses for
    // string-valued elements.
    if let Some(value) = node
        .value_state
        .clone()
        .or_else(|| node.value.clone())
        .filter(|v| !v.is_empty())
    {
        entry["value"] = serde_json::Value::String(value);
    }
    if let Some(desc) = node.value_description.clone() {
        entry["value_description"] = serde_json::Value::String(desc);
    }
    // Only surface a real range: WebKit reports AXMinValue/AXMaxValue
    // as 0.0/0.0 on non-range controls (checkboxes, radios), which
    // would be pure noise on every two-state element.
    if let (Some(min), Some(max)) = (node.min_value, node.max_value) {
        if max > min {
            entry["min"] = serde_json::json!(min);
            entry["max"] = serde_json::json!(max);
        }
    }
    if let Some(enabled) = node.enabled {
        entry["enabled"] = serde_json::Value::Bool(enabled);
    }
    let selected = node.selected.or_else(|| {
        let role = node.role.to_ascii_lowercase();
        if role.contains("checkbox") || role.contains("radiobutton") {
            node.value_state.as_deref().and_then(|value| match value {
                "1" | "true" | "on" => Some(true),
                "0" | "false" | "off" => Some(false),
                _ => None,
            })
        } else {
            None
        }
    });
    if let Some(selected) = selected {
        entry["selected"] = serde_json::Value::Bool(selected);
    }
    if !node.actions.is_empty() {
        entry["actions"] = serde_json::json!(node.actions);
    }
    if !node.custom_actions.is_empty() {
        entry["custom_actions"] = serde_json::Value::Array(
            node.custom_actions
                .iter()
                .map(|action| {
                    serde_json::json!({
                        "name": action.name,
                        "raw": action.raw,
                    })
                })
                .collect::<Vec<_>>(),
        );
    }
    if node.in_web_content {
        entry["in_web_content"] = serde_json::Value::Bool(true);
    }
    // AXURL: a link's navigation target, so a caller sees where it leads
    // without pressing it, or a web area's document URL, so a caller can
    // tell which tab's page the tree shows.
    if let Some(url) = node.url.clone() {
        entry["url"] = serde_json::Value::String(url);
    }
    if let Some(frame) = frame {
        entry["frame"] = frame;
    }
    if let Some(parent) = node.parent_element_index {
        entry["parent_index"] = serde_json::json!(parent);
    }
    entry
}

/// Keep the structured response aligned with a query-filtered markdown tree.
///
/// The AX walker deliberately keeps the complete node/cache snapshot so the
/// original element indices remain valid. The rendered markdown already holds
/// the exact matching rows and ancestor chain, so use its indices as the
/// projection source of truth instead of duplicating query matching over the
/// structured fields.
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

    #[test]
    fn schema_advertises_the_window_scope_error_codes() {
        let description = def().description.clone();
        for code in [
            "window_id_not_found",
            "window_owner_pid_mismatch",
            "ax_window_unresolved",
            "ax_app_launching",
            "app_lookup_timeout",
            "app_unresponsive",
        ] {
            assert!(
                description.contains(code),
                "tool description must advertise {code}"
            );
        }
    }

    /// The capture-only fold-in: get_window_state advertises the new
    /// `include_accessibility_tree` / `max_dimension` controls, keeps pid +
    /// window_id required (schema not loosened), and documents the degenerate
    /// both-false case in its description.
    #[test]
    fn schema_advertises_capture_only_controls() {
        let d = def();
        let props = &d.input_schema["properties"];
        assert!(
            props.get("include_accessibility_tree").is_some(),
            "schema must advertise include_accessibility_tree"
        );
        assert!(
            props.get("max_dimension").is_some(),
            "schema must advertise max_dimension"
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
        assert!(
            d.description.contains("include_accessibility_tree:false")
                && d.description.contains("include_screenshot:false"),
            "description must document the both-false error"
        );
    }

    #[test]
    fn schema_advertises_single_tree_and_diff_controls() {
        let d = def();
        let props = &d.input_schema["properties"];
        assert_eq!(
            props["tree_format"]["enum"],
            serde_json::json!(["markdown", "elements", "both"])
        );
        for name in ["since", "verbose", "full_output"] {
            assert!(props.get(name).is_some(), "schema must advertise {name}");
        }
        assert_eq!(d.input_schema["additionalProperties"], false);
        for needle in [
            "at most 250 nodes",
            "since:",
            "full_output:true",
            "tree_format",
        ] {
            assert!(
                d.description.contains(needle),
                "description must mention {needle}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_capture_reuses_or_recovers_prefetch() {
        use super::super::px_frame::PxFrameError;
        use std::{cell::Cell, io::Cursor};

        let png = |w, h| {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(w, h)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        };
        use crate::capture::CapturedImage;
        let valid = CapturedImage::Png(png(4, 4));
        for (prefetched, expected_calls) in [
            (Some(Ok(valid.clone())), 0),
            (Some(Err(anyhow::anyhow!("prefetch failed"))), 1),
            (Some(Ok(CapturedImage::Png(png(3, 4)))), 1),
            (Some(Ok(CapturedImage::Png(vec![0]))), 1),
            (None, 1),
        ] {
            let calls = Cell::new(0);
            let frame = verified_capture(7, prefetched, &bounds, || {
                calls.set(calls.get() + 1);
                Ok(valid.clone())
            })
            .unwrap();
            assert_eq!(frame, (valid.clone(), 4, 4, 1.0));
            assert_eq!(calls.get(), expected_calls);
        }
        let raw = |w: u32, h: u32| {
            CapturedImage::Rgba(cua_driver_core::image_utils::RgbaFrame {
                width: w,
                height: h,
                rgba: vec![0; (w * h * 4) as usize],
            })
        };
        let calls = Cell::new(0);
        let frame = verified_capture(7, Some(Ok(raw(4, 4))), &bounds, || {
            calls.set(calls.get() + 1);
            Ok(valid.clone())
        })
        .unwrap();
        assert_eq!(frame, (raw(4, 4), 4, 4, 1.0));
        assert_eq!(calls.get(), 0);
        let calls = Cell::new(0);
        let frame = verified_capture(7, Some(Ok(raw(3, 4))), &bounds, || {
            calls.set(calls.get() + 1);
            Ok(valid.clone())
        })
        .unwrap();
        assert_eq!(frame, (valid.clone(), 4, 4, 1.0));
        assert_eq!(calls.get(), 1);
        let calls = Cell::new(0);
        let error = verified_capture(7, Some(Ok(raw(3, 4))), &bounds, || {
            calls.set(calls.get() + 1);
            Ok(raw(3, 4))
        })
        .unwrap_err();
        assert_eq!(
            error,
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
        for prefetched in [Some(Err(anyhow::anyhow!("old error"))), None] {
            let calls = Cell::new(0);
            let error = verified_capture(7, prefetched, &bounds, || {
                calls.set(calls.get() + 1);
                Err(anyhow::anyhow!("fresh error"))
            })
            .unwrap_err();
            assert_eq!(
                error,
                PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "fresh error".into(),
                }
            );
            assert_eq!(calls.get(), 1);
        }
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

    // T3 Code feature-detects the preview mode from this schema property.
    #[test]
    fn display_only_is_advertised() {
        let tool = GetWindowStateTool::new(Arc::new(ToolState::new(false, false, None)));
        assert_eq!(
            tool.def().input_schema["properties"]["display_only"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = GetWindowStateTool::new(Arc::new(ToolState::new(false, false, None)));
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
        let elements = build_elements_array_with_token(&nodes, None);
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

        let elements = build_elements_array_with_token(&nodes, Some(3));
        assert_eq!(elements.len(), 2);
        assert!(elements.iter().all(|e| e.get("display_only").is_none()));

        let observations = build_observations(&nodes);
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

        let elements = build_elements_array_with_token(&nodes, Some(3));
        assert_eq!(elements[0]["automation_id"], "dtReturn");

        let observations = build_observations(&nodes);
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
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
        let elements = build_elements_array_with_token(&nodes, Some(3));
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["in_web_content"], true);
    }

    #[test]
    fn elements_surface_link_url() {
        let mut nodes = vec![node(
            Some(0),
            "AXLink",
            Some("Background mode"),
            2,
            None,
            None,
            vec!["AXPress".into()],
        )];
        nodes[0].url = Some("https://example.com/docs/guides/background".into());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["url"], "https://example.com/docs/guides/background");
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_control_state_fields_omitted_when_absent() {
        // Stock behaviour is unchanged for elements without control state.
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let entry = &build_elements_array_with_token(&nodes, None)[0];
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

        let entry = element_entry(&search, None);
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
            element_entry(&field, None)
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
            element_entry(&field, None)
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
            element_entry(&field, None)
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
            element_entry(&field, None)
        };
        assert_eq!(unnamed["label"], "Search chatrooms, participants");
        assert_eq!(unnamed["value"], "Search chatrooms, participants");
        for key in ["title", "description", "placeholder", "subrole"] {
            assert!(
                unnamed.get(key).is_none(),
                "{key} must not come from AXValue"
            );
        }

        let send_button = element_entry(
            &node(
                Some(4),
                "AXButton",
                Some("Send"),
                1,
                None,
                Some([600.0, 800.0, 44.0, 32.0]),
                vec!["AXPress".into()],
            ),
            None,
        );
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert!(entry.get("min").is_none(), "degenerate min must be omitted");
        assert!(entry.get("max").is_none(), "degenerate max must be omitted");
    }

    #[test]
    fn elements_value_state_falls_back_to_string_value() {
        // String-valued elements keep their `value` even with no value_state.
        let mut nodes = vec![node(Some(0), "AXComboBox", None, 0, None, None, vec![])];
        nodes[0].value = Some("Search".into());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
        assert_eq!(entry["value"], "Search");
    }

    #[test]
    fn elements_omit_empty_value() {
        // An empty AXValue must not emit a `value` field (matches the other
        // optional fields' omit-when-absent contract).
        let mut nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        nodes[0].value = Some(String::new());
        let entry = &build_elements_array_with_token(&nodes, None)[0];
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
        let elements = build_elements_array_with_token(&nodes, None);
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
        let entry = &build_elements_array_with_token(&nodes, None)[0];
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
        let elements = build_elements_array_with_token(&nodes, None);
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
        let entries = build_elements_array_with_token(&nodes, None);
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
    }

    #[test]
    fn build_elements_array_with_token_omits_actions_when_empty() {
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 1, None, None, vec![])];
        let entries = build_elements_array_with_token(&nodes, None);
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
        let entries = build_elements_array_with_token(&nodes, Some(sid));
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
        let entries = build_elements_array_with_token(&nodes, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
        assert!(
            entries[0].get("element_token").is_none(),
            "observation-only entries must not emit unregistered element_token: {}",
            entries[0]
        );
    }

    #[test]
    fn get_window_state_schema_exposes_root_element_token_and_include_menubar() {
        let props = def().input_schema["properties"]
            .as_object()
            .expect("properties object");
        assert!(props.contains_key("root_element_token"));
        assert!(props.contains_key("include_menubar"));
        assert_eq!(props["include_menubar"]["type"], json!("boolean"));
        assert_eq!(
            props["root_element_token"]["pattern"],
            json!("^s[0-9a-f]{8}:r?[0-9]+$")
        );
    }

    #[test]
    fn classify_overlay_surface_identifies_sheets_popovers_menus_dialogs_and_file_panels() {
        use crate::ax::tree::classify_overlay_surface;
        assert_eq!(
            classify_overlay_surface("AXSheet", None, None),
            Some("sheet")
        );
        assert_eq!(
            classify_overlay_surface("AXWindow", Some("AXSheet"), None),
            Some("sheet")
        );
        assert_eq!(
            classify_overlay_surface("AXPopover", None, None),
            Some("popover")
        );
        assert_eq!(classify_overlay_surface("AXMenu", None, None), Some("menu"));
        assert_eq!(
            classify_overlay_surface("AXWindow", Some("AXDialog"), Some("open-panel")),
            Some("file_panel")
        );
        assert_eq!(
            classify_overlay_surface("AXWindow", Some("AXDialog"), None),
            Some("dialog")
        );
        assert_eq!(
            classify_overlay_surface("AXWindow", Some("AXStandardWindow"), None),
            None
        );
    }
}
