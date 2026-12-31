// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fail-closed resolution for actions addressed only by process id.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::os::{Refusal, RefusalCode};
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

/// Result of probing the owning process of an explicit `window_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowOwnerLookup {
    /// The window exists and belongs to this PID.
    Owned(u32),
    /// The window exists, but the compositor or window server did not report an
    /// owning PID for it.
    Unattributed,
    /// The window was confirmed not to exist.
    NotFound,
    /// Window enumeration or platform lookup failed transiently; existence is
    /// unknown.
    Unavailable(String),
}

impl WindowOwnerLookup {
    /// Adapt an `Option<u32>` lookup where `None` confirms the window does not
    /// exist.
    pub fn from_option(owner: Option<u32>) -> Self {
        match owner {
            Some(pid) => Self::Owned(pid),
            None => Self::NotFound,
        }
    }
}

fn owned_window(pid: u64, window: u64, lookup: WindowOwnerLookup) -> Result<(), Refusal> {
    match lookup {
        WindowOwnerLookup::Owned(owner) if u64::from(owner) == pid => Ok(()),
        WindowOwnerLookup::Owned(owner) => Err(Refusal::new(
            RefusalCode::WindowPidMismatch,
            format!("window_id {window} belongs to pid {owner}, not pid {pid}"),
        )
        .target(u32::try_from(pid).ok(), window)),
        WindowOwnerLookup::NotFound => Err(Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window_id {window} no longer exists"),
        )
        .target(u32::try_from(pid).ok(), window)),
        // Live unattributed windows and transient listing errors must not be
        // misreported as a missing window when the caller already supplied pid.
        WindowOwnerLookup::Unattributed | WindowOwnerLookup::Unavailable(_) => Ok(()),
    }
}

pub type WindowAtPoint = fn(i64, f64, f64) -> Option<u64>;

/// Synchronous native lookups used by the wire's pid-only disambiguation.
/// The session owns all token and snapshot lookups.
#[derive(Clone, Copy)]
pub struct TargetResolver {
    pub candidates: fn(i64) -> Vec<WindowTargetCandidate>,
    pub point: Option<WindowAtPoint>,
    pub fallback: Option<fn(i64, bool) -> Option<u64>>,
    pub window_owner: Option<fn(u64) -> WindowOwnerLookup>,
    pub not_found_note: Option<fn(i64) -> Option<String>>,
    pub token_owner: bool,
    pub snapshot_window: bool,
    /// The default window when a menu or observation names only a process.
    pub menu: Option<fn(u32) -> Option<u64>>,
    pub read: Option<fn(u32) -> crate::os::PidWindow>,
    /// Optional diagnostic when no window matches the requested process.
    pub front_app: Option<fn() -> (crate::os::Pid, String)>,
}

impl TargetResolver {
    pub const fn new(candidates: fn(i64) -> Vec<WindowTargetCandidate>) -> Self {
        Self {
            candidates,
            point: None,
            fallback: None,
            window_owner: None,
            not_found_note: None,
            token_owner: false,
            snapshot_window: false,
            menu: None,
            read: None,
            front_app: None,
        }
    }
    pub(crate) async fn resolve<S: crate::observations::SnapshotPayload>(
        &self,
        args: &mut Value,
        rows: &crate::observations::Observations<S>,
        keyboard: bool,
    ) -> Result<Option<WindowTargetCandidate>, ToolResult> {
        if let Some(raw_wid) = args.get("window_id").filter(|v| !v.is_null()) {
            let Some(window_id) = raw_wid.as_u64().filter(|&id| id != 0) else {
                return Err(Refusal::new(
                    RefusalCode::InvalidArguments,
                    "window_id must be a positive integer",
                )
                .into());
            };
            if let Some(owner) = self.window_owner.filter(|_| args["scope"] != "desktop") {
                let found = match tokio::task::spawn_blocking(move || owner(window_id)).await {
                    Ok(lookup) => lookup,
                    Err(error) => WindowOwnerLookup::Unavailable(error.to_string()),
                };
                if let Some(pid) = args["pid"].as_u64() {
                    if let Err(refusal) = owned_window(pid, window_id, found) {
                        return Err(refusal.into());
                    }
                } else if args.get("pid").is_none_or(Value::is_null) {
                    match found {
                        WindowOwnerLookup::Owned(owner_pid) => {
                            if let Some(object) = args.as_object_mut() {
                                object.insert("pid".to_owned(), owner_pid.into());
                            }
                        }
                        WindowOwnerLookup::NotFound => {
                            return Err(Refusal::new(
                                RefusalCode::WindowNotFound,
                                format!("window_id {window_id} no longer exists"),
                            )
                            .target(None, window_id)
                            .into());
                        }
                        WindowOwnerLookup::Unattributed => {
                            return Err(Refusal::new(
                                RefusalCode::InvalidArguments,
                                format!(
                                    "window_id {window_id} exists, but its owning pid could not be determined; pass pid explicitly"
                                ),
                            )
                            .reason("window_owner_unattributed")
                            .target(None, window_id)
                            .into());
                        }
                        WindowOwnerLookup::Unavailable(detail) => {
                            return Err(Refusal::new(
                                RefusalCode::FacilityUnavailable,
                                format!(
                                    "could not verify owner of window_id {window_id}: {detail}"
                                ),
                            )
                            .reason("window_owner_lookup_failed")
                            .target(None, window_id)
                            .into());
                        }
                    }
                }
            }
        }
        if self.token_owner {
            crate::element_token::fill_pid_from_token(args, |args| rows.token_owner(args))?;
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
        if let (true, Some(handle)) = (self.snapshot_window, args["snapshot_id"].as_str()) {
            if let Some(window_id) = rows.snapshot_window(pid, handle) {
                if let Some(object) = args.as_object_mut() {
                    object.insert("window_id".to_owned(), window_id.into());
                }
                return Ok(None);
            }
        }
        let candidates = self.candidates;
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
                if let Some(note) = self.not_found_note {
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
                // A desktop point that the compositor could not place must
                // stay ambiguous. Only a local or absent point may fall back.
                let hit = match (desktop_frame_point(args), self.point, self.fallback) {
                    (Some((x, y)), Some(resolve), _) => {
                        tokio::task::spawn_blocking(move || resolve(pid, x, y))
                            .await
                            .ok()
                            .flatten()
                    }
                    (None, _, Some(resolve)) => {
                        tokio::task::spawn_blocking(move || resolve(pid, keyboard))
                            .await
                            .ok()
                            .flatten()
                    }
                    _ => None,
                };
                if let Some(found) = candidates.iter().find(|c| Some(c.window_id) == hit) {
                    args["window_id"] = found.window_id.into();
                    return Ok(Some(found.clone()));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observations::Observations;
    use serde_json::json;

    fn fake_owner(wid: u64) -> WindowOwnerLookup {
        match wid {
            42 => WindowOwnerLookup::Owned(777),
            55 => WindowOwnerLookup::Unattributed,
            66 => WindowOwnerLookup::Unavailable("compositor busy".into()),
            _ => WindowOwnerLookup::NotFound,
        }
    }

    #[tokio::test]
    async fn resolve_validates_explicit_window_id_with_or_without_pid() {
        let mut resolver = TargetResolver::new(|_| Vec::new());
        resolver.window_owner = Some(fake_owner);
        let rows = Observations::<()>::default();

        // Bad window_id (0, negative, string) -> invalid_arguments
        for bad in [json!(0), json!(-1), json!("42")] {
            let err = resolver
                .resolve(&mut json!({"window_id": bad}), &rows, false)
                .await
                .unwrap_err();
            assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");
        }

        // Confirmed missing window_id without pid -> window_not_found
        let err = resolver
            .resolve(&mut json!({"window_id": 9999}), &rows, false)
            .await
            .unwrap_err();
        assert_eq!(err.structured_content.unwrap()["code"], "window_not_found");

        // Confirmed missing window_id with pid -> window_not_found
        let err = resolver
            .resolve(&mut json!({"pid": 777, "window_id": 9999}), &rows, false)
            .await
            .unwrap_err();
        assert_eq!(err.structured_content.unwrap()["code"], "window_not_found");

        // Known window_id without pid -> fills owning pid
        let mut args = json!({"window_id": 42});
        assert!(resolver.resolve(&mut args, &rows, false).await.is_ok());
        assert_eq!(args["pid"], 777);

        // Known window_id with mismatched pid -> window_pid_mismatch
        let err = resolver
            .resolve(&mut json!({"pid": 123, "window_id": 42}), &rows, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "window_pid_mismatch"
        );

        // Live unattributed window: allowed when pid is provided; never falsely WindowNotFound
        let mut with_pid = json!({"pid": 123, "window_id": 55});
        assert!(resolver.resolve(&mut with_pid, &rows, false).await.is_ok());
        let err = resolver
            .resolve(&mut json!({"window_id": 55}), &rows, false)
            .await
            .unwrap_err();
        let structured = err.structured_content.unwrap();
        assert_eq!(structured["code"], "invalid_arguments");
        assert_eq!(structured["reason"], "window_owner_unattributed");

        // Transient listing error: never falsely WindowNotFound
        let mut with_pid = json!({"pid": 123, "window_id": 66});
        assert!(resolver.resolve(&mut with_pid, &rows, false).await.is_ok());
        let err = resolver
            .resolve(&mut json!({"window_id": 66}), &rows, false)
            .await
            .unwrap_err();
        let structured = err.structured_content.unwrap();
        assert_eq!(structured["code"], "facility_unavailable");
        assert_eq!(structured["reason"], "window_owner_lookup_failed");
    }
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
