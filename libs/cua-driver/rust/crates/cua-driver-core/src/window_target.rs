// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fail-closed resolution for actions addressed only by process id.

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::element_token::TokenOwner;
use crate::os_backend::{Refusal, RefusalCode};
use crate::protocol::ToolResult;

/// Caller-recoverable metadata for an eligible top-level window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowTargetCandidate {
    pub window_id: u64,
    /// The window this one is a dialog of (`WM_TRANSIENT_FOR` on X11), when
    /// the platform reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_for: Option<u64>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub is_on_screen: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PidWindowTargetResolution {
    NotFound,
    Resolved(WindowTargetCandidate),
    Ambiguous(Vec<WindowTargetCandidate>),
}

/// Resolve the cardinality of eligible windows for one pid.
///
/// Duplicate ids are ignored defensively because some platforms merge more
/// than one native enumeration source.
pub fn resolve_pid_window_target(
    candidates: impl IntoIterator<Item = WindowTargetCandidate>,
) -> PidWindowTargetResolution {
    let mut seen = HashSet::new();
    let candidates: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.window_id))
        .collect();
    match candidates.as_slice() {
        [] => PidWindowTargetResolution::NotFound,
        [candidate] => PidWindowTargetResolution::Resolved(candidate.clone()),
        _ => PidWindowTargetResolution::Ambiguous(candidates),
    }
}

pub type WindowTargetCandidates =
    Arc<dyn Fn(i64) -> Vec<WindowTargetCandidate> + Send + Sync + 'static>;

/// `(pid, x, y)` in the desktop action frame -> the pid's topmost on-screen
/// window covering that point. Lets a desktop-grounded pixel action name a
/// multi-window app by pid alone. Pixels from a capped `get_desktop_state`
/// image were already mapped back by `desktop_capture_scale` at dispatch.
pub type DesktopPointWindowResolver =
    Arc<dyn Fn(i64, f64, f64) -> Option<u64> + Send + Sync + 'static>;

/// `pid` -> the window a pid-only action without a point should mean: the
/// pid's currently active (focused) window, else its topmost on-screen one.
/// Keyboard actions (`type_text`, `press_key`) name no point, and a
/// multi-window app (GIMP + docks) otherwise refused every one of them.
pub type PidFallbackWindowResolver = Arc<dyn Fn(i64) -> Option<u64> + Send + Sync + 'static>;

/// `(pid, snapshot handle)` -> the window that snapshot was taken of.
pub type SnapshotWindowResolver = Arc<dyn Fn(i64, &str) -> Option<u64> + Send + Sync + 'static>;

/// Call arguments -> who their `element_token` belonged to, and that process's
/// current snapshots (see `Observations::token_owner`), so a stale refusal can
/// name what is current instead of only saying the token is stale.
pub type TokenPidResolver = Arc<dyn Fn(&Value) -> TokenOwner + Send + Sync + 'static>;
/// What the platform knows about why a pid has no window, for the
/// `window_target_not_found` message. Runs on a blocking thread.
pub type PidNotFoundNote = Arc<dyn Fn(i64) -> Option<String> + Send + Sync + 'static>;

/// Desktop-frame `x`/`y` of an action, when the call carries them.
fn desktop_frame_point(args: &Value) -> Option<(f64, f64)> {
    let frame_is_desktop = args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop")
        || args.get("scope").and_then(Value::as_str) == Some("desktop");
    if !frame_is_desktop {
        return None;
    }
    Some((
        args.get("x").and_then(Value::as_f64)?,
        args.get("y").and_then(Value::as_f64)?,
    ))
}

/// A window's owning pid, `None` when the window is gone. Runs on a blocking
/// thread.
pub type WindowOwner = Arc<dyn Fn(u64) -> Option<u32> + Send + Sync + 'static>;

fn owned_window(pid: u64, window: u64, owner: Option<u32>) -> Result<(), Refusal> {
    if owner.map(u64::from) == Some(pid) {
        return Ok(());
    }
    let (code, detail) = match owner {
        Some(owner) => (
            RefusalCode::WindowPidMismatch,
            format!("window_id {window} belongs to pid {owner}, not pid {pid}"),
        ),
        None => (
            RefusalCode::WindowNotFound,
            format!("window_id {window} no longer exists"),
        ),
    };
    Err(Refusal::new(code, detail).target(u32::try_from(pid).ok(), window))
}

/// OS-specific ways to disambiguate a PID before decoding an action.
#[derive(Clone)]
pub struct TargetResolver {
    candidates: WindowTargetCandidates,
    point_resolver: Option<DesktopPointWindowResolver>,
    fallback_resolver: Option<PidFallbackWindowResolver>,
    snapshot_resolver: Option<SnapshotWindowResolver>,
    token_pid_resolver: Option<TokenPidResolver>,
    not_found_note: Option<PidNotFoundNote>,
    window_owner: Option<WindowOwner>,
}

impl TargetResolver {
    pub fn new(candidates: WindowTargetCandidates) -> Self {
        Self {
            candidates,
            point_resolver: None,
            fallback_resolver: None,
            snapshot_resolver: None,
            token_pid_resolver: None,
            not_found_note: None,
            window_owner: None,
        }
    }

    /// Add what the platform knows about why a pid has no window to the
    /// `window_target_not_found` message.
    pub fn with_not_found_note(mut self, note: PidNotFoundNote) -> Self {
        self.not_found_note = Some(note);
        self
    }

    /// Refuse a window-scoped `window_id` that another pid owns or that is gone.
    pub fn with_owner_check(mut self, owner: WindowOwner) -> Self {
        self.window_owner = Some(owner);
        self
    }

    /// Take a missing `pid` from the call's `element_token`, so a token-only
    /// call reaches the tool with the pid its snapshot was taken of. A stale
    /// or unknown token is refused as `stale_element_token`.
    pub fn with_token_pid_resolver(mut self, resolver: TokenPidResolver) -> Self {
        self.token_pid_resolver = Some(resolver);
        self
    }

    /// Resolve an otherwise ambiguous pid-only call that carries no point
    /// (keyboard actions) to the pid's active / topmost window.
    pub fn with_fallback_resolver(mut self, resolver: PidFallbackWindowResolver) -> Self {
        self.fallback_resolver = Some(resolver);
        self
    }

    /// Resolve an otherwise ambiguous pid by the desktop-frame point the
    /// action targets (only for calls that carry desktop-frame `x`/`y`).
    pub fn with_snapshot_resolver(mut self, resolver: SnapshotWindowResolver) -> Self {
        self.snapshot_resolver = Some(resolver);
        self
    }

    pub fn with_point_resolver(mut self, resolver: DesktopPointWindowResolver) -> Self {
        self.point_resolver = Some(resolver);
        self
    }
}

impl TargetResolver {
    pub(crate) async fn resolve(
        &self,
        args: &mut Value,
    ) -> Result<Option<WindowTargetCandidate>, ToolResult> {
        if let (Some(owner), Some(pid), Some(window_id)) = (
            self.window_owner
                .clone()
                .filter(|_| args["scope"] != "desktop"),
            args["pid"].as_u64(),
            args["window_id"].as_u64(),
        ) {
            let owner = tokio::task::spawn_blocking(move || owner(window_id)).await;
            if let Err(refusal) = owned_window(pid, window_id, owner.ok().flatten()) {
                return Err(refusal.into());
            }
        }
        if let Some(resolver) = &self.token_pid_resolver {
            crate::element_token::fill_pid_from_token(args, |args| resolver(args))?;
        }
        // A windowless desktop-scope action needs no pid window. A desktop-
        // scope action that names a pid still resolves that pid's window (the
        // coordinates are desktop-frame, the target is the window).
        let has_pid = args.get("pid").is_some_and(|value| !value.is_null());
        if (args.get("scope").and_then(Value::as_str) == Some("desktop") && !has_pid)
            || args.get("window_id").is_some_and(|value| !value.is_null())
            || args
                .get("element_token")
                .is_some_and(|value| !value.is_null())
        {
            return Ok(None);
        }

        let Some(pid) = args.get("pid").and_then(Value::as_i64) else {
            return Ok(None);
        };
        // An element addressed through a snapshot belongs to the window that
        // snapshot was taken of (a popup menu, a dialog): route there rather
        // than to the pid's default window, which would only refuse with
        // "snapshot belongs to window_id X".
        if let (Some(resolver), Some(handle)) = (
            self.snapshot_resolver.clone(),
            args.get("snapshot_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ) {
            if let Some(window_id) = resolver(pid, &handle) {
                if let Some(object) = args.as_object_mut() {
                    object.insert("window_id".to_owned(), window_id.into());
                }
                return Ok(None);
            }
        }
        let candidates = self.candidates.clone();
        let candidates = match tokio::task::spawn_blocking(move || candidates(pid)).await {
            Ok(candidates) => candidates,
            Err(error) => {
                return Err(ToolResult::error(format!(
                    "Could not enumerate eligible windows for pid {pid}: {error}"
                ))
                .with_structured(serde_json::json!({
                    "code": "window_target_resolution_failed",
                    "effect": "refused",
                    "pid": pid
                })))
            }
        };
        match resolve_pid_window_target(candidates) {
            PidWindowTargetResolution::NotFound => {
                let mut message = format!(
                    "No eligible top-level windows found for pid {pid}. Call list_windows for a \
                     current pid and window_id, or launch or restore the app."
                );
                if let Some(note) = self.not_found_note.clone() {
                    let note = tokio::task::spawn_blocking(move || note(pid))
                        .await
                        .ok()
                        .flatten();
                    if let Some(note) = note {
                        message.push(' ');
                        message.push_str(&note);
                    }
                }
                Err(
                    ToolResult::error(message).with_structured(serde_json::json!({
                        "code": "window_not_found",
                        "effect": "refused",
                        "pid": pid,
                        "candidates": []
                    })),
                )
            }
            PidWindowTargetResolution::Resolved(candidate) => {
                if let Some(object) = args.as_object_mut() {
                    object.insert("window_id".to_owned(), candidate.window_id.into());
                }
                Ok(None)
            }
            PidWindowTargetResolution::Ambiguous(candidates) => {
                if let (Some(resolver), Some((x, y))) =
                    (self.point_resolver.clone(), desktop_frame_point(args))
                {
                    let hit = tokio::task::spawn_blocking(move || resolver(pid, x, y))
                        .await
                        .ok()
                        .flatten();
                    if let Some(window_id) = hit {
                        if let Some(candidate) =
                            candidates.iter().find(|c| c.window_id == window_id)
                        {
                            if let Some(object) = args.as_object_mut() {
                                object.insert("window_id".to_owned(), window_id.into());
                            }
                            return Ok(Some(candidate.clone()));
                        }
                    }
                }
                // A desktop-frame point that the point resolver could not place
                // stays ambiguous: it names a screen location, not a window.
                // A window-local point (or no point at all) is relative to
                // whichever window the call resolves to, and a pid-only call
                // means the pid's focused toplevel — the open dialog when
                // there is one, exactly as a pid-only key resolves.
                let carries_desktop_point = desktop_frame_point(args).is_some();
                if let (Some(resolver), false) =
                    (self.fallback_resolver.clone(), carries_desktop_point)
                {
                    let hit = tokio::task::spawn_blocking(move || resolver(pid))
                        .await
                        .ok()
                        .flatten();
                    if let Some(window_id) = hit {
                        if let Some(candidate) =
                            candidates.iter().find(|c| c.window_id == window_id)
                        {
                            if let Some(object) = args.as_object_mut() {
                                object.insert("window_id".to_owned(), window_id.into());
                            }
                            return Ok(Some(candidate.clone()));
                        }
                    }
                }
                Err(ToolResult::error(format!(
                    "pid {pid} owns more than one eligible top-level window: {}. Provide \
                     window_id (an open dialog receives keys and window-local x/y; pass its \
                     window_id to act on it), or pass desktop-frame x/y over the window you mean.",
                    describe_candidates(&candidates)
                ))
                .with_structured(serde_json::json!({
                    "code": "ambiguous_window_target",
                    "effect": "refused",
                    "pid": pid,
                    "candidates": candidates
                })))
            }
        }
    }
}

/// `window_id 7 "Position and Size" (dialog, transient of window 3); window_id 3 "doc - Writer"`
pub fn describe_candidates(candidates: &[WindowTargetCandidate]) -> String {
    candidates
        .iter()
        .map(|candidate| {
            let kind = match candidate.transient_for {
                Some(owner) => format!("dialog, transient of window {owner}"),
                None => "top-level".to_owned(),
            };
            format!(
                "window_id {} \"{}\" ({kind}{})",
                candidate.window_id,
                candidate.title,
                if candidate.is_on_screen {
                    ""
                } else {
                    ", off-screen"
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A pid-only action was routed to one of several windows: say which one in
/// the text (the model's summary) and in the payload.
pub(crate) fn note_resolved_window(
    mut result: ToolResult,
    candidate: &WindowTargetCandidate,
) -> ToolResult {
    use crate::protocol::Content;
    let note = format!(
        " [pid-only target resolved to window {} \"{}\"{}]",
        candidate.window_id,
        candidate.title,
        if candidate.transient_for.is_some() {
            " (an open dialog)"
        } else {
            ""
        }
    );
    match result.content.iter_mut().find_map(|content| match content {
        Content::Text { text, .. } => Some(text),
        _ => None,
    }) {
        Some(text) => text.push_str(&note),
        None => result.content.push(Content::text(note.trim().to_owned())),
    }
    let resolved_window = serde_json::json!({
        "window_id": candidate.window_id,
        "title": candidate.title,
        "transient_for": candidate.transient_for,
    });
    match result
        .structured_content
        .as_mut()
        .and_then(Value::as_object_mut)
    {
        Some(object) => {
            object.insert("resolved_window".to_owned(), resolved_window);
        }
        // The inner tool did not attach structured content of its own: give
        // the resolution note somewhere to live rather than dropping it.
        None => {
            result.structured_content =
                Some(serde_json::json!({ "resolved_window": resolved_window }));
        }
    }
    result
}

/// Normalize a front-to-back enumeration position into the shared
/// `list_windows` `z_index`: higher values are closer to the front, the
/// frontmost of `total` windows is `total - 1`, and the backmost is `0`.
///
/// macOS `CGWindowListCopyWindowInfo` and Windows `EnumWindows` enumerate
/// front to back. X11 EWMH stacking lists are already bottom to top, so the
/// X11 adapter uses its enumeration index directly and reports the same values.
pub fn z_index_from_front_to_back(total: usize, position: usize) -> usize {
    total.saturating_sub(1).saturating_sub(position)
}

#[cfg(test)]
mod z_index_tests {
    use super::z_index_from_front_to_back;

    #[test]
    fn front_to_back_order_normalizes_to_zero_based_higher_is_frontmost() {
        let indices: Vec<_> = (0..3)
            .map(|position| z_index_from_front_to_back(3, position))
            .collect();
        assert_eq!(indices, vec![2, 1, 0]);
        assert_eq!(z_index_from_front_to_back(0, 0), 0);
        assert_eq!(z_index_from_front_to_back(3, 7), 0);
    }
}
