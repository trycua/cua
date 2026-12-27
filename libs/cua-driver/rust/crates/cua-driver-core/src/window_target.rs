// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fail-closed resolution for actions addressed only by process id.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::element_token::TokenOwner;
use crate::os_backend::Refusal;
use crate::protocol::ToolResult;
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef};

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

fn owned_window(pid: u64, window_id: u64, owner: Option<u32>) -> Result<(), Refusal> {
    let fields = serde_json::json!({"effect": "refused", "pid": pid, "window_id": window_id});
    Err(match owner {
        Some(owner) if u64::from(owner) == pid => return Ok(()),
        Some(owner) => Refusal::other(
            "window_target_mismatch",
            format!(
                "window_id {window_id} belongs to pid {owner}, not pid {pid}; call list_windows \
                 for a current pid and window_id."
            ),
            fields,
        )
        .with("owner_pid", owner),
        None => Refusal::other(
            "window_target_not_found",
            format!(
                "window_id {window_id} is closed, stale, or invalid; call list_windows for a \
                 current pid and window_id."
            ),
            fields,
        ),
    })
}

/// Tool decorator that resolves PID-only calls before an action can send input.
/// Explicit `window_id` and `element_token` targets pass through unchanged.
pub struct PidOnlyWindowTargetGuard {
    inner: Box<dyn Tool>,
    candidates: WindowTargetCandidates,
    point_resolver: Option<DesktopPointWindowResolver>,
    fallback_resolver: Option<PidFallbackWindowResolver>,
    snapshot_resolver: Option<SnapshotWindowResolver>,
    token_pid_resolver: Option<TokenPidResolver>,
    not_found_note: Option<PidNotFoundNote>,
    window_owner: Option<WindowOwner>,
}

impl PidOnlyWindowTargetGuard {
    pub fn new(inner: Box<dyn Tool>, candidates: WindowTargetCandidates) -> Self {
        Self {
            inner,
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

#[async_trait]
impl Tool for PidOnlyWindowTargetGuard {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        self.inner
            .protected_resource_ownership(adapter_id, args)
            .await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, crate::tool::ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), crate::tool::ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_recorded(args, None).await
    }

    async fn invoke_recorded(
        &self,
        mut args: Value,
        click: Option<Arc<crate::recording::DispatchClick>>,
    ) -> ToolResult {
        if let (Some(owner), Some(pid), Some(window_id)) = (
            self.window_owner
                .clone()
                .filter(|_| args["scope"] != "desktop"),
            args["pid"].as_u64(),
            args["window_id"].as_u64(),
        ) {
            let owner = tokio::task::spawn_blocking(move || owner(window_id)).await;
            if let Err(refusal) = owned_window(pid, window_id, owner.ok().flatten()) {
                return refusal.into();
            }
        }
        if let Some(resolver) = &self.token_pid_resolver {
            if let Err(refusal) =
                crate::element_token::fill_pid_from_token(&mut args, |args| resolver(args))
            {
                return refusal;
            }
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
            return self.inner.invoke_recorded(args, click).await;
        }

        let Some(pid) = args.get("pid").and_then(Value::as_i64) else {
            return self.inner.invoke_recorded(args, click).await;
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
                return self.inner.invoke_recorded(args, click).await;
            }
        }
        let candidates = self.candidates.clone();
        let candidates = match tokio::task::spawn_blocking(move || candidates(pid)).await {
            Ok(candidates) => candidates,
            Err(error) => {
                return ToolResult::error(format!(
                    "Could not enumerate eligible windows for pid {pid}: {error}"
                ))
                .with_structured(serde_json::json!({
                    "code": "window_target_resolution_failed",
                    "effect": "refused",
                    "pid": pid
                }))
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
                ToolResult::error(message).with_structured(serde_json::json!({
                    "code": "window_target_not_found",
                    "effect": "refused",
                    "pid": pid,
                    "candidates": []
                }))
            }
            PidWindowTargetResolution::Resolved(candidate) => {
                if let Some(object) = args.as_object_mut() {
                    object.insert("window_id".to_owned(), candidate.window_id.into());
                }
                self.inner.invoke_recorded(args, click).await
            }
            PidWindowTargetResolution::Ambiguous(candidates) => {
                if let (Some(resolver), Some((x, y))) =
                    (self.point_resolver.clone(), desktop_frame_point(&args))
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
                            let result = self.inner.invoke_recorded(args, click).await;
                            return note_resolved_window(result, candidate);
                        }
                    }
                }
                // A desktop-frame point that the point resolver could not place
                // stays ambiguous: it names a screen location, not a window.
                // A window-local point (or no point at all) is relative to
                // whichever window the call resolves to, and a pid-only call
                // means the pid's focused toplevel — the open dialog when
                // there is one, exactly as a pid-only key resolves.
                let carries_desktop_point = desktop_frame_point(&args).is_some();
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
                            let result = self.inner.invoke_recorded(args, click).await;
                            return note_resolved_window(result, candidate);
                        }
                    }
                }
                ToolResult::error(format!(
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
                }))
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
fn note_resolved_window(mut result: ToolResult, candidate: &WindowTargetCandidate) -> ToolResult {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EchoTool {
        calls: Arc<AtomicUsize>,
    }

    static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

    #[async_trait]
    impl Tool for EchoTool {
        fn def(&self) -> &ToolDef {
            DEF.get_or_init(|| ToolDef {
                name: "echo".into(),
                description: "test".into(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only: false,
                destructive: true,
                idempotent: false,
                open_world: false,
            })
        }

        async fn invoke(&self, args: Value) -> ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ToolResult::text("called").with_structured(args)
        }
    }

    fn candidate(window_id: u64) -> WindowTargetCandidate {
        WindowTargetCandidate {
            window_id,
            transient_for: None,
            title: format!("Window {window_id}"),
            app_name: Some("Editor".into()),
            is_on_screen: true,
        }
    }

    #[test]
    fn resolver_reports_zero_one_and_many() {
        assert_eq!(
            resolve_pid_window_target([]),
            PidWindowTargetResolution::NotFound
        );
        assert_eq!(
            resolve_pid_window_target([candidate(7)]),
            PidWindowTargetResolution::Resolved(candidate(7))
        );
        assert_eq!(
            resolve_pid_window_target([candidate(7), candidate(8)]),
            PidWindowTargetResolution::Ambiguous(vec![candidate(7), candidate(8)])
        );
    }

    #[tokio::test]
    async fn an_owner_check_refuses_a_window_of_another_pid_or_none() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| vec![]),
        )
        .with_owner_check(Arc::new(|window| (window == 7).then_some(99)));
        let call = |args| guard.invoke(args);

        let wrong = call(serde_json::json!({"pid": 42, "window_id": 7})).await;
        assert_eq!(wrong.is_error, Some(true));
        assert_eq!(
            wrong.structured_content.unwrap(),
            serde_json::json!({"code": "window_target_mismatch", "effect": "refused",
                "pid": 42, "window_id": 7, "owner_pid": 99})
        );
        let stale = call(serde_json::json!({"pid": 42, "window_id": 8})).await;
        assert_eq!(
            stale.structured_content.unwrap()["code"],
            "window_target_not_found"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        call(serde_json::json!({"pid": 99, "window_id": 7})).await;
        // Desktop points name no window of the pid.
        call(serde_json::json!({"pid": 42, "window_id": 7, "scope": "desktop"})).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Attests an independent input lane only for calls that ask for it.
    struct LaneAttestingTool(ToolDef);

    #[async_trait]
    impl Tool for LaneAttestingTool {
        fn def(&self) -> &ToolDef {
            &self.0
        }

        fn has_independent_input_lane(&self, args: &Value) -> bool {
            args["own_seat"] == true
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            ToolResult::text("called")
        }
    }

    #[test]
    fn the_guard_keeps_its_tool_on_the_lane_the_tool_attests() {
        let guard = |tool: Box<dyn Tool>| PidOnlyWindowTargetGuard::new(tool, Arc::new(|_| vec![]));
        let plain = guard(Box::new(EchoTool {
            calls: Arc::default(),
        }));
        assert!(!plain.has_independent_input_lane(&serde_json::json!({"own_seat": true})));

        let attesting = guard(Box::new(LaneAttestingTool(
            EchoTool {
                calls: Arc::default(),
            }
            .def()
            .clone(),
        )));
        assert!(attesting.has_independent_input_lane(&serde_json::json!({"own_seat": true})));
        assert!(!attesting.has_independent_input_lane(&serde_json::json!({})));
    }

    /// Reports the window of a recorded click it was handed.
    struct RecordedClickTool(EchoTool);

    #[async_trait]
    impl Tool for RecordedClickTool {
        fn def(&self) -> &ToolDef {
            self.0.def()
        }

        async fn invoke(&self, _args: Value) -> ToolResult {
            ToolResult::text("not recorded")
        }

        async fn invoke_recorded(
            &self,
            args: Value,
            click: Option<Arc<crate::recording::DispatchClick>>,
        ) -> ToolResult {
            ToolResult::text("recorded").with_structured(serde_json::json!({
                "window_id": args["window_id"],
                "recorded": click.is_some(),
            }))
        }
    }

    #[tokio::test]
    async fn every_route_through_the_guard_keeps_the_recorded_click() {
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(RecordedClickTool(EchoTool {
                calls: Arc::default(),
            })),
            Arc::new(|pid| match pid {
                1 => vec![candidate(7)],
                _ => vec![candidate(7), candidate(8)],
            }),
        )
        .with_snapshot_resolver(Arc::new(|_, handle| (handle == "popup").then_some(9)))
        .with_point_resolver(Arc::new(|_, _, _| Some(8)))
        .with_fallback_resolver(Arc::new(|_| Some(7)));
        for (args, window_id) in [
            (serde_json::json!({"pid": 1, "window_id": 5}), Some(5)),
            (serde_json::json!({}), None),
            (
                serde_json::json!({"pid": 1, "snapshot_id": "popup"}),
                Some(9),
            ),
            (serde_json::json!({"pid": 1}), Some(7)),
            (
                serde_json::json!({"pid": 2, "scope": "desktop", "x": 1, "y": 1}),
                Some(8),
            ),
            (serde_json::json!({"pid": 2}), Some(7)),
        ] {
            for click in [
                None,
                Some(Arc::new(crate::recording::DispatchClick::new(7, 1))),
            ] {
                let recorded = click.is_some();
                let result = guard.invoke_recorded(args.clone(), click).await;
                let structured = result.structured_content.expect("reached the tool");
                assert_eq!(structured["recorded"], recorded, "{args}");
                assert_eq!(structured["window_id"].as_u64(), window_id, "{args}");
            }
        }
    }

    #[tokio::test]
    async fn not_found_refusal_carries_the_platform_note_for_that_pid() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| Vec::new()),
        )
        .with_not_found_note(Arc::new(|pid| (pid == 42).then(|| "why".to_owned())));
        let text = |result: &ToolResult| match &result.content[0] {
            crate::protocol::Content::Text { text, .. } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };

        let noted = guard.invoke(serde_json::json!({"pid": 42})).await;
        assert_eq!(
            text(&noted),
            "No eligible top-level windows found for pid 42. Call list_windows for a current pid \
             and window_id, or launch or restore the app. why"
        );
        assert_eq!(
            noted.structured_content.as_ref().expect("structured")["code"],
            "window_target_not_found"
        );

        let silent = guard.invoke(serde_json::json!({"pid": 7})).await;
        assert_eq!(
            text(&silent),
            "No eligible top-level windows found for pid 7. Call list_windows for a current pid \
             and window_id, or launch or restore the app."
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ambiguity_refuses_before_invoking_action_with_recovery_metadata() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| vec![candidate(7), candidate(8)]),
        );
        let result = guard.invoke(serde_json::json!({"pid": 42})).await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "ambiguous_window_target");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["candidates"][1]["window_id"], 8);
    }

    #[tokio::test]
    async fn unique_pid_target_is_promoted_to_explicit_window_id() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| vec![candidate(7)]),
        );
        let result = guard.invoke(serde_json::json!({"pid": 42})).await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.structured_content.unwrap()["window_id"], 7);
    }

    #[tokio::test]
    async fn desktop_scope_with_pid_still_resolves_the_window() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| vec![candidate(7)]),
        );
        let result = guard
            .invoke(serde_json::json!({"pid": 42, "scope": "desktop", "x": 1, "y": 2}))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["window_id"], 7);
        assert_eq!(structured["scope"], "desktop");
    }

    #[tokio::test]
    async fn windowless_desktop_scope_passes_through() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| vec![candidate(7), candidate(8)]),
        );
        let result = guard
            .invoke(serde_json::json!({"scope": "desktop", "x": 1, "y": 2}))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(result
            .structured_content
            .unwrap()
            .get("window_id")
            .is_none());
    }

    #[tokio::test]
    async fn explicit_window_and_element_token_targets_pass_through() {
        for args in [
            serde_json::json!({"pid": 42, "window_id": 9}),
            serde_json::json!({"pid": 42, "element_token": "explicit"}),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let guard = PidOnlyWindowTargetGuard::new(
                Box::new(EchoTool {
                    calls: calls.clone(),
                }),
                Arc::new(|_| panic!("explicit targets must not enumerate windows")),
            );
            let expected = args.clone();
            let result = guard.invoke(args).await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(result.structured_content.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn a_token_only_call_takes_its_pid_from_the_token() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            Arc::new(|_| panic!("a token target must not enumerate windows")),
        )
        .with_token_pid_resolver(Arc::new(|args| {
            let live = args["element_token"] == "s00000001:2";
            TokenOwner {
                pid: live.then_some(42),
                current: Vec::new(),
                live,
            }
        }));

        let result = guard
            .invoke(serde_json::json!({"element_token": "s00000001:2"}))
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.structured_content.unwrap()["pid"], 42);

        let stale = guard
            .invoke(serde_json::json!({"element_token": "s000000ff:0"}))
            .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a stale token never reaches the tool"
        );
        assert_eq!(stale.is_error, Some(true));
        assert_eq!(
            stale.structured_content.unwrap()["refusal"]["code"],
            "stale_element_token"
        );
    }

    #[tokio::test]
    async fn ambiguous_pid_is_resolved_by_the_desktop_point_when_the_call_carries_one() {
        let calls = Arc::new(AtomicUsize::new(0));
        let candidates: WindowTargetCandidates = Arc::new(|_| {
            vec![
                WindowTargetCandidate {
                    window_id: 11,
                    transient_for: None,
                    title: "a".into(),
                    app_name: None,
                    is_on_screen: true,
                },
                WindowTargetCandidate {
                    window_id: 22,
                    transient_for: None,
                    title: "b".into(),
                    app_name: None,
                    is_on_screen: true,
                },
            ]
        });
        let resolver: DesktopPointWindowResolver =
            Arc::new(|_pid, x, _y| if x > 100.0 { Some(22) } else { Some(11) });
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            candidates,
        )
        .with_point_resolver(resolver);
        // Window-frame pixels: still ambiguous.
        let result = guard
            .invoke(serde_json::json!({"pid": 7, "x": 150, "y": 5}))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // Desktop-frame pixels: resolved to the covering window.
        let result = guard
            .invoke(serde_json::json!({"pid": 7, "x": 150, "y": 5, "coordinate_frame": "desktop"}))
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ambiguous_pid_without_a_point_falls_back_to_the_active_window() {
        let calls = Arc::new(AtomicUsize::new(0));
        let candidates: WindowTargetCandidates = Arc::new(|_| {
            vec![
                WindowTargetCandidate {
                    window_id: 11,
                    transient_for: None,
                    title: "a".into(),
                    app_name: None,
                    is_on_screen: true,
                },
                WindowTargetCandidate {
                    window_id: 22,
                    transient_for: None,
                    title: "b".into(),
                    app_name: None,
                    is_on_screen: true,
                },
            ]
        });
        let fallback: PidFallbackWindowResolver = Arc::new(|_pid| Some(22));
        let guard = PidOnlyWindowTargetGuard::new(
            Box::new(EchoTool {
                calls: calls.clone(),
            }),
            candidates,
        )
        .with_fallback_resolver(fallback);
        // Keyboard-style call (no point): resolved to the active window.
        let result = guard
            .invoke(serde_json::json!({"pid": 7, "text": "hi"}))
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Window-local pixels resolve the same way: they are relative to the
        // window the call resolves to, and the pid's focused toplevel is it.
        let result = guard
            .invoke(serde_json::json!({"pid": 7, "x": 1, "y": 2}))
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // A desktop-frame point that no window claimed stays ambiguous: it
        // names a screen location, and the fallback window may not be under it.
        let result = guard
            .invoke(serde_json::json!({"pid": 7, "x": 1, "y": 2, "coordinate_frame": "desktop"}))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pid_only_window_local_point_resolves_to_the_open_dialog_like_a_key() {
        use crate::protocol::Content;
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Echo(Arc<AtomicU64>);
        #[async_trait]
        impl Tool for Echo {
            fn def(&self) -> &ToolDef {
                unreachable!()
            }
            async fn invoke(&self, args: Value) -> ToolResult {
                self.0
                    .store(args["window_id"].as_u64().unwrap_or(0), Ordering::SeqCst);
                ToolResult::text("Typed 'hi'.")
            }
        }
        let seen = Arc::new(AtomicU64::new(0));
        let candidates: WindowTargetCandidates = Arc::new(|_| {
            vec![
                WindowTargetCandidate {
                    window_id: 3,
                    transient_for: None,
                    title: "doc - LibreOffice Writer".into(),
                    app_name: Some("soffice".into()),
                    is_on_screen: true,
                },
                WindowTargetCandidate {
                    window_id: 7,
                    transient_for: Some(3),
                    title: "Position and Size".into(),
                    app_name: Some("soffice".into()),
                    is_on_screen: true,
                },
            ]
        });
        // The dialog is the pid's focused toplevel.
        let fallback: PidFallbackWindowResolver = Arc::new(|_pid| Some(7));
        let guard = PidOnlyWindowTargetGuard::new(Box::new(Echo(seen.clone())), candidates)
            .with_fallback_resolver(fallback);
        for args in [
            serde_json::json!({"pid": 5, "text": "hi", "x": 120, "y": 80}),
            serde_json::json!({"pid": 5, "x": 120, "y": 80, "coordinate_frame": "window"}),
        ] {
            let result = guard.invoke(args).await;
            assert_ne!(result.is_error, Some(true), "{result:?}");
            assert_eq!(seen.load(Ordering::SeqCst), 7);
            let text = match &result.content[0] {
                Content::Text { text, .. } => text.clone(),
                _ => panic!("text"),
            };
            assert!(
                text.ends_with(
                    "[pid-only target resolved to window 7 \"Position and Size\" (an open dialog)]"
                ),
                "{text}"
            );
            let structured = result.structured_content.unwrap();
            assert_eq!(structured["resolved_window"]["window_id"], 7);
        }
    }
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use crate::protocol::Content;

    fn candidates() -> Vec<WindowTargetCandidate> {
        vec![
            WindowTargetCandidate {
                window_id: 3,
                transient_for: None,
                title: "doc - LibreOffice Writer".into(),
                app_name: Some("soffice".into()),
                is_on_screen: true,
            },
            WindowTargetCandidate {
                window_id: 7,
                transient_for: Some(3),
                title: "Position and Size".into(),
                app_name: Some("soffice".into()),
                is_on_screen: true,
            },
        ]
    }

    #[test]
    fn ambiguity_names_every_candidate_and_its_transient_owner() {
        let text = describe_candidates(&candidates());
        assert_eq!(
            text,
            "window_id 3 \"doc - LibreOffice Writer\" (top-level); window_id 7 \"Position and Size\" (dialog, transient of window 3)"
        );
        let json = serde_json::to_value(&candidates()[1]).unwrap();
        assert_eq!(json["transient_for"], 3);
        assert!(serde_json::to_value(&candidates()[0])
            .unwrap()
            .get("transient_for")
            .is_none());
    }

    #[tokio::test]
    async fn a_snapshot_id_routes_the_pid_only_action_to_the_snapshot_window() {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Echo(Arc<AtomicU64>);
        #[async_trait]
        impl Tool for Echo {
            fn def(&self) -> &ToolDef {
                unreachable!()
            }
            async fn invoke(&self, args: Value) -> ToolResult {
                self.0
                    .store(args["window_id"].as_u64().unwrap_or(0), Ordering::SeqCst);
                ToolResult::text("ok")
            }
        }
        let seen = Arc::new(AtomicU64::new(0));
        let candidates: WindowTargetCandidates = Arc::new(|_| vec![]);
        let resolver: SnapshotWindowResolver =
            Arc::new(|pid, handle| (pid == 5 && handle == "s00000004").then_some(8395475));
        let guard = PidOnlyWindowTargetGuard::new(Box::new(Echo(seen.clone())), candidates)
            .with_snapshot_resolver(resolver);
        let result = guard
            .invoke(serde_json::json!({"pid": 5, "element_index": 12, "snapshot_id": "s00000004"}))
            .await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(seen.load(Ordering::SeqCst), 8395475);
    }

    #[test]
    fn auto_resolved_pid_only_actions_say_which_window_received_them() {
        let result =
            ToolResult::text("Pressed Escape.").with_structured(serde_json::json!({"path": "mpx"}));
        let result = note_resolved_window(result, &candidates()[1]);
        let text = match &result.content[0] {
            Content::Text { text, .. } => text.clone(),
            _ => panic!("text"),
        };
        assert_eq!(
            text,
            "Pressed Escape. [pid-only target resolved to window 7 \"Position and Size\" (an open dialog)]"
        );
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["resolved_window"]["window_id"], 7);
        assert_eq!(structured["resolved_window"]["transient_for"], 3);
        assert_eq!(structured["path"], "mpx");
    }
}
